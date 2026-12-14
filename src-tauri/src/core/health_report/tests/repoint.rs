//! Pointing a skill at another source from the Health panel: a watched
//! upstream is chosen by its id, so its address never has to be shown, and
//! what the action answers names no secret.

use super::secrets::{assert_no_marker, gone_with_a_marked_watch, HTTPS_MARKED, SCP_MARKED};
use super::*;
use crate::commands::health::{repoint, repoint_address, RepointResult};
use crate::commands::skills::SetSourceResult;
use crate::core::watched_upstreams;

#[test]
fn a_suggestion_chosen_by_its_watch_is_pointed_at_the_watched_address() {
    let lib = library();
    gone_with_a_marked_watch(&lib.store, "gone");
    let watch = watched_upstreams::list("gone").unwrap().remove(0);

    assert_eq!(
        repoint_address("gone", "https://host.test/org/repo.git", Some(&watch.id)).unwrap(),
        HTTPS_MARKED
    );
    // An address typed instead is the one used.
    assert_eq!(
        repoint_address("gone", "https://typed.test/org/repo.git", None).unwrap(),
        "https://typed.test/org/repo.git"
    );
    let err = repoint_address("gone", "https://host.test/org/repo.git", Some("nope"))
        .expect_err("no such watch");
    assert_no_marker(&err.message);
}

#[test]
fn what_a_repoint_answers_names_no_secret() {
    let repointed = RepointResult::from(SetSourceResult {
        skill_id: "a".to_string(),
        name: "a".to_string(),
        previous_source_type: "git".to_string(),
        previous_source_ref: Some(SCP_MARKED.to_string()),
        clone_url: HTTPS_MARKED.to_string(),
        subpath: Some("skills/a".to_string()),
        branch: None,
        revision: REVISION.to_string(),
        content_changed: false,
        dry_run: false,
    });
    assert_eq!(repointed.clone_url, "https://host.test/org/repo.git");
    assert_no_marker(&serde_json::to_string(&repointed).unwrap());

    let lib = library();
    add(&lib.store, git_skill("a", TEAM_URL));
    let refused = "https://user:sec_marker@127.0.0.1:1/org/repo.git?tok=q_marker";
    let err = repoint(
        &lib.store,
        "a",
        refused,
        None,
        Some("skills/a"),
        None,
        false,
    )
    .expect_err("nothing listens there");
    assert_no_marker(&err.message);
}
