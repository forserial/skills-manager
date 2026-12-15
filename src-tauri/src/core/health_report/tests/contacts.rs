//! The last successful contact with each remote, as the report joins it.

use super::*;

/// However many other repositories were read since, an installed skill's
/// repository keeps its last successful contact; one no skill comes from
/// any more makes way.
#[test]
fn an_installed_skills_repository_keeps_its_last_contact_past_the_cap() {
    let lib = library();
    let store = &lib.store;
    add(store, git_skill("a", TEAM_URL));
    remote_contacts::note_source_success(TEAM_URL, None);
    for n in 0..300 {
        remote_contacts::note_source_success(&format!("https://git.test/other/{n}.git"), None);
    }

    let base = central_repo::base_dir();
    assert!(remote_contacts::last_success(&base, ContactScope::Source, TEAM_URL).is_some());
    assert!(remote_contacts::successful_contacts(&base).len() <= 256);
    let (report, _, _) = health(store, false);
    assert!(report.remotes[0].last_successful_contact.is_some());
}

/// A contact libgit2 recorded before successful contacts were kept apart
/// still counts, for the endpoint it was made with.
#[test]
fn a_contact_kept_with_the_credential_records_counts_for_its_endpoint() {
    let lib = library();
    let store = &lib.store;
    add(store, git_skill("a", TEAM_URL));
    add(store, git_skill("b", "https://git.test/team/other.git"));
    let kept = json!([
        {
            "remote": "https://git.test/team/skills.git",
            "credential_source": "stored_token",
            "at": "2026-01-02T03:04:05+00:00",
            "succeeded": true,
            "endpoint": backup_health::endpoint_key(TEAM_URL),
            "scope": "source"
        },
        {
            "remote": "https://git.test/team/other.git",
            "credential_source": "none",
            "at": "2026-01-02T03:04:05+00:00",
            "succeeded": false,
            "endpoint": backup_health::endpoint_key("https://git.test/team/other.git"),
            "scope": "source"
        }
    ]);
    store
        .set_setting("backup_remote_contacts", &kept.to_string())
        .unwrap();

    let (_, json, _) = health(store, false);
    let contact_of = |url: &str| {
        json["remotes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|remote| remote["url"] == url)
            .map(|remote| {
                (
                    remote["last_successful_contact"].clone(),
                    remote["credential_source"].clone(),
                )
            })
            .unwrap()
    };
    assert_eq!(
        contact_of("https://git.test/team/skills"),
        (json!("2026-01-02T03:04:05+00:00"), json!("stored_token"))
    );
    assert_eq!(
        contact_of("https://git.test/team/other"),
        (Value::Null, Value::Null),
        "a failed contact is no success"
    );
}

/// Past the cap, a contact goes only when the library says no skill comes
/// from its repository: while that cannot be read, none goes.
#[test]
fn an_installed_skills_repository_keeps_its_last_contact_while_the_skills_cannot_be_read() {
    let lib = library();
    let store = &lib.store;
    add(store, git_skill("a", TEAM_URL));
    remote_contacts::note_source_success(TEAM_URL, None);
    for n in 0..255 {
        remote_contacts::note_source_success(&format!("https://git.test/other/{n}.git"), None);
    }
    let base = central_repo::base_dir();
    assert_eq!(remote_contacts::successful_contacts(&base).len(), 256);

    let skills_table = |sql: &str| store.conn.lock().unwrap().execute_batch(sql).unwrap();
    skills_table("ALTER TABLE skills RENAME TO skills_away;");
    remote_contacts::note_source_success("https://git.test/other/last.git", None);
    skills_table("ALTER TABLE skills_away RENAME TO skills;");

    assert!(
        remote_contacts::last_success(&base, ContactScope::Source, TEAM_URL).is_some(),
        "an installed source's contact went while the skills could not be read"
    );
    assert!(remote_contacts::last_success(
        &base,
        ContactScope::Source,
        "https://git.test/other/last.git"
    )
    .is_some());
}

/// One libgit2 read is one contact: the round-state note that follows its
/// own note keeps the credential seen answering it, however late it comes.
/// A later read that saw none is a contact of its own.
#[test]
fn a_libgit2_read_keeps_the_credential_that_answered_it() {
    use crate::core::backup_identity::{self, CredentialObserver};

    let _lib = library();
    let base = central_repo::base_dir();
    let observer = CredentialObserver::default();
    observer.offered(CredentialSource::StoredToken);
    let credential_of = |url: &str| {
        remote_contacts::last_success(&base, ContactScope::Source, url)
            .expect("a contact")
            .credential_source
    };

    // A ref listing, then the reachability it shows.
    backup_identity::note_source_contact(TEAM_URL, &observer, true);
    auto_round_state::note_remote_reachable(TEAM_URL);
    assert_eq!(credential_of(TEAM_URL), Some(CredentialSource::StoredToken));

    // A clone, then the transfer it was.
    let cloned = "https://git.test/team/cloned.git";
    backup_identity::note_source_contact(cloned, &observer, true);
    auto_round_state::note_transfer_succeeded(cloned);
    assert_eq!(credential_of(cloned), Some(CredentialSource::StoredToken));

    std::thread::sleep(std::time::Duration::from_millis(5));
    auto_round_state::note_remote_reachable(TEAM_URL);
    assert_eq!(credential_of(TEAM_URL), Some(CredentialSource::StoredToken));
    remote_contacts::note_source_success(TEAM_URL, None);
    assert_eq!(credential_of(TEAM_URL), None);
}

/// Every system git read is a contact of its own, however soon it follows
/// another: each one moves the remote's last successful contact on.
#[test]
fn each_system_git_read_moves_the_last_contact_on() {
    let lib = library();
    let upstream = lib.tmp.path().join("upstream");
    fs::create_dir_all(&upstream).unwrap();
    git(&upstream, &["init", "-q"]);
    commit(&upstream, "README.md", "readme\n");
    let url = file_url(&upstream);
    let base = central_repo::base_dir();
    let last_contact = || {
        let contact = remote_contacts::last_success(&base, ContactScope::Source, &url);
        DateTime::parse_from_rfc3339(&contact.expect("a contact").at).unwrap()
    };

    git_fetcher::resolve_remote_revision(&url, None, None).unwrap();
    let first = last_contact();
    std::thread::sleep(std::time::Duration::from_millis(20));
    git_fetcher::resolve_remote_revision(&url, None, None).unwrap();

    assert!(
        last_contact() > first,
        "the second read left {first} on record"
    );
}

/// A repository the rounds were waiting on, reached again by a libgit2 read,
/// shows the credential that answered that read: the rounds' own note of the
/// same read, made after it, is no contact of a later time.
#[test]
fn a_source_reached_again_through_libgit2_shows_the_credential_that_answered() {
    use crate::core::backup_identity::{self, CredentialObserver};

    let lib = library();
    let store = &lib.store;
    add(store, git_skill("a", TEAM_URL));
    auto_round_state::note_remote_failure(TEAM_URL, "Could not resolve host: git.test");
    let team_remote = |json: &Value| {
        json["remotes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|remote| remote["url"] == "https://git.test/team/skills")
            .cloned()
            .unwrap()
    };
    let (_, waiting, _) = health(store, false);
    assert_eq!(
        team_remote(&waiting)["consecutive_failures"],
        1,
        "{waiting}"
    );
    let observer = CredentialObserver::default();
    observer.offered(CredentialSource::StoredToken);

    backup_identity::note_source_contact(TEAM_URL, &observer, true);
    std::thread::sleep(std::time::Duration::from_millis(20));
    auto_round_state::note_remote_reachable(TEAM_URL);

    let (_, json, _) = health(store, false);
    let remote = team_remote(&json);
    assert_eq!(remote["credential_source"], "stored_token", "{remote}");
    assert_eq!(remote["consecutive_failures"], 0, "{remote}");
}

/// A skill installed while a writer at the cap waits for the record keeps
/// its source's last contact: which sources are installed is read once the
/// writer holds the record, not before.
#[test]
fn a_source_installed_while_a_writer_waits_keeps_its_last_contact() {
    use fs2::FileExt;

    let lib = library();
    let store = &lib.store;
    let base = central_repo::base_dir();
    let oldest = "https://git.test/oldest/skills.git";
    remote_contacts::note_source_success(oldest, None);
    for n in 0..255 {
        remote_contacts::note_source_success(&format!("https://git.test/other/{n}.git"), None);
    }
    assert_eq!(remote_contacts::successful_contacts(&base).len(), 256);
    let held = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(base.join("fork-remote-contacts.lock"))
        .unwrap();
    held.lock_exclusive().unwrap();

    let writer = std::thread::spawn(|| {
        remote_contacts::note_source_success("https://git.test/other/last.git", None);
    });
    std::thread::sleep(std::time::Duration::from_millis(300));
    add(store, git_skill("oldest", oldest));
    FileExt::unlock(&held).unwrap();
    writer.join().unwrap();

    assert!(
        remote_contacts::last_success(&base, ContactScope::Source, oldest).is_some(),
        "the installed source's contact made way"
    );
    assert_eq!(remote_contacts::successful_contacts(&base).len(), 256);
}

/// The report's row for the source at `url`.
fn source_row(json: &Value, url: &str) -> Value {
    json["remotes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|remote| remote["scope"] == "source" && remote["url"] == url)
        .cloned()
        .unwrap_or_else(|| panic!("no row for {url} in {json}"))
}

/// A libgit2 read whose note waits for the contact record keeps the time it
/// ended in both its records: a system git read that ended after it, while
/// it waited, is the source's last contact, with no credential seen.
#[test]
fn a_libgit2_read_that_waits_to_be_noted_never_overtakes_a_later_read() {
    use crate::core::backup_identity::{self, CredentialObserver};
    use fs2::FileExt;

    let lib = library();
    let store = &lib.store;
    let upstream = lib.tmp.path().join("upstream");
    fs::create_dir_all(&upstream).unwrap();
    git(&upstream, &["init", "-q"]);
    commit(&upstream, "SKILL.md", "---\nname: a\n---\nv1\n");
    let url = file_url(&upstream);
    add(store, git_skill("a", &url));
    let base = central_repo::base_dir();
    let held = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(base.join("fork-remote-contacts.lock"))
        .unwrap();
    held.lock_exclusive().unwrap();

    let libgit2_url = url.clone();
    let libgit2_read = std::thread::spawn(move || {
        let observer = CredentialObserver::default();
        observer.offered(CredentialSource::StoredToken);
        backup_identity::note_source_contact(&libgit2_url, &observer, true);
    });
    std::thread::sleep(std::time::Duration::from_millis(100));
    let system_url = url.clone();
    let system_read = std::thread::spawn(move || {
        git_fetcher::resolve_remote_revision(&system_url, None, None).unwrap();
    });
    std::thread::sleep(std::time::Duration::from_millis(300));
    FileExt::unlock(&held).unwrap();
    libgit2_read.join().unwrap();
    system_read.join().unwrap();

    let last = remote_contacts::last_success(&base, ContactScope::Source, &url).unwrap();
    assert_eq!(last.credential_source, None);
    let (_, json, _) = health(store, false);
    let row = source_row(&json, &url.trim_end_matches(".git").to_string());
    assert_eq!(row["last_successful_contact"], last.at, "{row}");
    assert_eq!(row["credential_source"], Value::Null, "{row}");
}

/// A ref listing system git made is a contact even when the branch asked
/// for is not among the refs: the skill fails over the branch, and the
/// remote's last contact moves on.
#[test]
fn a_ref_listing_without_the_branch_asked_for_is_still_a_contact() {
    run_probe("contacts::ref_listing_without_the_branch_probe");
}

#[test]
#[ignore = "run by a_ref_listing_without_the_branch_asked_for_is_still_a_contact in a child process"]
fn ref_listing_without_the_branch_probe() {
    let Some(root) = std::env::var_os(PROBE_ENV).map(PathBuf::from) else {
        return;
    };
    let _lib = library();
    let up = root.join("up");
    fs::create_dir_all(&up).unwrap();
    git(&up, &["init", "-q", "-b", "main"]);
    commit(&up, "SKILL.md", "---\nname: a\n---\nv1\n");
    let url = format!("{FAKE_HOST}up");

    let read = git_fetcher::resolve_remote_revision(&url, Some("no-such-branch"), None);

    assert!(read.is_err(), "{read:?}");
    let base = central_repo::base_dir();
    assert!(
        remote_contacts::last_success(&base, ContactScope::Source, &url).is_some(),
        "the listing that answered left no contact"
    );
}

/// A library from before contacts were kept weighs the rounds' later
/// recovery against an older contact the credential records kept, and shows
/// the later one, with no credential seen.
#[test]
fn a_later_recovery_the_rounds_kept_outweighs_an_older_credential_record() {
    let lib = library();
    let store = &lib.store;
    add(store, git_skill("a", TEAM_URL));
    let kept = json!([{
        "remote": "https://git.test/team/skills.git",
        "credential_source": "stored_token",
        "at": "2025-01-01T00:00:00+00:00",
        "succeeded": true,
        "endpoint": backup_health::endpoint_key(TEAM_URL),
        "scope": "source"
    }]);
    store
        .set_setting("backup_remote_contacts", &kept.to_string())
        .unwrap();
    auto_round_state::note_remote_failure(TEAM_URL, "Could not resolve host: git.test");
    auto_round_state::note_remote_reachable(TEAM_URL);

    let (_, json, _) = health(store, false);

    let row = source_row(&json, "https://git.test/team/skills");
    let shown = row["last_successful_contact"].as_str().unwrap();
    let kept_at = DateTime::parse_from_rfc3339("2025-01-01T00:00:00+00:00").unwrap();
    assert!(
        DateTime::parse_from_rfc3339(shown).unwrap() > kept_at,
        "{row}"
    );
    assert_eq!(row["credential_source"], Value::Null, "{row}");
}
