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
