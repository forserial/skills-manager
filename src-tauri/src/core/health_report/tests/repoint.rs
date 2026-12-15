//! Pointing a skill at another source from the Health panel: a watched
//! upstream is chosen by its id, so its address never has to be shown, and
//! what the action answers names no secret.

use super::secrets::{
    assert_no_marker, gone_with_a_marked_watch, saved_by_an_older_version, HTTPS_MARKED, SCP_MARKED,
};
use super::*;
use crate::commands::health::{
    repoint, repoint_target, RepointRequest, RepointResult, RepointTarget,
};
use crate::commands::skills::SetSourceResult;
use crate::core::fork_files::{self, ForkConcern};
use crate::core::watched_upstreams::{self, NewWatch};

#[test]
fn a_suggestion_chosen_by_its_watch_is_pointed_at_the_watched_address() {
    let lib = library();
    gone_with_a_marked_watch(&lib.store, "gone");
    let watch = watched_upstreams::list("gone").unwrap().remove(0);

    let shown = "https://host.test/org/repo.git";
    let target = |watch_id| {
        let request = RepointRequest {
            git_url: shown,
            watch_id,
            ..RepointRequest::default()
        };
        repoint_target("gone", request)
    };
    assert_eq!(target(Some(&watch.id)).unwrap().git_url, HTTPS_MARKED);
    // An address typed instead is the one used.
    let typed = RepointRequest {
        git_url: "https://typed.test/org/repo.git",
        ..RepointRequest::default()
    };
    assert_eq!(
        repoint_target("gone", typed).unwrap().git_url,
        "https://typed.test/org/repo.git"
    );
    let err = target(Some("nope")).expect_err("no such watch");
    assert_no_marker(&err.message);
}

/// `gone` in the library, watching `skills/theme#2` on branch `release#2`
/// of a plain address: `#` may be part of a branch or a folder name.
fn gone_with_a_hash_in_its_watch(store: &SkillStore) -> watched_upstreams::WatchedUpstream {
    gone_watching(store, "release#2", "skills/theme#2")
}

/// `gone` in the library, watching `subpath` on `branch` of a plain address.
fn gone_watching(
    store: &SkillStore,
    branch: &str,
    subpath: &str,
) -> watched_upstreams::WatchedUpstream {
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
            branch: Some(branch.to_string()),
            subpath: Some(subpath.to_string()),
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
        RepointRequest {
            git_url: "https://github.com/fork/skills.git",
            watch_id: Some(&watch.id),
            subpath: Some("skills/theme"),
            branch: Some("release"),
            ..RepointRequest::default()
        },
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
    let typed = RepointRequest {
        git_url: "https://x.test/y.git",
        subpath: Some("a#1"),
        branch: Some("b"),
        ..RepointRequest::default()
    };
    assert_eq!(
        repoint_target("gone", typed).unwrap().subpath.as_deref(),
        Some("a#1")
    );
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
    let request = RepointRequest {
        git_url: refused,
        subpath: Some("skills/a"),
        ..RepointRequest::default()
    };
    let err = repoint(&lib.store, "a", request, false).expect_err("nothing listens there");
    assert_no_marker(&err.message);
}

/// The suggestion the report makes for `gone`, its JSON and its plain text.
fn suggestion_for_gone(store: &SkillStore) -> (SuggestedSource, String) {
    let (report, json, _) = health(store, false);
    let suggestion = report.updates.groups[0].skills[0].suggested_sources[0].clone();
    (suggestion, format!("{json}\n{}", plain(store)))
}

#[test]
fn a_watch_saved_now_keeps_its_branch_and_folder_as_given() {
    let lib = library();
    let watch = gone_watching(&lib.store, "release#v=2", "skills/theme#v=2");

    let (suggestion, _) = suggestion_for_gone(&lib.store);
    let given = (Some("release#v=2"), Some("skills/theme#v=2"));
    assert_eq!(
        (suggestion.branch.as_deref(), suggestion.subpath.as_deref()),
        given
    );
    assert!(!suggestion.location_unverified);
    let request = RepointRequest {
        git_url: &suggestion.git_url,
        watch_id: Some(&watch.id),
        subpath: suggestion.subpath.as_deref(),
        branch: suggestion.branch.as_deref(),
        ..RepointRequest::default()
    };
    let target = repoint_target("gone", request).unwrap();
    assert_eq!((target.branch.as_deref(), target.subpath.as_deref()), given);
}

#[test]
fn an_older_watch_shows_nothing_after_a_hash_and_is_used_only_once_its_location_is_confirmed() {
    let lib = library();
    let watch = gone_watching(&lib.store, "main#opaque_marker", "skills/foo#opaque_marker");
    saved_by_an_older_version("gone", &watch.id);

    let (suggestion, shown) = suggestion_for_gone(&lib.store);
    assert_eq!(
        (suggestion.branch.as_deref(), suggestion.subpath.as_deref()),
        (Some("main"), Some("skills/foo"))
    );
    assert!(!shown.contains("opaque_marker"), "{shown}");
    assert!(suggestion.location_unverified);
    assert!(shown.contains("(confirm its folder and branch)"), "{shown}");

    let shown_location = |location_confirmed| RepointRequest {
        git_url: &suggestion.git_url,
        watch_id: Some(&watch.id),
        subpath: suggestion.subpath.as_deref(),
        branch: suggestion.branch.as_deref(),
        location_confirmed,
        ..RepointRequest::default()
    };
    let unconfirmed = repoint_target("gone", shown_location(false)).expect_err("unconfirmed");
    assert!(!unconfirmed.message.contains("opaque_marker"));
    assert_eq!(
        repoint_target("gone", shown_location(true)).unwrap(),
        RepointTarget {
            git_url: watch.git_url.clone(),
            subpath: Some("skills/foo".to_string()),
            branch: Some("main".to_string()),
        }
    );
}

#[test]
fn a_folder_or_branch_edited_keeps_the_watched_address() {
    let lib = library();
    gone_with_a_marked_watch(&lib.store, "gone");
    let watch = watched_upstreams::list("gone").unwrap().remove(0);

    let target = repoint_target(
        "gone",
        RepointRequest {
            git_url: "https://host.test/org/repo.git",
            watch_id: Some(&watch.id),
            subpath: Some("skills/other"),
            branch: Some("main"),
            subpath_given: true,
            branch_given: true,
            ..RepointRequest::default()
        },
    );
    assert_eq!(
        target.unwrap(),
        RepointTarget {
            git_url: HTTPS_MARKED.to_string(),
            subpath: Some("skills/other".to_string()),
            branch: Some("main".to_string()),
        }
    );
}

/// An installation recorded by an older version may keep a tree link's
/// fragment with its folder: a fork's watch of it is no more certain of its
/// folder than an older watch is.
#[test]
fn a_fork_of_an_older_install_keeps_its_folder_unverified() {
    let lib = library();
    add(
        &lib.store,
        SkillRecord {
            source_subpath: Some("skills/original#readme".to_string()),
            ..git_skill("orig", TEAM_URL)
        },
    );

    let forked = watched_upstreams::fork_skill(&lib.store, "orig", "my-version").unwrap();

    let watch = forked.watched.expect("the fork watches where it came from");
    let location = health_report::watch_location(&watch);
    assert_eq!(location.subpath.as_deref(), Some("skills/original"));
    assert!(location.subpath_unverified && !location.branch_unverified);
}

/// The plain text names the branch it asks the owner to confirm: two
/// watches that differ only by branch read differently.
#[test]
fn the_plain_hint_shows_the_branch_it_asks_to_confirm() {
    let lib = library();
    let watch = gone_watching(&lib.store, "project-release#readme", "skills/foo");
    saved_by_an_older_version("gone", &watch.id);

    let shown = plain(&lib.store);

    assert!(shown.contains("project-release"), "{shown}");
    assert!(!shown.contains("#readme"), "{shown}");
    assert!(shown.contains("(confirm its folder and branch)"), "{shown}");
}

/// An older watch whose folder may have lost part of its name, and whose
/// branch did not: the owner editing only the branch has confirmed nothing
/// about the folder.
#[test]
fn an_older_watch_with_only_its_branch_edited_still_needs_its_folder_confirmed() {
    let lib = library();
    let watch = gone_watching(&lib.store, "main", "skills/foo#readme");
    saved_by_an_older_version("gone", &watch.id);
    let (suggestion, _) = suggestion_for_gone(&lib.store);
    assert!(suggestion.subpath_unverified && !suggestion.branch_unverified);

    let branch_edited = |location_confirmed| RepointRequest {
        git_url: &suggestion.git_url,
        watch_id: Some(&watch.id),
        subpath: Some("skills/foo"),
        branch: Some("newbranch"),
        branch_given: true,
        location_confirmed,
        ..RepointRequest::default()
    };
    repoint_target("gone", branch_edited(false)).expect_err("the folder is unconfirmed");
    assert_eq!(
        repoint_target("gone", branch_edited(true)).unwrap(),
        RepointTarget {
            git_url: watch.git_url.clone(),
            subpath: Some("skills/foo".to_string()),
            branch: Some("newbranch".to_string()),
        }
    );
    let both_edited = RepointRequest {
        subpath: Some("skills/foo-2"),
        subpath_given: true,
        ..branch_edited(false)
    };
    assert_eq!(
        repoint_target("gone", both_edited)
            .unwrap()
            .subpath
            .as_deref(),
        Some("skills/foo-2")
    );
}

/// An address typed over a suggestion leaves its folder as unsure as it
/// was: kept as shown, it is confirmed or edited first. A folder or branch
/// shown whole needs nothing.
#[test]
fn a_new_address_keeps_an_older_watchs_folder_unconfirmed() {
    let lib = library();
    let watch = gone_watching(&lib.store, "release", "skills/theme#readme");
    saved_by_an_older_version("gone", &watch.id);
    let typed = RepointRequest {
        git_url: "https://github.com/other/skills.git",
        subpath: Some("skills/theme"),
        branch: Some("release"),
        ..RepointRequest::default()
    };

    repoint_target("gone", typed).expect_err("the folder is unconfirmed");
    let confirmed = RepointRequest {
        location_confirmed: true,
        ..typed
    };
    assert_eq!(
        repoint_target("gone", confirmed).unwrap(),
        RepointTarget {
            git_url: "https://github.com/other/skills.git".to_string(),
            subpath: Some("skills/theme".to_string()),
            branch: Some("release".to_string()),
        }
    );
    let edited = RepointRequest {
        subpath_given: true,
        ..typed
    };
    assert!(repoint_target("gone", edited).is_ok());
}

#[test]
fn a_new_address_takes_a_whole_folder_and_branch_as_shown() {
    let lib = library();
    gone_watching(&lib.store, "release", "skills/theme");
    let typed = RepointRequest {
        git_url: "https://github.com/other/skills.git",
        subpath: Some("skills/theme"),
        branch: Some("release"),
        ..RepointRequest::default()
    };

    assert_eq!(
        repoint_target("gone", typed).unwrap().subpath.as_deref(),
        Some("skills/theme")
    );
}

/// A watch chosen by its id is pointed at its own address: one sent with
/// it that is not that address, as shown, is refused rather than dropped.
#[test]
fn a_watch_chosen_with_another_address_is_refused() {
    let lib = library();
    let watch = gone_watching(&lib.store, "release", "skills/theme");
    let request = |git_url| RepointRequest {
        git_url,
        watch_id: Some(&watch.id),
        ..RepointRequest::default()
    };

    repoint_target("gone", request("https://github.com/other/skills.git"))
        .expect_err("another address");
    assert_eq!(
        repoint_target("gone", request(" https://github.com/fork/skills.git "))
            .unwrap()
            .git_url,
        "https://github.com/fork/skills.git"
    );
}

// ── consent is asked of the suggestion the fields came from (sm-2eo.7 R7) ──

/// `gone` in the library, watching `skills/foo` on `main` whole, and, at
/// another address, an older version's `skills/foo#readme`: shown as
/// `skills/foo` too, and unsure.
fn gone_with_a_whole_and_a_cut_watch(
    store: &SkillStore,
) -> (watched_upstreams::WatchedUpstream, watched_upstreams::WatchedUpstream) {
    let whole = gone_watching(store, "main", "skills/foo");
    let cut = watched_upstreams::add(
        store,
        "gone",
        NewWatch {
            git_url: "https://github.com/older/skills.git".to_string(),
            branch: Some("main".to_string()),
            subpath: Some("skills/foo#readme".to_string()),
            revision: Some(REVISION.to_string()),
            ..NewWatch::default()
        },
        None,
    )
    .unwrap();
    saved_by_an_older_version("gone", &cut.id);
    (whole, cut)
}

/// An address typed over a suggestion of `skills/foo` on `main`, from the
/// watch `origin_watch_id` when the form says.
fn typed_over<'a>(origin_watch_id: Option<&'a str>) -> RepointRequest<'a> {
    RepointRequest {
        git_url: "https://github.com/other/skills.git",
        origin_watch_id,
        subpath: Some("skills/foo"),
        branch: Some("main"),
        ..RepointRequest::default()
    }
}

#[test]
fn a_whole_suggestion_under_a_new_address_never_takes_another_watchs_doubt() {
    let lib = library();
    let (whole, _) = gone_with_a_whole_and_a_cut_watch(&lib.store);

    for origin in [Some(whole.id.as_str()), None] {
        let target = repoint_target("gone", typed_over(origin))
            .unwrap_or_else(|err| panic!("from {origin:?}: {}", err.message));
        assert_eq!(target.subpath.as_deref(), Some("skills/foo"));
    }
}

#[test]
fn an_unsure_suggestion_chosen_under_a_new_address_is_confirmed_first() {
    let lib = library();
    let (_, cut) = gone_with_a_whole_and_a_cut_watch(&lib.store);
    let request = typed_over(Some(&cut.id));

    repoint_target("gone", request).expect_err("the folder is unconfirmed");
    let confirmed = RepointRequest {
        location_confirmed: true,
        ..request
    };
    assert!(repoint_target("gone", confirmed).is_ok());
    let edited = RepointRequest {
        subpath_given: true,
        ..request
    };
    assert!(repoint_target("gone", edited).is_ok());
}

/// An older version's watch of a folder whose whole name was cut, as one
/// taken from a link ending in `#readme`: shown as no folder, and unsure.
#[test]
fn a_folder_shown_as_none_under_a_new_address_is_confirmed_first() {
    let lib = library();
    let watch = gone_watching(&lib.store, "main", "skills/foo");
    let path = fork_files::path_for(ForkConcern::Watch, "gone").unwrap();
    let mut file: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    file["upstreams"][0]["subpath"] = json!("#readme");
    fs::write(&path, serde_json::to_string(&file).unwrap()).unwrap();
    saved_by_an_older_version("gone", &watch.id);
    let shown = health_report::watch_location(&watched_upstreams::list("gone").unwrap()[0]);
    assert_eq!((shown.subpath, shown.subpath_unverified), (None, true));

    for origin in [Some(watch.id.as_str()), None] {
        let request = RepointRequest {
            subpath: None,
            ..typed_over(origin)
        };
        repoint_target("gone", request).expect_err("the folder shown as none is unconfirmed");
        let confirmed = RepointRequest {
            location_confirmed: true,
            ..request
        };
        assert_eq!(repoint_target("gone", confirmed).unwrap().subpath, None);
    }
}

// ── a named suggestion is checked even when the location is confirmed (sm-2eo.7 R8) ──

#[test]
fn a_confirmed_location_never_waives_checking_the_suggestion_named() {
    let lib = library();
    gone_with_a_whole_and_a_cut_watch(&lib.store);
    let confirmed = RepointRequest {
        location_confirmed: true,
        ..typed_over(Some("no-such-watch"))
    };

    let err = repoint_target("gone", confirmed)
        .expect_err("a suggestion the skill does not watch was taken as named");
    assert_eq!(err.kind, crate::core::error::ErrorKind::InvalidInput, "{}", err.message);
}

// ── a named origin is checked whatever suggestion is chosen (sm-2eo.7 R9) ──

#[test]
fn a_chosen_suggestion_never_waives_checking_the_origin_named() {
    let lib = library();
    let (whole, _) = gone_with_a_whole_and_a_cut_watch(&lib.store);
    let request = RepointRequest {
        git_url: "",
        watch_id: Some(&whole.id),
        origin_watch_id: Some("no-such-watch"),
        location_confirmed: true,
        ..RepointRequest::default()
    };

    let err = repoint_target("gone", request).expect_err("accepted a stale explicit origin");
    assert_eq!(err.kind, crate::core::error::ErrorKind::InvalidInput, "{}", err.message);
}

// ── Round 10 reviewer assertion (sm-2eo.7 R10-15) ──

#[test]
fn review10_explicit_empty_origin_is_consistent_across_repoint_routes() {
    let lib = library();
    let (watch, _) = gone_with_a_whole_and_a_cut_watch(&lib.store);
    let request = RepointRequest {
        git_url: "", origin_watch_id: Some(""), location_confirmed: true,
        ..RepointRequest::default()
    };
    let typed = repoint_target("gone", request).unwrap_err();
    assert_eq!(typed.kind, crate::core::error::ErrorKind::InvalidInput);
    let chosen = RepointRequest { watch_id: Some(&watch.id), ..request };
    assert_eq!(repoint_target("gone", chosen).unwrap_err().kind, typed.kind);
}
