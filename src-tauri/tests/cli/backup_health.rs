//! Exercise the same formatter as the CLI without starting its live-library bootstrap.
#[path = "../../src/cli/backup_status.rs"]
mod backup_status;

use crate::core::{central_repo, git_backup, skill_store::SkillStore};
use serde_json::Value;
use std::fs;
use std::path::Path;
use std::process::Command;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

fn status(dir: &Path) -> Value {
    serde_json::from_str(&backup_status::render(dir, true).unwrap()).unwrap()
}

fn with_library(test: impl FnOnce(&Path, &Path, &SkillStore)) {
    let _lock = central_repo::test_base_dir_lock();
    let temp = tempfile::tempdir().unwrap();
    central_repo::set_test_home_dir_override(Some(temp.path().join("home")));
    central_repo::set_test_config_path_override(Some(temp.path().join("config.json")));
    central_repo::set_test_base_dir_override(Some(temp.path().to_owned()));
    let _reset = super::tests::ResetLibrary;
    let dir = central_repo::skills_dir();
    fs::create_dir(&dir).unwrap();
    let store = SkillStore::new(&central_repo::db_path()).unwrap();
    git(
        temp.path(),
        &["init", "--bare", "--initial-branch=main", "remote.git"],
    );
    git(&dir, &["init", "-b", "main"]);
    git(&dir, &["config", "user.name", "Tester"]);
    git(&dir, &["config", "user.email", "test@example.com"]);
    git(&dir, &["remote", "add", "origin", "../remote.git"]);
    git(&dir, &["commit", "--allow-empty", "-m", "first"]);
    git(&dir, &["push", "-u", "origin", "main"]);
    git_backup::fetch_remote(&dir).unwrap();
    test(&dir, &temp.path().join("remote.git"), &store);
}

#[test]
fn replacing_origin_requires_evidence_from_the_replacement() {
    with_library(|dir, _old, store| {
        let old_tip = git(dir, &["rev-parse", "refs/remotes/origin/main"]);
        let replacement = dir.parent().unwrap().join("replacement.git");
        let url = replacement.to_str().unwrap();
        git_backup::set_remote(dir, url).unwrap(); // Best-effort fetch while offline.
        assert_eq!(git(dir, &["rev-parse", "refs/remotes/origin/main"]), old_tip);
        assert_eq!(git_backup::get_status(dir).unwrap().commits_waiting, None);
        git_backup::push(dir).unwrap_err();
        let failure = store.get_setting(super::SETTING).unwrap();
        let failed = status(dir);
        assert_eq!(failed["upstream_health"], "push_failed");
        assert_eq!(failed["commits_waiting"], Value::Null);
        assert!(backup_status::render(dir, false).unwrap().contains("Commits waiting: unknown"));

        // A remote change alone cannot reach either status surface.
        git(dir, &["init", "--bare", "--initial-branch=main", url]);
        git(dir, &["push", url, "main"]);
        let fetch_head = fs::read(dir.join(".git/FETCH_HEAD")).unwrap();
        let config = fs::read(dir.join(".git/config")).unwrap();
        let desktop = git_backup::get_status(dir).unwrap();
        assert_eq!(desktop.upstream_health, "push_failed");
        assert_eq!(desktop.commits_waiting, None);
        assert_eq!(status(dir)["commits_waiting"], Value::Null);
        assert_eq!(store.get_setting(super::SETTING).unwrap(), failure);
        assert_eq!(fs::read(dir.join(".git/FETCH_HEAD")).unwrap(), fetch_head);
        assert_eq!(fs::read(dir.join(".git/config")).unwrap(), config);

        git_backup::fetch_remote(dir).unwrap();
        assert_eq!(git(&replacement, &["rev-parse", "main"]), old_tip);
        let recovered = status(dir);
        assert_eq!(recovered["upstream_health"], "healthy");
        assert_eq!(recovered["commits_waiting"], 0);
        assert_eq!(git_backup::get_status(dir).unwrap().commits_waiting, Some(0));
    });
}

#[test]
fn empty_replacement_counts_first_push_despite_the_old_tracking_ref() {
    with_library(|dir, _old, _store| {
        let replacement = dir.parent().unwrap().join("empty.git");
        let url = replacement.to_str().unwrap();
        git(dir, &["init", "--bare", "--initial-branch=main", url]);
        git_backup::set_remote(dir, url).unwrap();
        assert_eq!(status(dir)["commits_waiting"], 1);
        git_backup::push(dir).unwrap();
        assert_eq!(status(dir)["commits_waiting"], 0);
    });
}

#[test]
fn interrupted_remote_setup_keeps_the_old_tip_out_of_status() {
    with_library(|dir, _old, _store| {
        let replacement = dir.parent().unwrap().join("unrefreshed.git");
        let url = replacement.to_str().unwrap();
        git(dir, &["init", "--bare", "--initial-branch=main", url]);
        git(dir, &["push", url, "main"]);
        git(dir, &["commit", "--allow-empty", "-m", "on old remote only"]);
        git_backup::push(dir).unwrap();
        assert_eq!(status(dir)["commits_waiting"], 0);

        // Stop at the same URL write the managed setter performs before fetch.
        git_backup::set_remote_url_only(dir, url).unwrap();
        assert_eq!(status(dir)["commits_waiting"], Value::Null);
        git_backup::set_remote_url_only(dir, "../remote.git").unwrap();
        assert_eq!(status(dir)["commits_waiting"], Value::Null);
        git_backup::set_remote_url_only(dir, url).unwrap();
        git_backup::fetch_remote(dir).unwrap();
        assert_eq!(status(dir)["commits_waiting"], 1);
        git_backup::push(dir).unwrap();
        assert_eq!(status(dir)["commits_waiting"], 0);
    });
}

#[test]
fn failed_and_recovered_pushes_reach_both_cli_formats() {
    with_library(|dir, remote, store| {
        git(dir, &["commit", "--allow-empty", "-m", "second"]);

        let hook = remote.join("hooks/pre-receive");
        fs::write(
            &hook,
            "#!/bin/sh\necho 'refused https://oauth2:secret@example.com/repo' >&2\nexit 1\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
        }
        for count in 1..=2 {
            let err = git_backup::push(dir).unwrap_err().to_string();
            assert!(!err.contains("secret"));
            let failed = status(dir);
            assert_eq!(failed["upstream_health"], "push_failed");
            assert_eq!(failed["consecutive_push_failures"], count);
            assert_eq!(failed["commits_waiting"], 1);
            assert!(failed["last_push_failure_at"].is_string());
            assert!(failed["last_push_error"]
                .as_str()
                .unwrap()
                .contains("https://example.com/repo"));
            let plain = backup_status::render(dir, false).unwrap();
            assert!(plain.contains("push_failed") && plain.contains("Commits waiting: 1"));
            assert!(!plain.contains("secret"));
        }
        let failed_at = status(dir)["last_push_failure_at"].clone();
        let stored = store.get_setting("backup_push_health").unwrap().unwrap();
        assert!(!stored.contains("secret"));
        fs::remove_file(hook).unwrap();
        git_backup::push(dir).unwrap();
        let recovered = status(dir);
        assert_eq!(recovered["upstream_health"], "healthy");
        assert_eq!(recovered["consecutive_push_failures"], 0);
        assert!(recovered["last_push_error"].is_null());
        assert_eq!(recovered["last_push_failure_at"], failed_at);
        assert!(recovered["last_push_success_at"].is_string());

        for key in [
            "is_repo",
            "remote_url",
            "branch",
            "has_changes",
            "changed_skill_count",
            "ahead",
            "behind",
            "last_commit",
            "last_commit_time",
            "current_snapshot_tag",
            "restored_from_tag",
            "upstream_health",
        ] {
            assert!(recovered.get(key).is_some(), "missing legacy field {key}");
        }
        assert_eq!(recovered["last_commit"], "second");
        assert_eq!(recovered["ahead"], 0);

        // Cached equality predates this failure. Only fresh evidence clears it.
        git(
            dir,
            &[
                "remote",
                "set-url",
                "--push",
                "origin",
                "../unavailable.git",
            ],
        );
        git_backup::push(dir).unwrap_err();
        assert_eq!(status(dir)["upstream_health"], "push_failed");
        git_backup::fetch_remote(dir).unwrap();
        assert_eq!(status(dir)["upstream_health"], "push_failed");

        // Push via the bare path: unlike pushing to origin, this leaves the local
        // remote-tracking ref stale until fetch, like an external machine's push.
        git(dir, &["commit", "--allow-empty", "-m", "third"]);
        git_backup::push(dir).unwrap_err();
        let destination = dir.parent().unwrap().join("unavailable.git");
        git(dir, &["init", "--bare", destination.to_str().unwrap()]);
        git(dir, &["push", destination.to_str().unwrap(), "main"]);
        assert_eq!(status(dir)["upstream_health"], "push_failed");
        git_backup::fetch_remote(dir).unwrap();
        let external = status(dir);
        assert_eq!(external["upstream_health"], "healthy");
        assert_eq!(external["last_push_error"], Value::Null);
        assert_eq!(external["consecutive_push_failures"], 0);
        assert_eq!(
            external["last_push_success_at"],
            recovered["last_push_success_at"]
        );
        assert_eq!(git(dir, &["status", "--porcelain"]), "");
    });
}

#[test]
fn legacy_failure_survives_equal_or_changed_cached_refs_and_a_concurrent_writer() {
    with_library(|dir, _remote, store| {
        let key = crate::core::auto_backup::SETTING_LAST_ERROR;
        store.set_setting(key, "previous push failed").unwrap();
        let mut conn = store.conn.lock().unwrap();
        let writer = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        let failed = status(dir);
        assert_eq!(failed["upstream_health"], "push_failed");
        assert_eq!(failed["commits_waiting"], 0);
        assert_eq!(failed["consecutive_push_failures"], 1);
        git(dir, &["commit", "--allow-empty", "-m", "only local"]);
        git(dir, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        assert_eq!(status(dir)["upstream_health"], "push_failed");
        writer.rollback().unwrap();
        drop(conn);
        assert!(store.get_setting(super::SETTING).unwrap().is_none());
        assert_eq!(
            store.get_setting(key).unwrap().as_deref(),
            Some("previous push failed")
        );
        let health_conn = super::connection(dir, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap()
            .unwrap();
        let timeout: i64 = health_conn
            .query_row("PRAGMA busy_timeout", [], |r| r.get(0))
            .unwrap();
        assert_eq!(timeout, 5000);
        git_backup::fetch_remote(dir).unwrap();
        assert_eq!(status(dir)["upstream_health"], "push_failed");
        git(dir, &["push", "origin", "main"]);
        git_backup::fetch_remote(dir).unwrap();
        assert_eq!(status(dir)["upstream_health"], "healthy");
        assert!(store.get_setting(key).unwrap().is_none());
    });
}

#[test]
fn repair_topology_precedes_failure_and_stops_automatic_changes() {
    with_library(|dir, remote, store| {
        git(dir, &["checkout", "--orphan", "unrelated"]);
        git(dir, &["commit", "--allow-empty", "-m", "other root"]);
        git(
            dir,
            &[
                "push",
                "--force",
                remote.to_str().unwrap(),
                "HEAD:refs/heads/main",
            ],
        );
        git(dir, &["checkout", "main"]);
        git_backup::fetch_remote(dir).unwrap();
        for topology in ["unrelated_histories", "detached"] {
            if topology == "detached" {
                git(dir, &["checkout", "--detach"]);
            }
            git_backup::push(dir).unwrap_err();
            let before = git(dir, &["rev-parse", "HEAD"]);
            let current = status(dir);
            assert_eq!(current["upstream_health"], topology);
            assert!(current["last_push_error"].is_string());
            assert_eq!(
                crate::core::auto_backup::run_round_blocking(store),
                crate::core::auto_backup::Outcome::Skipped("needs manual repair")
            );
            assert_eq!(git(dir, &["rev-parse", "HEAD"]), before);
            assert_eq!(git(dir, &["status", "--porcelain"]), "");
        }
    });
}

#[test]
fn imported_history_waits_for_the_branch_push_remote() {
    with_library(|dir, _remote, store| {
        let destination = dir.parent().unwrap().join("mirror.git");
        git(dir, &["init", "--bare", destination.to_str().unwrap()]);
        git(
            dir,
            &["remote", "add", "mirror", destination.to_str().unwrap()],
        );
        git(dir, &["config", "branch.main.pushRemote", "mirror"]);
        // An older release imported this before recording a tracking baseline.
        let old = serde_json::json!({
            "remote": git(dir, &["remote", "get-url", "origin"]),
            "branch": "main", "tracking_at_failure": null,
            "last_push_success_at": null, "last_push_failure_at": null,
            "consecutive_push_failures": 1, "last_push_error": "legacy push failed"
        })
        .to_string();
        store.set_setting(super::SETTING, &old).unwrap();
        assert_eq!(status(dir)["upstream_health"], "push_failed");
        assert!(status(dir)["commits_waiting"].is_null());
        git_backup::fetch_remote(dir).unwrap();
        assert_eq!(
            store.get_setting(super::SETTING).unwrap().as_deref(),
            Some(old.as_str())
        );
        git(dir, &["push", "mirror", "main"]);
        git_backup::fetch_remote(dir).unwrap();
        assert_eq!(status(dir)["upstream_health"], "healthy");
    });
}

#[test]
fn recovery_waits_for_every_configured_push_mapping() {
    with_library(|dir, remote, _store| {
        let first = git(dir, &["rev-parse", "HEAD"]);
        git(dir, &["push", "origin", "main:refs/heads/secondary"]);
        git(dir, &["commit", "--allow-empty", "-m", "waiting"]);
        git(dir, &["push", "origin", "main"]);
        let head = git(dir, &["rev-parse", "HEAD"]);
        git(
            dir,
            &[
                "config",
                "--add",
                "remote.origin.push",
                "refs/heads/main:refs/heads/main",
            ],
        );
        git(
            dir,
            &[
                "config",
                "--add",
                "remote.origin.push",
                "refs/heads/main:refs/heads/secondary",
            ],
        );
        git(
            dir,
            &["remote", "set-url", "--push", "origin", "../offline.git"],
        );
        git_backup::push(dir).unwrap_err();
        git(
            dir,
            &[
                "remote",
                "set-url",
                "--delete",
                "--push",
                "origin",
                "../offline.git",
            ],
        );
        git_backup::fetch_remote(dir).unwrap();
        assert_eq!(git(remote, &["rev-parse", "secondary"]), first);
        let pending = status(dir);
        assert_eq!(pending["upstream_health"], "push_failed");
        assert!(pending["commits_waiting"].is_null());
        assert!(backup_status::render(dir, false)
            .unwrap()
            .contains("Commits waiting: unknown"));
        git(dir, &["push", "origin", "main:refs/heads/secondary"]);
        // A different source selected by the same backup push is also pending.
        git(dir, &["branch", "auxiliary"]);
        git(
            dir,
            &[
                "config",
                "--add",
                "remote.origin.push",
                "refs/heads/auxiliary:refs/heads/auxiliary",
            ],
        );
        git_backup::fetch_remote(dir).unwrap();
        assert_eq!(status(dir)["upstream_health"], "push_failed");
        git_backup::push(dir).unwrap();
        assert_eq!(git(remote, &["rev-parse", "secondary"]), head);
        assert_eq!(git(remote, &["rev-parse", "auxiliary"]), head);
        assert_eq!(status(dir)["upstream_health"], "healthy");
    });
}

#[test]
fn current_fetch_remote_cannot_clear_a_second_push_url_with_an_outdated_branch() {
    with_library(|dir, primary, _store| {
        let secondary = dir.parent().unwrap().join("secondary.git");
        git(dir, &["init", "--bare", secondary.to_str().unwrap()]);
        git(dir, &["push", secondary.to_str().unwrap(), "main"]);
        let old = git(dir, &["rev-parse", "HEAD"]);
        git(dir, &["commit", "--allow-empty", "-m", "primary only"]);
        git(dir, &["push", "origin", "main"]);
        git(
            dir,
            &[
                "config",
                "--add",
                "remote.origin.pushurl",
                primary.to_str().unwrap(),
            ],
        );
        git(
            dir,
            &["config", "--add", "remote.origin.pushurl", "../offline.git"],
        );
        git_backup::push(dir).unwrap_err();
        git(
            dir,
            &[
                "remote",
                "set-url",
                "--push",
                "origin",
                secondary.to_str().unwrap(),
                "../offline.git",
            ],
        );
        git_backup::fetch_remote(dir).unwrap();
        let pending = status(dir);
        assert_eq!(pending["ahead"], 0);
        assert_eq!(pending["upstream_health"], "push_failed");
        assert!(pending["commits_waiting"].is_null());
        assert_eq!(git(&secondary, &["rev-parse", "main"]), old);
        assert!(backup_status::render(dir, false)
            .unwrap()
            .contains("Commits waiting: unknown"));
        git_backup::push(dir).unwrap();
        assert_eq!(
            git(&secondary, &["rev-parse", "main"]),
            git(dir, &["rev-parse", "HEAD"])
        );
        assert_eq!(status(dir)["upstream_health"], "healthy");
    });
}

#[test]
fn first_push_fallback_keeps_a_rejected_secondary_mapping() {
    with_library(|dir, remote, _store| {
        git(dir, &["branch", "--unset-upstream"]);
        git(dir, &["branch", "secondary-source"]);
        git(
            dir,
            &["commit", "--allow-empty", "-m", "advanced elsewhere"],
        );
        git(dir, &["push", "origin", "main:refs/heads/secondary"]);
        git(
            dir,
            &[
                "config",
                "--add",
                "remote.origin.push",
                "refs/heads/main:refs/heads/main",
            ],
        );
        git(
            dir,
            &[
                "config",
                "--add",
                "remote.origin.push",
                "refs/heads/secondary-source:refs/heads/secondary",
            ],
        );
        git_backup::push(dir).unwrap_err();
        assert_eq!(
            git(dir, &["rev-parse", "--abbrev-ref", "@{upstream}"]),
            "origin/main"
        );
        assert_eq!(
            git(remote, &["rev-parse", "main"]),
            git(dir, &["rev-parse", "HEAD"])
        );
        let pending = status(dir);
        assert_eq!(pending["upstream_health"], "push_failed");
        assert!(pending["last_push_error"]
            .as_str()
            .unwrap()
            .contains("non-fast-forward"));
        assert!(pending["last_push_success_at"].is_null());
        git(dir, &["branch", "-f", "secondary-source", "HEAD"]);
        git_backup::push(dir).unwrap();
        assert_eq!(status(dir)["upstream_health"], "healthy");
    });
}

#[test]
fn a_successful_push_of_another_branch_is_not_a_successful_backup() {
    with_library(|dir, remote, _store| {
        git_backup::push(dir).unwrap();
        let last_success = status(dir)["last_push_success_at"].clone();
        assert!(last_success.is_string());
        let base = git(dir, &["rev-parse", "HEAD"]);
        git(dir, &["commit", "--allow-empty", "-m", "owed to main"]);
        git(dir, &["branch", "other"]);
        git(
            dir,
            &["remote", "set-url", "--push", "origin", "../offline.git"],
        );
        git_backup::push(dir).unwrap_err();
        git(
            dir,
            &[
                "remote",
                "set-url",
                "--delete",
                "--push",
                "origin",
                "../offline.git",
            ],
        );
        git(
            dir,
            &[
                "config",
                "remote.origin.push",
                "refs/heads/other:refs/heads/other",
            ],
        );
        git_backup::push(dir).unwrap_err();
        assert_eq!(
            git(remote, &["rev-parse", "other"]),
            git(dir, &["rev-parse", "HEAD"])
        );
        assert_eq!(git(remote, &["rev-parse", "main"]), base);
        git_backup::fetch_remote(dir).unwrap();
        let pending = status(dir);
        assert_eq!(pending["upstream_health"], "push_failed");
        assert_eq!(pending["last_push_success_at"], last_success);
        git(
            dir,
            &[
                "config",
                "--add",
                "remote.origin.push",
                "refs/heads/main:refs/heads/main",
            ],
        );
        git_backup::push(dir).unwrap();
        assert_eq!(
            git(remote, &["rev-parse", "main"]),
            git(dir, &["rev-parse", "HEAD"])
        );
        assert_eq!(status(dir)["upstream_health"], "healthy");
    });
}

#[test]
fn system_git_reports_the_partial_push_before_another_fetch() {
    verify_partial_push(|dir, _url| git_backup::push(dir));
}

#[test]
fn libgit2_reports_the_partial_push_before_another_fetch() {
    // The production selector reserves libgit2 for HTTP(S). Exercise its actual
    // branch and tag pushes on a file URL, with the same history recorder.
    verify_partial_push(|dir, url| {
        super::record_push(dir, git_backup::push_via_git2(dir, "main", url))
    });
}

fn verify_partial_push(push: impl Fn(&Path, &str) -> anyhow::Result<()>) {
    with_library(|dir, remote, store| {
        let url = reqwest::Url::from_file_path(remote).unwrap();
        git_backup::set_remote(dir, url.as_str()).unwrap();
        let owed = git(dir, &["rev-parse", "HEAD"]);
        git(dir, &["tag", "sm-v-partial"]);
        git(dir, &["commit", "--allow-empty", "-m", "branch transfer"]);
        let head = git(dir, &["rev-parse", "HEAD"]);
        let tag_ref = "refs/tags/sm-v-partial";
        git(dir, &["push", url.as_str(), "HEAD:refs/tags/sm-v-partial"]);
        assert_eq!(status(dir)["commits_waiting"], 1);
        let fetch_head = fs::read(dir.join(".git/FETCH_HEAD")).unwrap();

        push(dir, url.as_str()).unwrap_err();
        assert_eq!(git(remote, &["rev-parse", "HEAD"]), head);
        assert_eq!(git(remote, &["rev-parse", tag_ref]), head);
        let stored = store.get_setting(super::SETTING).unwrap().unwrap();
        let history: super::Stored = serde_json::from_str(&stored).unwrap();
        assert_eq!(history.snapshot_tags.unwrap()[tag_ref], owed);
        let failed = status(dir);
        assert_eq!(failed["consecutive_push_failures"], 1);
        assert!(failed["last_push_error"].is_string());
        assert!(failed["last_push_failure_at"].is_string());
        assert!(failed["last_push_success_at"].is_null());
        assert_eq!(failed["upstream_health"], "push_failed");
        assert_eq!(failed["commits_waiting"], 0);
        let plain = backup_status::render(dir, false).unwrap();
        assert!(plain.contains("Backup status: push_failed"));
        assert!(plain.contains("Commits waiting: 0"));
        let desktop = git_backup::get_status(dir).unwrap();
        assert_eq!(desktop.upstream_health, "push_failed");
        assert_eq!(desktop.commits_waiting, Some(0));
        assert_eq!(fs::read(dir.join(".git/FETCH_HEAD")).unwrap(), fetch_head);
        assert_eq!(store.get_setting(super::SETTING).unwrap(), Some(stored));

        git_backup::fetch_remote(dir).unwrap();
        assert_eq!(status(dir)["upstream_health"], "push_failed");
        git(remote, &["update-ref", tag_ref, &owed, &head]);
        assert_eq!(status(dir)["upstream_health"], "push_failed");
        git_backup::fetch_remote(dir).unwrap();
        let recovered = status(dir);
        assert_eq!(recovered["upstream_health"], "healthy");
        assert_eq!(
            recovered["last_push_failure_at"],
            failed["last_push_failure_at"]
        );
        assert_eq!(recovered["consecutive_push_failures"], 0);
        let saved = store.get_setting(super::SETTING).unwrap().unwrap();
        let history: super::Stored = serde_json::from_str(&saved).unwrap();
        assert!(history.snapshot_tags.is_none());
    });
}

#[test]
fn unavailable_refresh_after_a_branch_push_discards_the_superseded_count() {
    with_library(|dir, remote, _store| {
        git(dir, &["commit", "--allow-empty", "-m", "transfer while connected"]);
        assert_eq!(status(dir)["commits_waiting"], 1);
        // The current push has already connected when Git runs pre-push. Make
        // subsequent reads of the file remote fail without taking it offline.
        let hook = dir.join(".git/hooks/pre-push");
        fs::write(&hook, "#!/bin/sh\ngit config --local protocol.file.allow never\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
        }
        git_backup::push(dir).unwrap();
        assert_eq!(
            git(remote, &["rev-parse", "HEAD"]),
            git(dir, &["rev-parse", "HEAD"])
        );
        assert!(super::advertised_backup_refs(dir, "../remote.git", "refs/heads/main").is_err());
        let successful = status(dir);
        assert_eq!(successful["commits_waiting"], Value::Null);
        assert_eq!(successful["upstream_health"], "healthy");
        assert!(successful["last_push_success_at"].is_string());
        assert!(backup_status::render(dir, false)
            .unwrap()
            .contains("Commits waiting: unknown"));
        assert_eq!(git_backup::get_status(dir).unwrap().commits_waiting, None);
        git(dir, &["config", "--unset", "protocol.file.allow"]);
        git_backup::fetch_remote(dir).unwrap();
        assert_eq!(status(dir)["commits_waiting"], 0);
    });
}

fn all_settings(store: &SkillStore) -> Vec<(String, String)> {
    let conn = store.conn.lock().unwrap();
    let mut query = conn
        .prepare("SELECT key, value FROM settings ORDER BY key")
        .unwrap();
    let rows = query
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap();
    rows.map(Result::unwrap).collect()
}

/// Write `value` to `.git/config` as a writer holding its lock would.
fn write_file_evidence(dir: &Path, value: &str) {
    git(dir, &["config", "--local", super::BRANCH_EVIDENCE, value]);
}

fn pending_row(store: &SkillStore) -> Option<String> {
    all_settings(store)
        .into_iter()
        .find(|(key, _)| key == super::PENDING_EVIDENCE)
        .map(|(_, value)| value)
}

/// `path` as a POSIX shell names it.
fn shell_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// Run `snippet`, shell commands, once the `nth` read of origin from now
/// has answered and before that read ends. Returns the file that arms it.
fn after_read(dir: &Path, nth: u32, snippet: &str) -> std::path::PathBuf {
    after_reads(dir, &[(nth, snippet)]).remove(0)
}

/// [`after_read`] for several reads. Returns the files that arm them, in
/// order; each goes once its snippet has run.
fn after_reads(dir: &Path, snippets: &[(u32, &str)]) -> Vec<std::path::PathBuf> {
    let root = dir.parent().unwrap();
    let reads = root.join("reads");
    let hooks = root.join("read-hooks");
    let script = root.join("upload-pack.sh");
    fs::create_dir_all(&hooks).unwrap();
    fs::write(
        &script,
        format!(
            "read=$(( $(cat '{reads}') + 1 ))\n\
             echo $read > '{reads}'\n\
             git upload-pack \"$@\"\n\
             status=$?\n\
             if [ -e '{hooks}/'$read ]; then\n\
             . '{hooks}/'$read\n\
             rm '{hooks}/'$read\n\
             fi\n\
             exit $status\n",
            reads = shell_path(&reads),
            hooks = shell_path(&hooks),
        ),
    )
    .unwrap();
    let upload_pack = format!("sh '{}'", shell_path(&script));
    git(dir, &["config", "remote.origin.uploadpack", &upload_pack]);
    fs::write(&reads, "0").unwrap();
    snippets
        .iter()
        .map(|(nth, snippet)| {
            let armed = hooks.join(nth.to_string());
            fs::write(&armed, snippet).unwrap();
            armed
        })
        .collect()
}

/// Shell commands that create `stalled`, then wait for `resume` to appear,
/// for at most a minute.
fn stall_until(stalled: &Path, resume: &Path) -> String {
    format!(
        ": > '{stalled}'\n\
         tries=0\n\
         while [ ! -e '{resume}' ] && [ $tries -lt 600 ]; do\n\
         sleep 0.1\n\
         tries=$((tries + 1))\n\
         done",
        stalled = shell_path(stalled),
        resume = shell_path(resume),
    )
}

/// Wait for `done`, for at most `limit`. Returns whether it happened.
fn wait_until(limit: std::time::Duration, done: impl Fn() -> bool) -> bool {
    let deadline = std::time::Instant::now() + limit;
    while !done() {
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    true
}

#[test]
fn system_git_branch_push_under_a_config_lock_reports_the_delivered_count() {
    verify_push_under_config_lock(|dir, _url| git_backup::push(dir));
}

#[test]
fn libgit2_branch_push_under_a_config_lock_reports_the_delivered_count() {
    verify_push_under_config_lock(|dir, url| {
        super::record_push(dir, git_backup::push_via_git2(dir, "main", url))
    });
}

// Another Git process holds `.git/config.lock` while the branch is delivered,
// so the evidence the push supersedes cannot be rewritten in the file.
fn verify_push_under_config_lock(push: impl Fn(&Path, &str) -> anyhow::Result<()>) {
    with_library(|dir, remote, store| {
        let url = reqwest::Url::from_file_path(remote).unwrap();
        git_backup::set_remote(dir, url.as_str()).unwrap();
        git(
            dir,
            &[
                "commit",
                "--allow-empty",
                "-m",
                "delivered under a config lock",
            ],
        );
        assert_eq!(status(dir)["commits_waiting"], 1);

        let lock = dir.join(".git/config.lock");
        fs::write(&lock, "").unwrap();
        let config = fs::read(dir.join(".git/config")).unwrap();
        push(dir, url.as_str()).unwrap();
        assert_eq!(
            git(remote, &["rev-parse", "HEAD"]),
            git(dir, &["rev-parse", "HEAD"])
        );
        assert_eq!(fs::read(dir.join(".git/config")).unwrap(), config);

        let settings = all_settings(store);
        let delivered = status(dir);
        assert_eq!(delivered["upstream_health"], "healthy");
        assert_eq!(delivered["commits_waiting"], 0);
        assert!(backup_status::render(dir, false)
            .unwrap()
            .contains("Commits waiting: 0"));
        assert_eq!(
            git_backup::get_status(dir).unwrap().commits_waiting,
            Some(0)
        );
        assert_eq!(
            all_settings(store),
            settings,
            "status polling wrote settings"
        );
        assert_eq!(fs::read(dir.join(".git/config")).unwrap(), config);

        // A fetch while the lock is still held observes the same delivery.
        git_backup::fetch_remote(dir).unwrap();
        assert_eq!(status(dir)["commits_waiting"], 0);

        fs::remove_file(&lock).unwrap();
        assert_eq!(status(dir)["commits_waiting"], 0);
        git_backup::fetch_remote(dir).unwrap();
        assert_ne!(fs::read(dir.join(".git/config")).unwrap(), config);
        assert_eq!(status(dir)["commits_waiting"], 0);
        git(dir, &["commit", "--allow-empty", "-m", "after the lock"]);
        assert_eq!(status(dir)["commits_waiting"], 1);
    });
}

#[test]
fn config_lock_and_unreadable_destination_after_a_branch_push_leave_the_count_unknown() {
    with_library(|dir, remote, _store| {
        git(
            dir,
            &[
                "commit",
                "--allow-empty",
                "-m",
                "transfer under a config lock",
            ],
        );
        assert_eq!(status(dir)["commits_waiting"], 1);
        // The push has connected when Git runs pre-push. Make later reads of
        // the file remote fail, then hold the config lock as another writer.
        let hook = dir.join(".git/hooks/pre-push");
        fs::write(
            &hook,
            "#!/bin/sh\ngit config --local protocol.file.allow never\n: > \"$(git rev-parse --git-dir)/config.lock\"\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
        }
        git_backup::push(dir).unwrap();
        let lock = dir.join(".git/config.lock");
        assert!(lock.exists());
        assert_eq!(
            git(remote, &["rev-parse", "HEAD"]),
            git(dir, &["rev-parse", "HEAD"])
        );
        let pending = status(dir);
        assert_eq!(pending["upstream_health"], "healthy");
        assert_eq!(pending["commits_waiting"], Value::Null);
        assert!(backup_status::render(dir, false)
            .unwrap()
            .contains("Commits waiting: unknown"));
        assert_eq!(git_backup::get_status(dir).unwrap().commits_waiting, None);

        fs::remove_file(&lock).unwrap();
        fs::remove_file(&hook).unwrap();
        git(dir, &["config", "--unset", "protocol.file.allow"]);
        git_backup::fetch_remote(dir).unwrap();
        assert_eq!(status(dir)["commits_waiting"], 0);
    });
}

#[test]
fn first_push_to_an_empty_remote_under_a_config_lock_counts_its_delivery() {
    with_library(|dir, _old, _store| {
        let replacement = dir.parent().unwrap().join("empty.git");
        let url = replacement.to_str().unwrap();
        git(dir, &["init", "--bare", "--initial-branch=main", url]);
        git_backup::set_remote(dir, url).unwrap();
        assert_eq!(status(dir)["commits_waiting"], 1);

        let lock = dir.join(".git/config.lock");
        fs::write(&lock, "").unwrap();
        git_backup::push(dir).unwrap();
        assert_eq!(
            git(&replacement, &["rev-parse", "main"]),
            git(dir, &["rev-parse", "HEAD"])
        );
        assert_eq!(status(dir)["commits_waiting"], 0);
        fs::remove_file(&lock).unwrap();
        assert_eq!(status(dir)["commits_waiting"], 0);
    });
}

#[test]
fn destination_reset_after_a_locked_delivery_counts_from_the_reset_tip() {
    with_library(|dir, remote, _store| {
        let first = git(dir, &["rev-parse", "HEAD"]);
        git(
            dir,
            &[
                "commit",
                "--allow-empty",
                "-m",
                "delivered, then reset away",
            ],
        );
        let lock = dir.join(".git/config.lock");
        fs::write(&lock, "").unwrap();
        git_backup::push(dir).unwrap();
        assert_eq!(status(dir)["commits_waiting"], 0);

        // Another machine resets the destination to the tip the file still holds.
        git(remote, &["update-ref", "refs/heads/main", &first]);
        // A fetch outside the app moves the tracking ref past the pending tip.
        git(dir, &["fetch", "origin"]);
        assert_eq!(status(dir)["commits_waiting"], Value::Null);
        git_backup::fetch_remote(dir).unwrap();
        assert_eq!(status(dir)["commits_waiting"], 1);
        fs::remove_file(&lock).unwrap();
        assert_eq!(status(dir)["commits_waiting"], 1);
    });
}

#[test]
fn returning_to_a_reset_remote_does_not_revive_a_pending_count() {
    with_library(|dir, _old, _store| {
        let parent = dir.parent().unwrap();
        let away = parent.join("away.git");
        let away_url = away.to_str().unwrap();
        git_backup::set_remote(dir, away_url).unwrap(); // Offline: evidence forgotten.
        let first = git(dir, &["rev-parse", "HEAD"]);
        git(dir, &["init", "--bare", "--initial-branch=main", away_url]);
        git(dir, &["push", away_url, "main"]);
        git(dir, &["commit", "--allow-empty", "-m", "delivered away"]);
        let lock = dir.join(".git/config.lock");
        fs::write(&lock, "").unwrap();
        git_backup::push(dir).unwrap();
        assert_eq!(status(dir)["commits_waiting"], 0);
        fs::remove_file(&lock).unwrap();

        let other = parent.join("other.git");
        git_backup::set_remote(dir, other.to_str().unwrap()).unwrap();
        assert_eq!(status(dir)["commits_waiting"], Value::Null);
        // The first remote is reset, then unreachable while origin returns.
        git(&away, &["update-ref", "refs/heads/main", &first]);
        let offline = parent.join("away-offline.git");
        fs::rename(&away, &offline).unwrap();
        git_backup::set_remote(dir, away_url).unwrap();
        fs::rename(&offline, &away).unwrap();
        assert_eq!(status(dir)["commits_waiting"], Value::Null);
        git_backup::fetch_remote(dir).unwrap();
        assert_eq!(status(dir)["commits_waiting"], 1);
    });
}

#[test]
fn tracking_ref_moving_while_the_remote_answers_leaves_the_count_unknown() {
    with_library(|dir, remote, _store| {
        let first = git(dir, &["rev-parse", "HEAD"]);
        git(dir, &["commit", "--allow-empty", "-m", "reset while read"]);
        // The next read of origin answers with the delivered tip. Before the
        // read ends, origin is reset to the first commit and a concurrent
        // fetch moves the tracking ref there.
        let armed = after_read(
            dir,
            1,
            &format!(
                "git -C '{}' update-ref refs/heads/main {first}\n\
                 git -C '{}' update-ref refs/remotes/origin/main {first}",
                shell_path(remote),
                shell_path(dir),
            ),
        );
        git_backup::push(dir).unwrap();
        assert!(!armed.exists(), "the post-push read did not run");
        assert_eq!(git(remote, &["rev-parse", "main"]), first);
        assert_eq!(status(dir)["commits_waiting"], Value::Null);
        git_backup::fetch_remote(dir).unwrap();
        assert_eq!(status(dir)["commits_waiting"], 1);
    });
}

#[test]
fn pushes_outside_the_app_after_a_promoted_delivery_leave_the_count_unknown() {
    with_library(|dir, _remote, _store| {
        let first = git(dir, &["rev-parse", "HEAD"]);
        git(
            dir,
            &["commit", "--allow-empty", "-m", "delivered under a lock"],
        );
        let lock = dir.join(".git/config.lock");
        fs::write(&lock, "").unwrap();
        git_backup::push(dir).unwrap();
        fs::remove_file(&lock).unwrap();
        git_backup::fetch_remote(dir).unwrap();
        assert_eq!(status(dir)["commits_waiting"], 0);

        git(
            dir,
            &["commit", "--allow-empty", "-m", "pushed outside the app"],
        );
        git(dir, &["push", "origin", "main"]);
        assert_eq!(status(dir)["commits_waiting"], Value::Null);
        git_backup::fetch_remote(dir).unwrap();
        assert_eq!(status(dir)["commits_waiting"], 0);

        let reset = format!("{first}:refs/heads/main");
        git(dir, &["push", "--force", "origin", &reset]);
        assert_eq!(status(dir)["commits_waiting"], Value::Null);
        git_backup::fetch_remote(dir).unwrap();
        assert_eq!(status(dir)["commits_waiting"], 2);
    });
}

#[test]
fn malformed_pending_evidence_leaves_the_count_unknown_without_writes() {
    with_library(|dir, _remote, store| {
        assert_eq!(status(dir)["commits_waiting"], 0);
        store
            .set_setting(super::PENDING_EVIDENCE, "{not json")
            .unwrap();
        let settings = all_settings(store);
        let config = fs::read(dir.join(".git/config")).unwrap();
        assert_eq!(status(dir)["commits_waiting"], Value::Null);
        assert_eq!(git_backup::get_status(dir).unwrap().commits_waiting, None);
        assert_eq!(
            all_settings(store),
            settings,
            "status polling wrote settings"
        );
        assert_eq!(fs::read(dir.join(".git/config")).unwrap(), config);
    });
}

#[test]
fn config_lock_and_settings_writer_during_delivery_leave_the_count_unknown() {
    with_library(|dir, remote, store| {
        git(
            dir,
            &["commit", "--allow-empty", "-m", "delivered under two locks"],
        );
        assert_eq!(status(dir)["commits_waiting"], 1);
        let lock = dir.join(".git/config.lock");
        fs::write(&lock, "").unwrap();
        let mut conn = store.conn.lock().unwrap();
        let writer = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        // The branch arrives; neither the file nor the settings take a record.
        let pushed = git_backup::push(dir);
        assert_eq!(
            git(remote, &["rev-parse", "main"]),
            git(dir, &["rev-parse", "HEAD"])
        );
        assert_eq!(status(dir)["commits_waiting"], Value::Null);
        writer.rollback().unwrap();
        drop(conn);
        assert!(pushed.is_err(), "push history could not be saved");
        fs::remove_file(&lock).unwrap();
        assert_eq!(status(dir)["commits_waiting"], Value::Null);
        git_backup::fetch_remote(dir).unwrap();
        assert_eq!(status(dir)["commits_waiting"], 0);
    });
}

#[test]
fn an_absence_seen_past_a_stale_tracking_ref_ends_when_the_branch_arrives() {
    with_library(|dir, _old, _store| {
        let empty = dir.parent().unwrap().join("empty.git");
        let url = empty.to_str().unwrap();
        git(dir, &["init", "--bare", "--initial-branch=main", url]);
        // Git's fetch leaves the old remote's tracking ref behind.
        git_backup::set_remote(dir, url).unwrap();
        assert_eq!(status(dir)["commits_waiting"], 1);
        git(dir, &["push", "origin", "main"]); // Delivered outside the app.
        assert_eq!(status(dir)["commits_waiting"], Value::Null);
        git_backup::fetch_remote(dir).unwrap();
        assert_eq!(status(dir)["commits_waiting"], 0);
    });
}

#[test]
fn a_deleted_remote_branch_seen_under_both_locks_leaves_the_count_unknown() {
    with_library(|dir, remote, store| {
        assert_eq!(status(dir)["commits_waiting"], 0);
        // Deleted outside the app.
        git(remote, &["update-ref", "-d", "refs/heads/main"]);
        // Another Git process takes the config lock once setup has fetched.
        let lock = dir.join(".git/config.lock");
        let armed = after_read(dir, 1, &format!(": > '{}'", shell_path(&lock)));
        let mut conn = store.conn.lock().unwrap();
        let writer = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        git_backup::set_remote(dir, "../remote.git").unwrap();
        assert!(!armed.exists() && lock.exists(), "setup did not fetch");
        assert_eq!(status(dir)["commits_waiting"], Value::Null);
        writer.rollback().unwrap();
        drop(conn);
        fs::remove_file(&lock).unwrap();
        assert_eq!(status(dir)["commits_waiting"], Value::Null);
        git_backup::push(dir).unwrap();
        assert_eq!(status(dir)["commits_waiting"], 0);
    });
}

#[test]
fn a_remote_reset_seen_under_both_locks_leaves_the_count_unknown() {
    with_library(|dir, remote, store| {
        let first = git(dir, &["rev-parse", "HEAD"]);
        git(dir, &["commit", "--allow-empty", "-m", "second"]);
        git_backup::push(dir).unwrap();
        assert_eq!(status(dir)["commits_waiting"], 0);
        // Once setup has fetched, another machine resets origin to the first
        // commit and another Git process takes the config lock.
        let lock = dir.join(".git/config.lock");
        let armed = after_read(
            dir,
            1,
            &format!(
                "git -C '{}' update-ref refs/heads/main {first}\n\
                 : > '{}'",
                shell_path(remote),
                shell_path(&lock),
            ),
        );
        let mut conn = store.conn.lock().unwrap();
        let writer = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        git_backup::set_remote(dir, "../remote.git").unwrap();
        assert!(!armed.exists() && lock.exists(), "setup did not fetch");
        assert_eq!(status(dir)["commits_waiting"], Value::Null);
        writer.rollback().unwrap();
        drop(conn);
        fs::remove_file(&lock).unwrap();
        assert_eq!(status(dir)["commits_waiting"], Value::Null);
        git_backup::fetch_remote(dir).unwrap();
        assert_eq!(status(dir)["commits_waiting"], 1);
    });
}

#[test]
fn interleaved_writers_keep_the_later_observation_or_leave_the_count_unknown() {
    with_library(|dir, _remote, store| {
        git(dir, &["commit", "--allow-empty", "-m", "second"]);
        // Writer A replaces the file's evidence; its cleanup comes later.
        let replaced = git(dir, &["config", "--local", super::BRANCH_EVIDENCE]);
        let written = super::with_token(super::FORGOTTEN_EVIDENCE);
        write_file_evidence(dir, &written);
        assert_eq!(status(dir)["commits_waiting"], Value::Null);

        // Writer B delivers the branch while the file is locked.
        let lock = dir.join(".git/config.lock");
        fs::write(&lock, "").unwrap();
        git_backup::push(dir).unwrap();
        fs::remove_file(&lock).unwrap();
        let later = pending_row(store).expect("writer B kept no pending evidence");
        assert_eq!(status(dir)["commits_waiting"], 0);

        // Writer A read no pending row before it wrote.
        let repo = git2::Repository::open(dir).unwrap();
        let nothing = super::SeenPending::Nothing;
        super::settle_written_evidence(dir, &repo, Some(&replaced), &nothing, &written);
        assert_eq!(pending_row(store).as_deref(), Some(later.as_str()));
        assert_eq!(status(dir)["commits_waiting"], 0);

        // A delayed writer read the stores before writer A wrote.
        let delayed = super::PendingEvidence {
            replaces: Some(replaced),
            evidence: super::with_token(super::FORGOTTEN_EVIDENCE),
        };
        super::keep_pending_evidence(dir, &delayed, &nothing).unwrap();
        assert_eq!(pending_row(store).as_deref(), Some(later.as_str()));
        assert_eq!(status(dir)["commits_waiting"], 0);

        // Writer C saw writer A's value but not writer B's row, and writes the
        // same tip writer B saw: the two cannot be ordered.
        let observed: super::PendingEvidence = serde_json::from_str(&later).unwrap();
        let concurrent = super::with_token(super::without_token(&observed.evidence));
        write_file_evidence(dir, &concurrent);
        super::settle_written_evidence(dir, &repo, Some(&written), &nothing, &concurrent);
        assert_eq!(pending_row(store), None);
        assert_eq!(status(dir)["commits_waiting"], Value::Null);
        git_backup::fetch_remote(dir).unwrap();
        assert_eq!(status(dir)["commits_waiting"], 0);
    });
}

#[test]
fn a_push_racing_the_prune_of_a_stale_tracking_ref_leaves_no_false_count() {
    with_library(|dir, remote, _store| {
        // Deleted outside the app.
        git(remote, &["update-ref", "-d", "refs/heads/main"]);
        // Setup fetches, then asks origin for the branch. Once origin has
        // answered that it is missing, a push outside the app delivers it.
        let dir_path = shell_path(dir);
        let push = format!("git -C '{dir_path}' push -q origin main >/dev/null 2>&1");
        let armed = after_read(dir, 2, &push);
        git_backup::set_remote(dir, "../remote.git").unwrap();
        assert!(!armed.exists(), "the push did not race the prune");
        let head = git(dir, &["rev-parse", "HEAD"]);
        assert_eq!(git(remote, &["rev-parse", "main"]), head);
        assert_eq!(status(dir)["commits_waiting"], Value::Null);
        // The pruned tracking ref is back where the push left origin.
        assert_eq!(git(dir, &["rev-parse", "refs/remotes/origin/main"]), head);
        let summary = git(dir, &["status", "-sb"]);
        assert!(!summary.contains("[gone]"), "{summary}");
        git_backup::fetch_remote(dir).unwrap();
        assert_eq!(status(dir)["commits_waiting"], 0);
    });
}

#[test]
fn an_older_network_observation_cannot_replace_a_later_one() {
    with_library(|dir, remote, _store| {
        let first = git(dir, &["rev-parse", "HEAD"]);
        git(dir, &["commit", "--allow-empty", "-m", "second"]);
        git_backup::push(dir).unwrap();
        // With the evidence retired, the next fetch asks origin for the branch.
        super::forget_branch_evidence(dir).unwrap();
        let root = dir.parent().unwrap();
        let (stalled, resume) = (root.join("stalled"), root.join("resume"));
        // The fetch's second read answers with the delivered tip and stalls.
        // Setup's fetch reads third; once it has answered, origin is reset
        // to the first commit.
        let stall = stall_until(&stalled, &resume);
        let reset = format!(
            "git -C '{}' update-ref refs/heads/main {first}",
            shell_path(remote)
        );
        let armed = after_reads(dir, &[(2, &stall), (3, &reset)]);
        let limit = std::time::Duration::from_secs(60);
        std::thread::scope(|scope| {
            let fetch = scope.spawn(|| git_backup::fetch_remote(dir));
            let has_stalled = wait_until(limit, || stalled.exists());
            assert!(has_stalled, "the fetch never stalled");
            let setup = scope.spawn(|| git_backup::set_remote(dir, "../remote.git"));
            let was_reset = wait_until(limit, || !armed[1].exists());
            assert!(was_reset, "origin was never reset");
            // Setup sees the reset unless it waits for the stalled fetch.
            wait_until(std::time::Duration::from_secs(3), || setup.is_finished());
            fs::write(&resume, "").unwrap();
            fetch.join().unwrap().unwrap();
            setup.join().unwrap().unwrap();
        });
        assert_eq!(git(remote, &["rev-parse", "main"]), first);
        assert_eq!(status(dir)["commits_waiting"], Value::Null);
        git_backup::fetch_remote(dir).unwrap();
        assert_eq!(status(dir)["commits_waiting"], 1);
    });
}

#[test]
fn a_fetch_finishing_late_cannot_confirm_the_file_over_a_later_observation() {
    with_library(|dir, remote, store| {
        let first = git(dir, &["rev-parse", "HEAD"]);
        git(dir, &["commit", "--allow-empty", "-m", "second"]);
        git_backup::push(dir).unwrap();
        assert_eq!(status(dir)["commits_waiting"], 0);
        let root = dir.parent().unwrap();
        let (stalled, resume) = (root.join("stalled"), root.join("resume"));
        // The fetch stalls once origin has sent the delivered tip. Setup's
        // fetch reads second; once it has answered, origin is reset to the
        // first commit and another Git process takes the config lock.
        let lock = dir.join(".git/config.lock");
        let stall = stall_until(&stalled, &resume);
        let reset = format!(
            "git -C '{}' update-ref refs/heads/main {first}\n\
             : > '{}'",
            shell_path(remote),
            shell_path(&lock),
        );
        let armed = after_reads(dir, &[(1, &stall), (2, &reset)]);
        let limit = std::time::Duration::from_secs(60);
        std::thread::scope(|scope| {
            let fetch = scope.spawn(|| git_backup::fetch_remote(dir));
            let has_stalled = wait_until(limit, || stalled.exists());
            assert!(has_stalled, "the fetch never stalled");
            git_backup::set_remote(dir, "../remote.git").unwrap();
            assert!(!armed[1].exists(), "origin was never reset");
            assert!(pending_row(store).is_some(), "setup kept nothing pending");
            assert_eq!(status(dir)["commits_waiting"], Value::Null);
            fs::remove_file(&lock).unwrap();
            fs::write(&resume, "").unwrap();
            fetch.join().unwrap().unwrap();
        });
        assert_eq!(git(remote, &["rev-parse", "main"]), first);
        assert_eq!(status(dir)["commits_waiting"], Value::Null);
        git_backup::fetch_remote(dir).unwrap();
        assert_eq!(status(dir)["commits_waiting"], 1);
    });
}

#[test]
fn a_custom_fetch_mapping_keeps_its_tracking_ref_and_the_count_unknown() {
    with_library(|dir, remote, _store| {
        git(dir, &["push", "origin", "main:release"]);
        git(remote, &["update-ref", "-d", "refs/heads/main"]);
        let mapping = "+refs/heads/release:refs/remotes/origin/main";
        git(dir, &["config", "remote.origin.fetch", mapping]);
        let release = git(remote, &["rev-parse", "release"]);
        git_backup::set_remote(dir, "../remote.git").unwrap();
        assert_eq!(git_backup::get_status(dir).unwrap().commits_waiting, None);
        let tracking = git(dir, &["rev-parse", "refs/remotes/origin/main"]);
        assert_eq!(tracking, release);
    });
}

#[test]
fn a_delayed_cleanup_keeps_a_pending_row_over_a_later_value() {
    with_library(|dir, remote, store| {
        let first = git(dir, &["rev-parse", "HEAD"]);
        git(dir, &["commit", "--allow-empty", "-m", "second"]);
        git_backup::push(dir).unwrap();
        assert_eq!(status(dir)["commits_waiting"], 0);
        let repo = git2::Repository::open(dir).unwrap();
        let replaced = git(dir, &["config", "--local", super::BRANCH_EVIDENCE]);
        let delivered = super::without_token(&replaced).to_owned();

        // Writer A writes the delivered tip and stalls before its cleanup.
        let seen_by_a = super::SeenPending::read(dir);
        let written_by_a = super::with_token(&delivered);
        write_file_evidence(dir, &written_by_a);
        // Writer C writes the same tip again and tidies up.
        let written_by_c = super::with_token(&delivered);
        write_file_evidence(dir, &written_by_c);
        let nothing = super::SeenPending::Nothing;
        super::settle_written_evidence(dir, &repo, Some(&written_by_a), &nothing, &written_by_c);
        assert_eq!(status(dir)["commits_waiting"], 0);

        // Origin is reset behind HEAD, and writer D sees it while the file
        // is locked.
        git(remote, &["update-ref", "refs/heads/main", &first]);
        let lock = dir.join(".git/config.lock");
        fs::write(&lock, "").unwrap();
        super::refresh_branch_evidence(dir, "../remote.git", "main").unwrap();
        fs::remove_file(&lock).unwrap();
        let later = pending_row(store).expect("writer D kept no pending evidence");
        assert_eq!(status(dir)["commits_waiting"], Value::Null);

        // Writer A resumes.
        super::settle_written_evidence(dir, &repo, Some(&replaced), &seen_by_a, &written_by_a);
        assert_eq!(pending_row(store).as_deref(), Some(later.as_str()));
        assert_eq!(status(dir)["commits_waiting"], Value::Null);
        git_backup::fetch_remote(dir).unwrap();
        assert_eq!(status(dir)["commits_waiting"], 1);
    });
}

#[test]
fn a_cleanup_the_settings_refuse_leaves_the_count_unknown() {
    with_library(|dir, _remote, store| {
        git(dir, &["commit", "--allow-empty", "-m", "second"]);
        let mut conn = store.conn.lock().unwrap();
        let writer = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        // The file takes the delivered tip, but no cleanup can read the
        // settings to rule out a later observation kept there.
        let pushed = git_backup::push(dir);
        assert_eq!(status(dir)["commits_waiting"], Value::Null);
        writer.rollback().unwrap();
        drop(conn);
        assert!(pushed.is_err(), "push history could not be saved");
        assert_eq!(status(dir)["commits_waiting"], Value::Null);
        git_backup::fetch_remote(dir).unwrap();
        assert_eq!(status(dir)["commits_waiting"], 0);
    });
}

#[test]
fn branch_success_does_not_clear_rejected_snapshot_on_a_separate_push_url() {
    with_library(|dir, fetch_remote, _store| {
        let destination = dir.parent().unwrap().join("push.git");
        git(dir, &["init", "--bare", destination.to_str().unwrap()]);
        git(
            dir,
            &[
                "remote",
                "set-url",
                "--push",
                "origin",
                destination.to_str().unwrap(),
            ],
        );
        git(dir, &["tag", "sm-v-test"]);
        git(
            dir,
            &[
                "push",
                fetch_remote.to_str().unwrap(),
                "refs/tags/sm-v-test",
            ],
        );
        git(dir, &["commit", "--allow-empty", "-m", "latest"]);
        git(dir, &["push", fetch_remote.to_str().unwrap(), "main"]);
        // Same tag name but wrong object at the push destination.
        git(
            dir,
            &[
                "push",
                destination.to_str().unwrap(),
                "HEAD:refs/tags/sm-v-test",
            ],
        );
        git_backup::push(dir).unwrap_err();
        assert_eq!(
            git(&destination, &["rev-parse", "main"]),
            git(dir, &["rev-parse", "HEAD"])
        );
        assert!(status(dir)["commits_waiting"].is_null());
        assert!(backup_status::render(dir, false)
            .unwrap()
            .contains("Commits waiting: unknown"));
        git_backup::fetch_remote(dir).unwrap();
        assert_eq!(status(dir)["upstream_health"], "push_failed");
        // A disappeared local tag is still owed to the destination.
        git(dir, &["tag", "-d", "sm-v-test"]);
        git_backup::push(dir).unwrap_err();
        git_backup::fetch_remote(dir).unwrap();
        assert_eq!(status(dir)["upstream_health"], "push_failed");
        git(
            dir,
            &[
                "push",
                "--force",
                destination.to_str().unwrap(),
                "HEAD~1:refs/tags/sm-v-test",
            ],
        );
        git_backup::fetch_remote(dir).unwrap();
        assert_eq!(status(dir)["upstream_health"], "healthy");
    });
}
