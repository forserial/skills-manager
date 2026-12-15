//! Pointing a skill at another source from the Health panel: a watched
//! upstream is chosen by its id, so its address never has to be shown, and
//! what the action answers names no secret.

use super::secrets::{assert_no_marker, gone_with_a_marked_watch, HTTPS_MARKED, SCP_MARKED};
use super::*;
use crate::commands::health::{repoint, repoint_target, RepointResult, RepointTarget};
use crate::commands::skills::SetSourceResult;
use crate::core::watched_upstreams::{self, NewWatch};

#[test]
fn a_suggestion_chosen_by_its_watch_is_pointed_at_the_watched_address() {
    let lib = library();
    gone_with_a_marked_watch(&lib.store, "gone");
    let watch = watched_upstreams::list("gone").unwrap().remove(0);

    let shown = "https://host.test/org/repo.git";
    let target = |watch_id| repoint_target("gone", shown, watch_id, None, None);
    assert_eq!(target(Some(&watch.id)).unwrap().git_url, HTTPS_MARKED);
    // An address typed instead is the one used.
    assert_eq!(
        repoint_target("gone", "https://typed.test/org/repo.git", None, None, None)
            .unwrap()
            .git_url,
        "https://typed.test/org/repo.git"
    );
    let err = target(Some("nope")).expect_err("no such watch");
    assert_no_marker(&err.message);
}

/// `gone` in the library, watching `skills/theme#2` on branch `release#2`
/// of a plain address: `#` may be part of a branch or a folder name.
fn gone_with_a_hash_in_its_watch(store: &SkillStore) -> watched_upstreams::WatchedUpstream {
    add(
        store,
        SkillRecord {
            update_status: "source_gone".to_string(),
            ..git_skill("gone", TEAM_URL)
        },
    );
    watched_upstreams::add(
        store,
        "gone",
        NewWatch {
            git_url: "https://github.com/fork/skills.git".to_string(),
            branch: Some("release#2".to_string()),
            subpath: Some("skills/theme#2".to_string()),
            revision: Some(REVISION.to_string()),
            ..NewWatch::default()
        },
        None,
    )
    .unwrap()
}

#[test]
fn a_watched_branch_and_folder_keep_a_hash_in_their_names() {
    let lib = library();
    let watch = gone_with_a_hash_in_its_watch(&lib.store);

    let (report, _, _) = health(&lib.store, false);
    let gone = &report.updates.groups[0].skills[0];
    let suggestion = &gone.suggested_sources[0];
    assert_eq!(
        (suggestion.branch.as_deref(), suggestion.subpath.as_deref()),
        (Some("release#2"), Some("skills/theme#2"))
    );
    assert_eq!(suggestion.watch_id, watch.id);
}

#[test]
fn a_suggestion_chosen_by_its_watch_is_pointed_at_the_watch_as_a_whole() {
    let lib = library();
    let watch = gone_with_a_hash_in_its_watch(&lib.store);

    // Whatever folder and branch came with it, the watch's own are used.
    let target = repoint_target(
        "gone",
        "https://github.com/fork/skills.git",
        Some(&watch.id),
        Some("skills/theme"),
        Some("release"),
    );
    assert_eq!(
        target.unwrap(),
        RepointTarget {
            git_url: "https://github.com/fork/skills.git".to_string(),
            subpath: Some("skills/theme#2".to_string()),
            branch: Some("release#2".to_string()),
        }
    );
    // Typed in, they are taken as given.
    let typed = repoint_target("gone", "https://x.test/y.git", None, Some("a#1"), Some("b"));
    assert_eq!(typed.unwrap().subpath.as_deref(), Some("a#1"));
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
