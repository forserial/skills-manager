//! Addresses a secret can hide in never reach the report: saved watches,
//! errors kept from before, the backup remote and its errors, in both the
//! URL form and git's scp-like form, with a query.

use super::*;
use crate::core::fork_files::{self, ForkConcern};
use crate::core::watched_upstreams::{self, NewWatch};

/// An https address with a credential and a token in its query.
pub(super) const HTTPS_MARKED: &str = "https://user:sec_marker@host.test/org/repo.git?tok=q_marker";
/// An scp-like address at a bracketed IPv6 host, with a token in its query.
pub(super) const SCP_MARKED: &str = "sec_user@[fe80::1]:org/repo.git?tok=scp_marker";

/// Fails when `shown` contains any part of [`HTTPS_MARKED`] or [`SCP_MARKED`]
/// that may not be shown.
pub(super) fn assert_no_marker(shown: &str) {
    for marker in ["sec_marker", "q_marker", "scp_marker", "sec_user"] {
        assert!(!shown.contains(marker), "{marker} in {shown}");
    }
}

/// Keeps `skill_id`'s watch `watch_id` as a version before sm-2eo.7 R4 did:
/// without saying that its branch and folder are exactly as given.
pub(super) fn saved_by_an_older_version(skill_id: &str, watch_id: &str) {
    let path = fork_files::path_for(ForkConcern::Watch, skill_id).unwrap();
    let mut file: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    for watch in file["upstreams"].as_array_mut().unwrap() {
        if watch["id"] == watch_id {
            watch.as_object_mut().unwrap().remove("components_trusted");
        }
    }
    fs::write(&path, serde_json::to_string(&file).unwrap()).unwrap();
}

/// `id`, whose source is gone, with a watched upstream at [`HTTPS_MARKED`]
/// and an error kept from before that names both marked addresses.
pub(super) fn gone_with_a_marked_watch(store: &SkillStore, id: &str) {
    add(
        store,
        SkillRecord {
            update_status: "source_gone".to_string(),
            last_check_error: Some(format!(
                "fatal: unable to access '{HTTPS_MARKED}': not found; also tried {SCP_MARKED}"
            )),
            ..git_skill(id, TEAM_URL)
        },
    );
    watched_upstreams::add(
        store,
        id,
        NewWatch {
            git_url: HTTPS_MARKED.to_string(),
            subpath: Some(format!("skills/{id}")),
            revision: Some(REVISION.to_string()),
            ..NewWatch::default()
        },
        None,
    )
    .unwrap();
}

#[test]
fn marked_addresses_in_watches_errors_and_the_backup_never_reach_the_report() {
    git_credentials::use_mock_keyring();
    let lib = library();
    let store = &lib.store;
    gone_with_a_marked_watch(store, "gone");
    gone_with_a_marked_watch(store, "pinned");
    pinning::pin(store, "pinned", None).unwrap();
    add(
        store,
        SkillRecord {
            update_status: "error".to_string(),
            last_check_error: Some(format!("could not read {SCP_MARKED}")),
            ..git_skill("failed", TEAM_URL)
        },
    );

    let dir = central_repo::skills_dir();
    git_backup::init_repo_unlocked(&dir, "Test Device").unwrap();
    git(&dir, &["remote", "add", "origin", SCP_MARKED]);
    let _ = backup_health::record_push(
        &dir,
        Err(anyhow::anyhow!(
            "push to {HTTPS_MARKED} failed; {SCP_MARKED} refused"
        )),
    );

    let (report, json, exit_code) = health(store, false);
    assert_eq!(exit_code, 3);
    let gone = json["updates"]["groups"]
        .as_array()
        .unwrap()
        .iter()
        .find(|group| group["cause"] == "source_gone")
        .unwrap();
    let suggestion = &gone["skills"][0]["suggested_sources"][0];
    assert_eq!(suggestion["git_url"], "https://host.test/org/repo.git");
    assert!(suggestion["watch_id"]
        .as_str()
        .is_some_and(|id| !id.is_empty()));
    let pinned = &json["updates"]["pinned_in_source_state"][0];
    assert_eq!(
        pinned["suggested_sources"][0]["git_url"],
        "https://host.test/org/repo.git"
    );
    assert!(report.backup.last_error.is_some() && report.backup.remote_url.is_some());

    assert_no_marker(&json.to_string());
    assert_no_marker(&plain(store));
}

/// A GitHub tree link with a token in its query and fragment.
const TREE_MARKED: &str =
    "https://github.com/org/repo/tree/main/skills/foo?tok=tree_marker#frag_marker";

fn assert_no_tree_marker(shown: &str) {
    for marker in ["tree_marker", "frag_marker", "branch_marker", "sub_marker"] {
        assert!(!shown.contains(marker), "{marker} in {shown}");
    }
}

/// A watch saved from a tree link keeps no part of its query or fragment in
/// its branch or subpath, and one an older version saved with them shows
/// neither.
#[test]
fn a_tree_link_query_reaches_no_suggestion_field() {
    git_credentials::use_mock_keyring();
    let lib = library();
    let store = &lib.store;
    gone_with_a_marked_watch(store, "gone");
    watched_upstreams::add(
        store,
        "gone",
        NewWatch {
            git_url: TREE_MARKED.to_string(),
            revision: Some(REVISION.to_string()),
            ..NewWatch::default()
        },
        None,
    )
    .unwrap();
    let saved = watched_upstreams::list("gone").unwrap();
    let from_the_link = saved
        .iter()
        .find(|watch| watch.git_url.contains("github.com"))
        .unwrap();
    assert_eq!(from_the_link.git_url, "https://github.com/org/repo.git");
    assert_eq!(from_the_link.branch.as_deref(), Some("main"));
    assert_eq!(from_the_link.subpath.as_deref(), Some("skills/foo"));

    // What an older version saved from such a link.
    let older = watched_upstreams::add(
        store,
        "gone",
        NewWatch {
            git_url: "https://host.test/org/older.git".to_string(),
            branch: Some("main?tok=branch_marker".to_string()),
            subpath: Some("skills/foo?tok=sub_marker#frag_marker".to_string()),
            revision: Some(REVISION.to_string()),
            ..NewWatch::default()
        },
        None,
    )
    .unwrap();
    saved_by_an_older_version("gone", &older.id);

    let (report, json, _) = health(store, false);
    let suggestions: Vec<&SuggestedSource> = report
        .updates
        .groups
        .iter()
        .flat_map(|group| &group.skills)
        .flat_map(|skill| &skill.suggested_sources)
        .collect();
    assert_eq!(suggestions.len(), 3);
    let older = suggestions
        .iter()
        .find(|suggestion| suggestion.git_url.contains("older"))
        .unwrap();
    assert_eq!(older.branch.as_deref(), Some("main"));
    assert_eq!(older.subpath.as_deref(), Some("skills/foo"));
    for suggestion in suggestions {
        assert_no_tree_marker(&format!("{suggestion:?}"));
    }
    assert_no_tree_marker(&json.to_string());
    assert_no_tree_marker(&plain(store));
}

/// The backup's push history and the remote contacts keep addresses only as
/// they may be shown, scp-like ones at an IPv6 host with a query included.
#[test]
fn marked_addresses_are_never_kept_in_the_settings() {
    git_credentials::use_mock_keyring();
    let lib = library();
    let store = &lib.store;
    let dir = central_repo::skills_dir();
    git_backup::init_repo_unlocked(&dir, "Test Device").unwrap();
    git(&dir, &["remote", "add", "origin", SCP_MARKED]);
    let _ = backup_health::record_push(
        &dir,
        Err(anyhow::anyhow!(
            "push to {HTTPS_MARKED} failed; {SCP_MARKED} refused"
        )),
    );
    let observer = crate::core::backup_identity::CredentialObserver::default();
    crate::core::backup_identity::note_source_contact(SCP_MARKED, &observer, true);
    crate::core::backup_identity::note_source_contact(HTTPS_MARKED, &observer, false);

    for key in ["backup_push_health", "backup_remote_contacts"] {
        let kept = store.get_setting(key).unwrap().expect(key);
        assert!(kept.contains("fe80::1"), "{key} keeps no address: {kept}");
        assert_no_marker(&kept);
    }
}

/// `kept`, a settings record or list of them, with each `remote` shown as one
/// of the marked addresses put back as an older version kept it, and each
/// `last_push_error` put back as `error`.
fn as_kept_before(kept: &str, error: &str) -> String {
    let mut value: Value = serde_json::from_str(kept).unwrap();
    let records = match &mut value {
        Value::Array(records) => records.iter_mut().collect::<Vec<_>>(),
        record => vec![record],
    };
    for record in records {
        let shown = record["remote"].as_str().unwrap().to_string();
        let raw = [SCP_MARKED, HTTPS_MARKED]
            .into_iter()
            .find(|raw| backup_health::sanitize(raw) == shown)
            .expect("a marked address");
        record["remote"] = Value::from(raw);
        if record.get("last_push_error").is_some() {
            record["last_push_error"] = Value::from(error);
        }
    }
    value.to_string()
}

/// Settings an older version wrote with the addresses whole are cut down
/// when the library opens, keeping everything else in them as it was.
#[test]
fn marked_addresses_kept_by_an_older_version_are_cut_down_when_the_library_opens() {
    git_credentials::use_mock_keyring();
    let lib = library();
    let dir = central_repo::skills_dir();
    git_backup::init_repo_unlocked(&dir, "Test Device").unwrap();
    git(&dir, &["remote", "add", "origin", SCP_MARKED]);
    let error = format!("push to {HTTPS_MARKED} failed; {SCP_MARKED} refused");
    let _ = backup_health::record_push(&dir, Err(anyhow::anyhow!("{error}")));
    let observer = crate::core::backup_identity::CredentialObserver::default();
    crate::core::backup_identity::note_source_contact(SCP_MARKED, &observer, true);
    crate::core::backup_identity::note_source_contact(HTTPS_MARKED, &observer, false);
    let keys = ["backup_push_health", "backup_remote_contacts"];
    let written: Vec<String> = keys
        .iter()
        .map(|key| lib.store.get_setting(key).unwrap().expect(key))
        .collect();
    for (key, kept) in keys.iter().zip(&written) {
        lib.store
            .set_setting(key, &as_kept_before(kept, &error))
            .unwrap();
    }

    let reopened = SkillStore::new(&central_repo::db_path()).unwrap();

    for (key, written) in keys.iter().zip(&written) {
        let kept = reopened.get_setting(key).unwrap().expect(key);
        assert_no_marker(&kept);
        assert_eq!(
            serde_json::from_str::<Value>(&kept).unwrap(),
            serde_json::from_str::<Value>(written).unwrap(),
            "{key} lost more than the marked parts"
        );
    }
}
