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

#[test]
fn failed_and_recovered_pushes_reach_both_cli_formats() {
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
    git(&dir, &["commit", "--allow-empty", "-m", "second"]);

    let remote = temp.path().join("remote.git");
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
        let err = git_backup::push(&dir).unwrap_err().to_string();
        assert!(!err.contains("secret"));
        let failed = status(&dir);
        assert_eq!(failed["upstream_health"], "push_failed");
        assert_eq!(failed["consecutive_push_failures"], count);
        assert_eq!(failed["commits_waiting"], 1);
        assert!(failed["last_push_failure_at"].is_string());
        assert!(failed["last_push_error"]
            .as_str()
            .unwrap()
            .contains("https://example.com/repo"));
        let plain = backup_status::render(&dir, false).unwrap();
        assert!(plain.contains("push_failed") && plain.contains("Commits waiting: 1"));
        assert!(!plain.contains("secret"));
    }
    let failed_at = status(&dir)["last_push_failure_at"].clone();
    let stored = store.get_setting("backup_push_health").unwrap().unwrap();
    assert!(!stored.contains("secret"));
    fs::remove_file(hook).unwrap();
    git_backup::push(&dir).unwrap();
    let recovered = status(&dir);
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
        &dir,
        &[
            "remote",
            "set-url",
            "--push",
            "origin",
            "../unavailable.git",
        ],
    );
    git_backup::push(&dir).unwrap_err();
    assert_eq!(status(&dir)["upstream_health"], "push_failed");
    git_backup::fetch_remote(&dir).unwrap();
    assert_eq!(status(&dir)["upstream_health"], "healthy");

    // Push via the bare path: unlike pushing to origin, this leaves the local
    // remote-tracking ref stale until fetch, like an external machine's push.
    git(&dir, &["commit", "--allow-empty", "-m", "third"]);
    git_backup::push(&dir).unwrap_err();
    git(&dir, &["push", remote.to_str().unwrap(), "main"]);
    assert_eq!(status(&dir)["upstream_health"], "push_failed");
    git_backup::fetch_remote(&dir).unwrap();
    let external = status(&dir);
    assert_eq!(external["upstream_health"], "healthy");
    assert_eq!(external["last_push_error"], Value::Null);
    assert_eq!(external["consecutive_push_failures"], 0);
    assert_eq!(
        external["last_push_success_at"],
        recovered["last_push_success_at"]
    );
    assert_eq!(git(&dir, &["status", "--porcelain"]), "");
}
