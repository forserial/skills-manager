//! Addresses a secret can hide in never reach the report: saved watches,
//! errors kept from before, the backup remote and its errors, in both the
//! URL form and git's scp-like form, with a query.

use super::*;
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
