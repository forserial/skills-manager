//! Which state each skill is in, and how the skills that need the owner are
//! grouped and dated.

use super::*;

fn failed(id: &str, error: &str, checked_at: i64) -> SkillRecord {
    SkillRecord {
        update_status: "error".to_string(),
        last_checked_at: Some(checked_at),
        last_check_error: Some(error.to_string()),
        ..git_skill(id, TEAM_URL)
    }
}

/// Group ids and the skills in each, in report order.
fn groups(json: &Value) -> Vec<(String, Vec<String>)> {
    json["updates"]["groups"]
        .as_array()
        .unwrap()
        .iter()
        .map(|group| {
            let skills = group["skills"]
                .as_array()
                .unwrap()
                .iter()
                .map(|skill| skill["id"].as_str().unwrap().to_string())
                .collect();
            (group["id"].as_str().unwrap().to_string(), skills)
        })
        .collect()
}

#[test]
fn skills_of_one_repository_are_grouped_by_the_error_they_share() {
    let lib = library();
    let store = &lib.store;
    add(
        store,
        failed("a", "fatal: couldn't find remote ref main", 1_000),
    );
    add(
        store,
        failed("b", "fatal: couldn't find remote ref main", 2_000),
    );
    add(store, failed("c", "error: RPC failed; HTTP 500", 3_000));

    let (_, json, exit_code) = health(store, false);
    assert_eq!(exit_code, 3);
    let groups = groups(&json);
    assert_eq!(groups.len(), 2, "{groups:?}");
    assert_ne!(groups[0].0, groups[1].0, "group ids are distinct");
    let mut members: Vec<Vec<String>> = groups.into_iter().map(|(_, skills)| skills).collect();
    members.sort();
    assert_eq!(members, [vec!["a", "b"], vec!["c"]]);
    for group in json["updates"]["groups"].as_array().unwrap() {
        assert!(group["error"].is_string());
        // The error is the group's; no skill repeats it.
        for skill in group["skills"].as_array().unwrap() {
            assert!(skill.get("error").is_none(), "{skill}");
        }
    }
}

/// A check finds a failure; when it began is not on record. A group says when
/// its skills were last checked, and only a hold says since when.
#[test]
fn a_failure_is_dated_by_its_last_check_and_a_hold_by_when_it_began() {
    let lib = library();
    let store = &lib.store;
    add(store, failed("a", "error: RPC failed; HTTP 500", 1_000));
    add(store, failed("b", "error: RPC failed; HTTP 500", 3_000));

    let (_, json, _) = health(store, false);
    let group = &json["updates"]["groups"][0];
    assert!(group["since"].is_null(), "{group}");
    assert_eq!(group["last_checked_at"], json!(rfc3339_from_millis(3_000)));
    let text = plain(store);
    assert!(text.contains(", last checked "), "{text}");
    assert!(!text.contains(", since "), "{text}");
}

#[test]
fn a_local_skill_whose_source_folder_is_missing_needs_the_owner() {
    let lib = library();
    let store = &lib.store;
    let local =
        |id: &str, source_ref: Option<String>, status: &str, error: Option<&str>| SkillRecord {
            source_type: "local".to_string(),
            source_ref,
            source_ref_resolved: None,
            source_subpath: None,
            source_revision: None,
            remote_revision: None,
            update_status: status.to_string(),
            last_check_error: error.map(str::to_string),
            ..git_skill(id, TEAM_URL)
        };
    let missing = lib.tmp.path().join("moved-away");
    add(
        store,
        local(
            "missing",
            Some(missing.display().to_string()),
            "source_missing",
            Some("Original source path no longer exists"),
        ),
    );
    // Kept as local: no source to read, nothing wrong.
    add(store, local("kept", None, "unknown", None));

    let (_, json, exit_code) = health(store, false);
    assert_eq!(exit_code, 3);
    assert_eq!(json["updates"]["counts"]["failed"], 1);
    assert_eq!(json["updates"]["counts"]["skipped"], 1);
    let group = &json["updates"]["groups"][0];
    assert_eq!(
        (&group["cause"], &group["id"].as_str().unwrap()[..12]),
        (&json!("failed"), "failed:local")
    );
    assert_eq!(group["error"], "Original source path no longer exists");
    assert_eq!(
        group["actions"],
        json!(["retry", "point_at_another_source"])
    );
}

#[test]
fn a_source_state_on_record_outranks_a_hold_from_before() {
    let lib = library();
    let store = &lib.store;
    for id in ["round", "hand"] {
        add(store, git_skill(id, TEAM_URL));
    }
    held_by_a_round(store, "round", REVISION);
    held_by_hand(store, "hand", &[]);
    store
        .update_skill_check_state("round", Some(REVISION), "source_gone", Some("not found"))
        .unwrap();
    store
        .update_skill_check_state(
            "hand",
            Some(REVISION),
            "source_unreachable",
            Some("Could not resolve host: git.test"),
        )
        .unwrap();

    let (report, _, _) = health(store, false);
    let causes: Vec<(SkillState, &str)> = report
        .updates
        .groups
        .iter()
        .map(|group| (group.cause, group.skills[0].id.as_str()))
        .collect();
    assert_eq!(
        causes,
        [
            (SkillState::SourceGone, "round"),
            (SkillState::SourceUnreachable, "hand")
        ]
    );
}

/// The hold a manual update left a skill in is named as that hold episode
/// decided it, whatever rows of earlier episodes or none are kept.
#[test]
fn a_manual_hold_is_named_by_its_own_episode() {
    let lib = library();
    let store = &lib.store;
    add(store, git_skill("a", TEAM_URL));
    add(store, git_skill("old", TEAM_URL));

    held_by_hand(store, "a", &["mine.md"]);
    audit_policy::end_active_hold(&store.conn.lock().unwrap(), "a").unwrap();
    held_by_hand(store, "a", &[]);
    // The newest row, the episode's own, is no longer kept: the row left is
    // an earlier episode's.
    store
        .conn
        .lock()
        .unwrap()
        .execute(
            "DELETE FROM audit_log WHERE id = (SELECT MAX(id) FROM audit_log WHERE skill_id = 'a')",
            [],
        )
        .unwrap();
    // A hold kept before holds said how they hold: held back, unnamed.
    held_by_hand(store, "old", &["mine.md"]);
    let key = "audit_active_hold:old";
    let mut slot: Value = serde_json::from_str(&store.get_setting(key).unwrap().unwrap()).unwrap();
    slot.as_object_mut().unwrap().remove("held_as");
    store.set_setting(key, &slot.to_string()).unwrap();

    let (report, _, _) = health(store, false);
    let causes: Vec<(SkillState, &str)> = report
        .updates
        .groups
        .iter()
        .map(|group| (group.cause, group.skills[0].id.as_str()))
        .collect();
    assert_eq!(
        causes,
        [
            (SkillState::HeldOverwrites, "a"),
            (SkillState::HeldBack, "old")
        ]
    );
}

#[test]
fn a_held_merge_says_the_revision_it_waits_at_and_since_when() {
    let lib = library();
    let store = &lib.store;
    add(store, git_skill("a", TEAM_URL));
    let pending = skill_update_merge::pending::save_hold(
        &stored(store, "a"),
        OTHER_REVISION,
        REVISION,
        &[],
        &[],
        |_| unreachable!("no conflict to keep versions of"),
    )
    .unwrap();

    let (_, json, _) = health(store, false);
    let group = &json["updates"]["groups"][0];
    assert_eq!(group["cause"], "held_merge_conflict");
    let held_at = DateTime::<Utc>::from_timestamp(pending.created_at, 0)
        .unwrap()
        .to_rfc3339();
    assert_eq!(
        group["skills"][0]["hold"],
        json!({"automatic": false, "remote_revision": OTHER_REVISION, "held_at": held_at})
    );
    assert_eq!(group["since"], json!(held_at));
}

#[test]
fn a_pinned_skill_whose_source_is_gone_shows_where_it_could_switch_to() {
    let lib = library();
    let store = &lib.store;
    super::secrets::gone_with_a_marked_watch(store, "pinned");
    pinning::pin(store, "pinned", None).unwrap();

    let (_, json, exit_code) = health(store, false);
    assert_eq!(exit_code, 0, "a pin is the owner's answer");
    let pinned = &json["updates"]["pinned_in_source_state"][0];
    assert_eq!(pinned["source_state"], "source_gone");
    assert_eq!(
        pinned["suggested_sources"][0]["git_url"],
        "https://host.test/org/repo.git"
    );
    let text = plain(store);
    assert!(
        text.contains(
            "Pinned beside source_gone: pinned; could switch to https://host.test/org/repo.git"
        ),
        "{text}"
    );
}

#[test]
fn holds_that_cannot_be_read_stop_the_report() {
    let lib = library();
    let store = &lib.store;
    add(store, git_skill("a", TEAM_URL));
    store
        .conn
        .lock()
        .unwrap()
        .execute_batch("ALTER TABLE settings RENAME TO settings_elsewhere")
        .unwrap();

    let err = health_cli::run(store, false, true)
        .map(drop)
        .expect_err("the holds could not be read");
    assert_eq!(health_cli::exit_code_for(&err), health_cli::EXIT_CANNOT_RUN);
}

/// A skill whose row cannot be read stops the report, offline and with
/// --check: a report that left it out would count a library it never read
/// in full.
#[test]
fn a_skill_row_that_cannot_be_read_stops_the_report() {
    let lib = library();
    let store = &lib.store;
    add(store, git_skill("a", TEAM_URL));
    add(store, git_skill("b", TEAM_URL));
    store
        .conn
        .lock()
        .unwrap()
        .execute_batch("UPDATE skills SET name = x'ff' WHERE id = 'b';")
        .unwrap();

    for check in [false, true] {
        let Err(err) = health_cli::run(store, check, true) else {
            panic!("--check {check}: a report without the unreadable skill");
        };
        assert_eq!(
            health_cli::exit_code_for(&err),
            1,
            "--check {check}: {err:#}"
        );
    }
}
