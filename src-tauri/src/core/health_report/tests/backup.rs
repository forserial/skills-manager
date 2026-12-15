//! When the backup needs the owner: not when none is set up, but whenever
//! one is set up and its pushes cannot be trusted to land, its state cannot
//! be read, or a check could not reach it.

use super::*;

/// A library whose backup pushes to a bare repository, `remote.git` in the
/// scratch folder, and has pushed once. Returns the remote.
fn pushed_backup(lib: &Library) -> PathBuf {
    let dir = central_repo::skills_dir();
    let remote = lib.tmp.path().join("remote.git");
    git(
        lib.tmp.path(),
        &["init", "-q", "--bare", "-b", "main", "remote.git"],
    );
    git_backup::init_repo_unlocked(&dir, "Test Device").unwrap();
    git_backup::set_remote_unlocked(&dir, &file_url(&remote)).unwrap();
    git_backup::push(&dir).unwrap();
    remote
}

fn backup_verdict(json: &Value) -> (&Value, &Value, &Value) {
    let backup = &json["backup"];
    (
        &backup["status"],
        &backup["configured"],
        &backup["needs_owner"],
    )
}

#[test]
fn a_backup_that_is_not_set_up_needs_nothing() {
    git_credentials::use_mock_keyring();
    let lib = library();
    let dir = central_repo::skills_dir();
    git_backup::init_repo_unlocked(&dir, "Test Device").unwrap();

    let (_, json, exit_code) = health(&lib.store, false);
    assert_eq!(exit_code, 0);
    assert_eq!(
        backup_verdict(&json),
        (&json!("no_remote"), &json!(false), &json!(false))
    );
    // The policy sm-2eo.6 fixed: a stored token is offered first.
    assert_eq!(json["backup"]["prefer_stored_token"], true);
}

#[test]
fn a_backup_whose_pushes_have_nowhere_to_land_needs_the_owner() {
    git_credentials::use_mock_keyring();
    let lib = library();
    let store = &lib.store;
    let dir = central_repo::skills_dir();

    // No upstream yet: nothing was ever pushed.
    git(
        lib.tmp.path(),
        &["init", "-q", "--bare", "-b", "main", "remote.git"],
    );
    git_backup::init_repo_unlocked(&dir, "Test Device").unwrap();
    git_backup::set_remote_unlocked(&dir, &file_url(&lib.tmp.path().join("remote.git"))).unwrap();
    let (_, json, exit_code) = health(store, false);
    assert_eq!(
        backup_verdict(&json),
        (&json!("no_upstream"), &json!(true), &json!(true))
    );
    assert_eq!(exit_code, 3);

    git_backup::push(&dir).unwrap();
    let (_, json, exit_code) = health(store, false);
    assert_eq!(
        backup_verdict(&json),
        (&json!("healthy"), &json!(true), &json!(false))
    );
    assert_eq!(exit_code, 0);

    // A detached HEAD pushes no branch.
    git(&dir, &["checkout", "-q", "--detach"]);
    let (_, json, exit_code) = health(store, false);
    assert_eq!(
        backup_verdict(&json),
        (&json!("detached"), &json!(true), &json!(true))
    );
    assert_eq!(exit_code, 3);
    git(&dir, &["checkout", "-q", "main"]);

    // The remote's branch shares no history with the library's.
    let other = lib.tmp.path().join("other");
    write(&other, "elsewhere.md", "another library\n");
    git(&other, &["init", "-q", "-b", "main"]);
    git(&other, &["add", "-A"]);
    git(&other, &["commit", "-qm", "elsewhere"]);
    let remote = file_url(&lib.tmp.path().join("remote.git"));
    git(&other, &["push", "-q", "--force", &remote, "main"]);
    git(&dir, &["fetch", "-q", "origin"]);
    let (_, json, exit_code) = health(store, false);
    assert_eq!(
        backup_verdict(&json),
        (&json!("unrelated_histories"), &json!(true), &json!(true))
    );
    assert_eq!(exit_code, 3);
}

#[test]
fn a_backup_status_that_cannot_be_read_needs_the_owner_and_says_why() {
    git_credentials::use_mock_keyring();
    let lib = library();
    let store = &lib.store;
    pushed_backup(&lib);
    store
        .set_setting("backup_push_health", "{ not the push history")
        .unwrap();

    let (_, json, exit_code) = health(store, false);
    assert_eq!(exit_code, 3);
    assert_eq!(
        backup_verdict(&json),
        (&json!("unknown"), &json!(true), &json!(true))
    );
    let error = json["backup"]["last_error"].as_str().unwrap();
    assert!(
        error.starts_with("Could not read the backup status"),
        "{error}"
    );
    let text = plain(store);
    assert!(
        text.contains("\nBackup: unknown — needs the owner\n"),
        "{text}"
    );
    assert!(!text.contains("not configured"), "{text}");
}

/// A backup whose Git configuration cannot be read is no backup that is
/// not set up: nothing says where, or whether, it pushes.
#[test]
fn a_backup_whose_git_config_cannot_be_read_needs_the_owner() {
    git_credentials::use_mock_keyring();
    let lib = library();
    let store = &lib.store;
    pushed_backup(&lib);
    fs::write(
        central_repo::skills_dir().join(".git").join("config"),
        "[remote \"origin\"\n\turl = \"unterminated\n",
    )
    .unwrap();

    for check in [false, true] {
        let (_, json, exit_code) = health(store, check);
        assert_eq!(exit_code, 3, "--check {check}: {json}");
        assert_eq!(
            json["backup"]["needs_owner"],
            json!(true),
            "--check {check}"
        );
        assert_ne!(
            json["backup"]["status"],
            json!("no_remote"),
            "--check {check}"
        );
    }
}

/// A backup repository git cannot open is no library without an origin,
/// though its configuration still names one and git reads configuration
/// from elsewhere all the same.
#[test]
fn a_backup_repository_git_cannot_open_needs_the_owner() {
    git_credentials::use_mock_keyring();
    let lib = library();
    let store = &lib.store;
    pushed_backup(&lib);
    let git_dir = central_repo::skills_dir().join(".git");
    fs::rename(git_dir.join("HEAD"), lib.tmp.path().join("HEAD.aside")).unwrap();
    assert!(fs::read_to_string(git_dir.join("config"))
        .unwrap()
        .contains("[remote \"origin\"]"));

    for check in [false, true] {
        let (_, json, exit_code) = health(store, check);
        assert_eq!(
            (exit_code, backup_verdict(&json)),
            (3, (&json!("unknown"), &json!(true), &json!(true))),
            "--check {check}: {}",
            json["backup"]
        );
    }
}

#[test]
fn a_check_that_cannot_reach_the_backup_remote_needs_the_owner() {
    git_credentials::use_mock_keyring();
    let lib = library();
    let store = &lib.store;
    let remote = pushed_backup(&lib);

    let (_, json, exit_code) = health(store, true);
    assert_eq!(exit_code, 0, "{json}");
    assert!(json["backup"]["fetch_error"].is_null());

    fs::rename(&remote, lib.tmp.path().join("moved.git")).unwrap();
    let (_, json, exit_code) = health(store, true);
    assert_eq!(exit_code, 3);
    assert_eq!(json["backup"]["needs_owner"], true);
    assert!(json["backup"]["fetch_error"].as_str().is_some(), "{json}");
    assert!(
        plain(store).contains("\nBackup: healthy\n"),
        "a report from the record does not repeat a check's failure"
    );
}

/// With a push URL of its own, origin is two remotes: each is listed with
/// the contacts its own address made.
#[test]
fn a_backup_with_a_push_url_lists_the_fetch_and_push_remotes_apart() {
    git_credentials::use_mock_keyring();
    let lib = library();
    let dir = central_repo::skills_dir();
    let fetch_url = "https://fetch.test/team/backup.git";
    let push_url = "https://push.test/team/backup.git";
    git_backup::init_repo_unlocked(&dir, "Test Device").unwrap();
    git(&dir, &["remote", "add", "origin", fetch_url]);
    git(&dir, &["remote", "set-url", "--push", "origin", push_url]);
    remote_contacts::note_backup_success(&dir, push_url, CredentialSource::CredentialHelper);

    let (_, json, _) = health(&lib.store, false);
    let rows: Vec<(&Value, &Value, bool)> = json["remotes"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|remote| remote["scope"] == "backup")
        .map(|remote| {
            (
                &remote["role"],
                &remote["url"],
                remote["last_successful_contact"].is_string(),
            )
        })
        .collect();
    assert_eq!(
        rows,
        [
            (
                &json!("fetch"),
                &json!("https://fetch.test/team/backup"),
                false
            ),
            (
                &json!("push"),
                &json!("https://push.test/team/backup"),
                true
            ),
        ]
    );
}

/// The push history is kept for origin as a whole: a push address set since
/// the last push was never contacted, and its row says so. The backup card
/// still has the history.
#[test]
fn a_push_address_set_since_the_last_push_inherits_no_contact() {
    git_credentials::use_mock_keyring();
    let lib = library();
    let store = &lib.store;
    pushed_backup(&lib);
    let other = lib.tmp.path().join("other.git");
    git(
        lib.tmp.path(),
        &["init", "-q", "--bare", "-b", "main", "other.git"],
    );
    let dir = central_repo::skills_dir();
    git(
        &dir,
        &["remote", "set-url", "--push", "origin", &file_url(&other)],
    );

    let (report, json, _) = health(store, false);
    let push_row = report
        .remotes
        .iter()
        .find(|remote| remote.role == RemoteRole::Push)
        .unwrap_or_else(|| panic!("no push row: {json}"));
    assert_eq!(push_row.last_successful_contact, None, "{json}");
    assert_eq!(push_row.consecutive_failures, 0);
    assert!(report.backup.last_successful_push.is_some(), "{json}");
}

/// The Backup card and the backup's rows name the credential of the contact
/// that ended last, even when an earlier contact's record arrives after it.
#[test]
fn a_late_record_of_an_earlier_backup_contact_changes_no_credential_shown() {
    git_credentials::use_mock_keyring();
    let lib = library();
    let url = file_url(&pushed_backup(&lib));
    let dir = central_repo::skills_dir();
    let earlier = Utc::now() + chrono::TimeDelta::seconds(1);
    let later = earlier + chrono::TimeDelta::seconds(1);

    backup_identity::record_backup_contact_at(
        &dir,
        &url,
        CredentialSource::CredentialHelper,
        later,
    );
    backup_identity::record_backup_contact_at(&dir, &url, CredentialSource::StoredToken, earlier);

    let (_, json, _) = health(&lib.store, false);
    assert_eq!(
        json["backup"]["credential_source"], "credential_helper",
        "{json}"
    );
    let backup_rows: Vec<&Value> = json["remotes"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|remote| remote["scope"] == "backup")
        .collect();
    assert!(!backup_rows.is_empty(), "{json}");
    for row in backup_rows {
        assert_eq!(row["credential_source"], "credential_helper", "{row}");
    }
}

/// An origin the repository's configuration takes from an `[include]` is the
/// backup's remote like any other: a check fetches from it, and finds it gone.
#[test]
fn an_origin_set_in_an_included_config_is_checked() {
    git_credentials::use_mock_keyring();
    let lib = library();
    let remote = pushed_backup(&lib);
    let dir = central_repo::skills_dir();
    let url = git(&dir, &["config", "--get", "remote.origin.url"]);
    git(&dir, &["config", "--remove-section", "remote.origin"]);
    write(
        &dir,
        ".git/origin.inc",
        &format!(
            "[remote \"origin\"]\n\turl = {url}\n\tfetch = +refs/heads/*:refs/remotes/origin/*\n"
        ),
    );
    git(&dir, &["config", "include.path", "origin.inc"]);
    assert_eq!(git(&dir, &["remote", "get-url", "origin"]), url);
    fs::rename(&remote, lib.tmp.path().join("remote.aside")).unwrap();

    let (_, json, exit_code) = health(&lib.store, true);

    assert_eq!(exit_code, 3, "{json}");
    assert_eq!(json["backup"]["configured"], true, "{json}");
    assert_eq!(json["backup"]["needs_owner"], true, "{json}");
    assert!(json["backup"]["fetch_error"].is_string(), "{json}");
}

/// An origin set only in the worktree's own configuration
/// (`extensions.worktreeConfig`) is the backup's remote as status reads it:
/// a check fetches from it, and finds it gone.
#[test]
fn an_origin_set_in_the_worktree_config_is_checked() {
    git_credentials::use_mock_keyring();
    let lib = library();
    let remote = pushed_backup(&lib);
    let dir = central_repo::skills_dir();
    let url = git(&dir, &["config", "--get", "remote.origin.url"]);
    git(&dir, &["config", "core.repositoryformatversion", "1"]);
    git(&dir, &["config", "extensions.worktreeConfig", "true"]);
    git(&dir, &["config", "--worktree", "remote.origin.url", &url]);
    git(&dir, &["config", "--local", "--unset", "remote.origin.url"]);
    assert_eq!(git(&dir, &["remote", "get-url", "origin"]), url);
    fs::rename(&remote, lib.tmp.path().join("remote.aside")).unwrap();

    let (_, json, exit_code) = health(&lib.store, true);

    assert_eq!(exit_code, 3, "{json}");
    assert_eq!(json["backup"]["configured"], true, "{json}");
    assert_eq!(json["backup"]["needs_owner"], true, "{json}");
    assert!(json["backup"]["fetch_error"].is_string(), "{json}");
}
