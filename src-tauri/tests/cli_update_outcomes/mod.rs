//! Exercise the production parser, update dispatch, output and process status.
//! The child opens a scratch database directly: production startup would put
//! external-checkout metadata under the real home even with --skills-root.
use super::*;
use app_lib::core::skill_store::SkillRecord;
use serde_json::json;

const CASE_ENV: &str = "SKILLS_MANAGER_CLI_OUTCOME_CASE";
/// The `skills` subcommand and its arguments, one per line.
const ARGS_ENV: &str = "SKILLS_MANAGER_CLI_OUTCOME_ARGS";
const OUTPUT_START: &str = "BEGIN CLI OUTPUT\n";

thread_local! {
    static LATE_PIN: std::cell::Cell<Option<&'static str>> = const { std::cell::Cell::new(None) };
}

pub(crate) fn pin_after_precheck(store: &SkillStore, skill_id: &str) {
    LATE_PIN.with(|target| {
        if target.get() == Some(skill_id) {
            target.set(None);
            assert!(!pinning::holds(skill_id));
            pinning::pin(store, skill_id, None).unwrap();
        }
    });
}

fn invoke(case: &str, target: &str, expected_status: i32) -> (String, String) {
    invoke_skills(case, &["update", target], expected_status)
}

/// Run `skills-manager-cli --json skills <args>` against the seeded `case`.
fn invoke_skills(case: &str, args: &[&str], expected_status: i32) -> (String, String) {
    let temp = tempdir().unwrap();
    invoke_in(temp.path(), case, args, expected_status)
}

/// [`invoke_skills`] with the probe's library in `root`, left for the caller.
fn invoke_in(root: &Path, case: &str, args: &[&str], expected_status: i32) -> (String, String) {
    let probe = format!(
        "{}::update_probe",
        module_path!().split_once("::").unwrap().1
    );
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            &probe,
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(PROBE_ENV, root)
        .env(CASE_ENV, case)
        .env(ARGS_ENV, args.join("\n"))
        .env("GIT_CONFIG_COUNT", "1")
        .env(
            "GIT_CONFIG_KEY_0",
            format!("url.{}/.insteadOf", file_url(&root.join("up"))),
        )
        .env("GIT_CONFIG_VALUE_0", FAKE_HOST)
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(
        output.status.code(),
        Some(expected_status),
        "{stdout}\n{stderr}"
    );
    // Strip libtest's preamble. Everything after it must be the CLI's output.
    (
        stdout.split_once(OUTPUT_START).unwrap().1.to_owned(),
        stderr,
    )
}

fn reports(case: &str, target: &str, expected_status: i32) -> BTreeMap<String, Value> {
    let (stdout, _) = invoke(case, target, expected_status);
    let rows: Vec<Value> = serde_json::from_str(&stdout).unwrap();
    let mut by_name = BTreeMap::new();
    for row in rows {
        let name = row["name"].as_str().unwrap().to_owned();
        for key in [
            "skill_id",
            "source_type",
            "refreshed",
            "error",
            "outcome",
            "skipped",
            "update_status",
        ] {
            assert!(row.get(key).is_some(), "missing {key}: {row}");
        }
        assert!(by_name.insert(name, row).is_none());
    }
    by_name
}

#[test]
fn clean_batch_reports_each_skill_and_preserves_legacy_fields() {
    let rows = reports("clean", "--all", 0);
    assert_eq!(rows.len(), 5);
    assert_eq!(
        rows["website"],
        json!({
            "skill_id": "website", "name": "website", "source_type": "well-known",
            "refreshed": false, "error": null, "outcome": "skipped", "skipped": true,
            "update_status": "unknown"
        })
    );
    assert_eq!(rows["pinned"]["outcome"], "pinned");
    assert_eq!(rows["pinned"]["pinned"], true);
    assert_eq!(rows["pinned"]["skipped"], false);
    assert!(rows["pinned"]["error"].is_null());
    assert_eq!(rows["clean"]["outcome"], "unchanged");
    assert_eq!(rows["clean"]["refreshed"], false);
    assert_eq!(rows["changed"]["outcome"], "applied");
    assert_eq!(rows["changed"]["refreshed"], true);
    // Its source folder is what the library already holds (sm-2eo.2).
    assert_eq!(rows["reimport"]["outcome"], "unchanged");
    assert_eq!(rows["reimport"]["refreshed"], false);
}

#[test]
fn mixed_batch_prints_holds_failures_and_successes_before_exit_three() {
    let rows = reports("mixed", "--all", 3);
    assert_eq!(rows.len(), 5);
    assert_eq!(rows["overwrite"]["outcome"], "held_overwrites");
    assert_eq!(
        rows["overwrite"]["held_back_overwrites"],
        json!(["library: notes.md"])
    );
    assert_eq!(rows["overwrite"]["held_back_reason"], "local_changes");
    assert_eq!(rows["remove"]["outcome"], "held_removals");
    assert_eq!(
        rows["remove"]["held_back_removals"],
        json!(["library: mine.md"])
    );
    assert_eq!(rows["both"]["outcome"], "held_removals");
    assert_eq!(
        rows["both"]["held_back_removals"],
        json!(["library: mine.md"])
    );
    assert_eq!(
        rows["both"]["held_back_overwrites"],
        json!(["library: notes.md"])
    );
    for name in ["overwrite", "remove", "both"] {
        assert_eq!(rows[name]["refreshed"], false);
        assert!(rows[name]["error"].is_null());
    }
    assert_eq!(rows["missing"]["outcome"], "failed");
    assert!(rows["missing"]["error"]
        .as_str()
        .unwrap()
        .contains("source path"));
    assert_eq!(rows["website"]["outcome"], "skipped");
}

#[test]
fn a_named_website_fails_and_a_named_pin_keeps_its_refusal_message() {
    let website = reports("website", "website", 3);
    assert_eq!(website["website"]["outcome"], "failed");
    assert_eq!(website["website"]["skipped"], false);
    assert_eq!(
        website["website"]["error"],
        "source type 'well-known' cannot be refreshed"
    );
    let pinned = reports("pinned", "pinned", 0);
    assert_eq!(pinned["pinned"]["outcome"], "pinned");
    assert!(pinned["pinned"]["error"]
        .as_str()
        .unwrap()
        .contains("skills unpin pinned"));
    assert!(pinned["pinned"].get("pinned").is_none());
}

#[test]
fn named_update_reports_a_pin_created_after_precheck() {
    let rows = reports("late-pin", "late", 0);
    assert_eq!(rows.len(), 1);
    let row = &rows["late"];
    assert_eq!(row["outcome"], "pinned");
    assert_eq!(row["refreshed"], false);
    assert_eq!(row["skipped"], false);
    assert!(row.get("pinned").is_none());
    assert!(row["error"].as_str().unwrap().contains("skills unpin late"));
}

#[test]
fn batch_update_reports_a_pin_created_after_precheck_and_all_other_rows() {
    for (case, exit_code) in [("late-pin", 0), ("late-pin-with-failure", 3)] {
        let rows = reports(case, "--all", exit_code);
        assert_eq!(
            rows["late"],
            json!({
                "name": "late", "skill_id": "late", "source_type": "git", "outcome": "pinned",
                "pinned": true, "refreshed": false, "skipped": false, "error": null,
                "update_status": "unknown"
            })
        );
        assert_eq!(rows["website"]["outcome"], "skipped");
        if case == "late-pin-with-failure" {
            assert_eq!(rows.len(), 3);
            assert_eq!(rows["broken"]["outcome"], "failed");
            assert_eq!(
                rows["broken"]["error"],
                "Git skill is missing its source URL"
            );
        } else {
            assert_eq!(rows.len(), 2);
        }
    }
}

#[test]
fn named_merge_and_conflict_have_distinct_exit_codes() {
    let merged = reports("merge", "edited", 0);
    assert_eq!(merged["edited"]["outcome"], "merged");
    assert_eq!(merged["edited"]["merged"], json!(["SKILL.md"]));
    let conflict = reports("conflict", "edited", 3);
    assert_eq!(conflict["edited"]["outcome"], "held_merge_conflict");
    assert_eq!(conflict["edited"]["merge_conflicts"][0]["path"], "SKILL.md");
    assert_eq!(conflict["edited"]["merge_conflicts"][0]["kind"], "text");
    assert_eq!(conflict["edited"]["refreshed"], false);
}

#[test]
fn a_local_edit_is_merged_only_when_there_is_an_update() {
    let carried = reports("carry", "edited", 0);
    assert_eq!(carried["edited"]["outcome"], "merged");
    assert!(carried["edited"].get("merged").is_none());
    let unchanged = reports("only-local", "edited", 0);
    assert_eq!(unchanged["edited"]["outcome"], "unchanged");
    assert_eq!(unchanged["edited"]["refreshed"], false);
}

/// The update and merge rows `skills update <args>` wrote for the seeded
/// `case`, as "action: detail" per skill name, oldest first.
fn update_audit(case: &str, args: &[&str], expected_status: i32) -> BTreeMap<String, Vec<String>> {
    let temp = tempdir().unwrap();
    invoke_in(temp.path(), case, args, expected_status);
    let store = SkillStore::new(&temp.path().join("fixture.db")).unwrap();
    let mut by_name: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for row in store.list_audit(None).unwrap().into_iter().rev() {
        if matches!(row.action.as_str(), "update" | "merge") {
            by_name
                .entry(row.skill_name.unwrap_or_default())
                .or_default()
                .push(format!("{}: {}", row.action, row.detail.unwrap_or_default()));
        }
    }
    by_name
}

/// The one row `rows` holds, which must start with `prefix`.
fn only_row_starting<'a>(rows: &'a [String], prefix: &str) -> &'a str {
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert!(rows[0].starts_with(prefix), "{rows:?}");
    &rows[0]
}

/// sm-2eo.2: `skills update` writes the rows the app's update writes. An
/// update that changed and held nothing writes none, and a hold says so.
#[test]
fn update_audits_what_happened_and_nothing_for_an_unchanged_skill() {
    let clean = update_audit("clean", &["update", "--all"], 0);
    assert_eq!(clean.get("clean"), None, "{clean:?}");
    assert_eq!(clean["changed"], ["update: git; applied"]);
    assert_eq!(clean.get("reimport"), None, "{clean:?}");

    let mixed = update_audit("mixed", &["update", "--all"], 3);
    let held = only_row_starting(
        &mixed["overwrite"],
        "update: git; held_overwrites — would replace 1 locally edited file(s) (local_changes); remote ",
    );
    assert!(!held.contains("unchanged"), "{held}");

    let conflict = update_audit("conflict", &["update", "edited"], 3);
    only_row_starting(
        &conflict["edited"],
        "update: git; held_merge_conflict — 1 conflict(s) to resolve; remote ",
    );

    let merged = update_audit("merge", &["update", "edited"], 0);
    assert_eq!(merged["edited"].len(), 2, "{merged:?}");
    assert!(merged["edited"][0].starts_with("merge: applied; 1 merged"), "{merged:?}");
    assert_eq!(merged["edited"][1], "update: git; merged");

    // Carrying the same local edit again, with nothing new upstream.
    let carried = update_audit("only-local", &["update", "edited"], 0);
    assert_eq!(carried.get("edited"), None, "{carried:?}");
}

/// sm-2eo.4: a named update finds the skill gone from its fetched source.
#[test]
fn a_named_update_reports_a_gone_source_with_a_suggestion_before_exit_three() {
    let rows = reports("gone", "gone", 3);
    let row = &rows["gone"];
    assert_eq!(row["outcome"], "source_gone");
    assert_eq!(row["update_status"], "source_gone");
    assert_eq!(row["refreshed"], false);
    assert_eq!(row["skipped"], false);
    assert!(row["error"].is_null());
    assert_eq!(
        row["suggested_sources"],
        json!([{"git_url": "https://example.test/fork.git", "subpath": "skills/gone", "branch": null}])
    );
}

#[test]
fn a_named_update_reports_an_unreachable_repository_with_its_error_before_exit_three() {
    let rows = reports("unreachable", "offline", 3);
    let row = &rows["offline"];
    assert_eq!(row["outcome"], "source_unreachable");
    assert_eq!(row["update_status"], "source_unreachable");
    assert_eq!(row["refreshed"], false);
    assert_eq!(row["skipped"], false);
    assert!(row["error"].as_str().is_some_and(|error| !error.is_empty()));
    assert!(row.get("suggested_sources").is_none());
}

/// `--all` is unattended, so it passes over both source states; a pin on a
/// gone skill keeps both states visible (owner's decision, detail 2).
#[test]
fn update_all_passes_over_source_states_and_shows_a_pin_beside_a_gone_source() {
    let rows = reports("states", "--all", 3);
    assert_eq!(rows.len(), 3);
    let gone = &rows["gone"];
    assert_eq!(gone["outcome"], "source_gone");
    assert_eq!(gone["update_status"], "source_gone");
    assert_eq!(gone["skipped"], true);
    assert!(gone["error"].is_null());
    assert_eq!(gone["suggested_sources"][0]["git_url"], "https://example.test/fork.git");
    let offline = &rows["offline"];
    assert_eq!(offline["outcome"], "source_unreachable");
    assert_eq!(offline["update_status"], "source_unreachable");
    assert_eq!(offline["skipped"], true);
    assert_eq!(offline["error"], UNREACHABLE_ERROR);
    let pinned = &rows["pinned-gone"];
    assert_eq!(pinned["outcome"], "pinned");
    assert_eq!(pinned["pinned"], true);
    assert_eq!(pinned["update_status"], "source_gone");
}

/// sm-2eo.4: `set-source --local` keeps a gone skill's copy as a local
/// skill, in place; the library-level effects are covered in `core`.
#[test]
fn set_source_local_keeps_a_gone_skill_as_a_local_skill() {
    let (stdout, _) = invoke_skills("keep-local", &["set-source", "gone", "--local", "--dry-run"], 0);
    let report: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(report["skill_id"], "gone");
    assert_eq!(report["previous_source_type"], "git");
    assert_eq!(report["previous_update_status"], "source_gone");
    assert_eq!(report["dry_run"], true);

    let (stdout, _) = invoke_skills("keep-local", &["set-source", "gone", "--local"], 0);
    let report: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(report["previous_source_ref"], "https://example.test/gone.git");
    assert_eq!(report["dry_run"], false);
}

#[test]
fn set_source_local_refuses_git_options_and_a_local_skill() {
    for conflicting in [
        &["--git-url", "https://example.test/x.git"][..],
        &["--subpath", "skills/x"],
        &["--branch", "main"],
        &["--force"],
    ] {
        let mut args = vec!["set-source", "gone", "--local"];
        args.extend_from_slice(conflicting);
        let (stdout, stderr) = invoke_skills("keep-local", &args, 2);
        assert!(stdout.is_empty(), "{conflicting:?}");
        assert_eq!(
            serde_json::from_str::<Value>(&stderr).unwrap()["code"],
            "INVALID_ARGUMENT",
            "{conflicting:?}"
        );
    }
    let (_, stderr) = invoke_skills("keep-local", &["set-source", "gone"], 2);
    assert!(stderr.contains("--git-url"), "{stderr}");
    let (_, stderr) = invoke_skills("keep-local", &["set-source", "mine", "--local"], 1);
    assert!(stderr.contains("only those can be kept as local skills"), "{stderr}");
}

/// sm-2eo.4, round 2 A4: a skill kept as local has no source folder to read
/// again. `update --all`, a named update and `check` pass it over instead of
/// failing it, so a library holding one still exits 0.
#[test]
fn a_skill_kept_as_local_is_passed_over_not_failed() {
    let rows = reports("kept-local", "--all", 0);
    assert_eq!(rows["kept"]["outcome"], "skipped");
    assert_eq!(rows["kept"]["skipped"], true);
    assert!(rows["kept"]["error"].is_null());
    assert_eq!(rows["kept"]["update_status"], "local_only");
    assert_eq!(rows["clean"]["outcome"], "unchanged");

    let named = reports("kept-local", "kept", 0);
    assert_eq!(named["kept"]["outcome"], "skipped");
    assert!(named["kept"]["error"].as_str().unwrap().contains("no source folder"));

    let (stdout, _) = invoke_skills("kept-local", &["check", "--all", "--force"], 0);
    let rows: Vec<Value> = serde_json::from_str(&stdout).unwrap();
    let kept = rows.iter().find(|row| row["name"] == "kept").unwrap();
    assert_eq!(kept["skipped"], true);
    assert_eq!(kept["update_status"], "local_only");
}

/// sm-2eo.4: `skills check --json` passes over skills already in a source
/// state, and reports the state a check records.
#[test]
fn check_reports_source_states_as_recorded() {
    let (stdout, _) = invoke_skills("check-states", &["check", "--all", "--force"], 0);
    let rows: Vec<Value> = serde_json::from_str(&stdout).unwrap();
    let row = |name: &str| rows.iter().find(|row| row["name"] == name).unwrap().clone();
    let gone = row("gone");
    assert_eq!(gone["skipped"], true);
    assert_eq!(gone["update_status"], "source_gone");
    let offline = row("offline");
    assert_eq!(offline["skipped"], true);
    assert_eq!(offline["update_status"], "source_unreachable");
    assert_eq!(offline["last_check_error"], UNREACHABLE_ERROR);
    let unanswered = row("unanswered");
    assert_eq!(unanswered["skipped"], false);
    assert_eq!(unanswered["update_status"], "source_unreachable");
    assert!(unanswered["last_check_error"].as_str().is_some_and(|error| !error.is_empty()));
}

#[test]
fn unknown_skill_and_bad_argument_keep_their_exit_codes() {
    let (stdout, stderr) = invoke("empty", "absent", 1);
    assert!(stdout.is_empty());
    assert_eq!(serde_json::from_str::<Value>(&stderr).unwrap()["ok"], false);
    let (stdout, stderr) = invoke("empty", "--invalid-flag", 2);
    assert!(stdout.is_empty());
    assert_eq!(
        serde_json::from_str::<Value>(&stderr).unwrap()["code"],
        "INVALID_ARGUMENT"
    );
}

fn insert_record(store: &SkillStore, name: &str, source_type: &str) {
    store
        .insert_skill(&SkillRecord {
            id: name.into(),
            name: name.into(),
            source_type: source_type.into(),
            description: None,
            source_ref: None,
            source_ref_resolved: None,
            source_subpath: None,
            source_branch: None,
            source_revision: None,
            remote_revision: None,
            central_path: central_repo::skills_dir()
                .join(name)
                .to_string_lossy()
                .into_owned(),
            content_hash: None,
            enabled: true,
            created_at: 1,
            updated_at: 1,
            status: "ok".into(),
            update_status: "unknown".into(),
            last_checked_at: None,
            last_check_error: None,
        })
        .unwrap();
}

/// A local skill installed from `source`, or kept as local with no source.
fn insert_local_record(store: &SkillStore, name: &str, source: Option<&Path>) {
    insert_record(store, name, "local");
    let source = source.map(|path| path.to_string_lossy().into_owned());
    store
        .update_skill_after_reinstall(
            name, name, None, "local", source.as_deref(), None, None, None, None, None, None, "unknown",
        )
        .unwrap();
}

const UNREACHABLE_ERROR: &str =
    "fatal: unable to access 'https://example.test/private.git/': The requested URL returned error: 403";

/// A git skill installed from `subpath` of `url` at `revision`.
fn insert_git_record(store: &SkillStore, name: &str, url: &str, subpath: &str, revision: &str) {
    insert_record(store, name, "git");
    fs::create_dir_all(central_repo::skills_dir().join(name)).unwrap();
    fs::write(
        central_repo::skills_dir().join(name).join("SKILL.md"),
        SKILL_MD.replace("NAME", name),
    )
    .unwrap();
    store
        .update_skill_source_metadata(name, Some(url), Some(subpath), None, Some(revision))
        .unwrap();
    store
        .update_skill_check_state(name, Some(revision), "up_to_date", None)
        .unwrap();
}

fn watch_fork(store: &SkillStore, name: &str) {
    let watch = watched_upstreams::NewWatch {
        git_url: "https://example.test/fork.git".into(),
        subpath: Some(format!("skills/{name}")),
        revision: Some("1111111111111111111111111111111111111111".into()),
        ..Default::default()
    };
    watched_upstreams::add(store, name, watch, None).unwrap();
}

/// A local port nothing listens on.
fn closed_port_url() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    format!("http://127.0.0.1:{port}/owner/skills.git")
}

fn seed(store: &SkillStore, root: &Path, case: &str) {
    if matches!(case, "clean" | "mixed" | "website") {
        insert_record(store, "website", "well-known");
    }
    if matches!(case, "clean" | "pinned") {
        insert_record(store, "pinned", "git");
        pinning::pin(store, "pinned", None).unwrap();
    }
    if matches!(case, "clean" | "mixed") {
        let name = if case == "clean" {
            "reimport"
        } else {
            "remove"
        };
        let source = root.join("source");
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("SKILL.md"), SKILL_MD.replace("NAME", name)).unwrap();
        let report = run_install(
            store,
            source.to_str().unwrap(),
            Some(name),
            InstallKind::Local,
            SyncTarget::None,
        )
        .unwrap();
        if case == "mixed" {
            fs::write(Path::new(&report.central_path).join("mine.md"), "keep me").unwrap();
        }
    }
    match case {
        "clean" => {
            install(store, &Upstream::new(root, "clean"), "clean");
            let changed = Upstream::new(root, "changed");
            install(store, &changed, "changed");
            changed.commit(&[("notes.md", "new upstream\n")]);
        }
        "mixed" => {
            // A local skill whose source folder has since disappeared.
            insert_local_record(store, "missing", Some(&root.join("vanished")));
            for name in ["overwrite", "both"] {
                let up = Upstream::new(root, name);
                let library = install(store, &up, name);
                fs::write(library.join("notes.md"), "local edit\n").unwrap();
                if name == "both" {
                    fs::write(library.join("mine.md"), "keep me").unwrap();
                }
                up.commit(&[("notes.md", "new upstream\n")]);
            }
        }
        "merge" | "conflict" | "carry" | "only-local" => {
            let up = Upstream::new(root, "edited");
            let library = install(store, &up, "edited");
            let original = read(&library.join("SKILL.md"));
            fs::write(
                library.join("SKILL.md"),
                original.replace("line one", "my change"),
            )
            .unwrap();
            match case {
                "only-local" => {}
                "carry" => {
                    up.commit(&[("notes.md", "new upstream\n")]);
                }
                _ => {
                    let line = if case == "merge" {
                        "line five"
                    } else {
                        "line one"
                    };
                    up.commit(&[("SKILL.md", &original.replace(line, "upstream change"))]);
                }
            }
        }
        "late-pin" | "late-pin-with-failure" => {
            insert_record(store, "late", "git");
            insert_record(store, "website", "well-known");
            if case == "late-pin-with-failure" {
                insert_record(store, "broken", "git");
            }
            LATE_PIN.set(Some("late"));
        }
        "gone" => {
            let dir = root.join("up").join("monorepo");
            fs::create_dir_all(dir.join("skills/gone")).unwrap();
            fs::write(dir.join("skills/gone/SKILL.md"), SKILL_MD.replace("NAME", "gone")).unwrap();
            fs::write(dir.join("README.md"), "kept\n").unwrap();
            git_in(&dir, &["init", "-q", "-b", "main"]);
            git_in(&dir, &["add", "-A"]);
            git_in(&dir, &["commit", "-qm", "init"]);
            let first = git_in(&dir, &["rev-parse", "HEAD"]);
            let url = format!("{FAKE_HOST}monorepo");
            insert_git_record(store, "gone", &url, "skills/gone", &first);
            watch_fork(store, "gone");
            git_in(&dir, &["rm", "-rq", "skills/gone"]);
            git_in(&dir, &["commit", "-qm", "retire gone"]);
        }
        "unreachable" => {
            let url = closed_port_url();
            insert_git_record(store, "offline", &url, "skills/offline", "1111111111111111111111111111111111111111");
        }
        "states" => {
            let url = closed_port_url();
            let revision = "1111111111111111111111111111111111111111";
            for name in ["gone", "offline", "pinned-gone"] {
                insert_git_record(store, name, &url, &format!("skills/{name}"), revision);
            }
            for name in ["gone", "pinned-gone"] {
                store
                    .update_skill_check_state(name, Some(revision), "source_gone", None)
                    .unwrap();
            }
            store
                .update_skill_check_state(
                    "offline",
                    Some(revision),
                    "source_unreachable",
                    Some(UNREACHABLE_ERROR),
                )
                .unwrap();
            watch_fork(store, "gone");
            pinning::pin(store, "pinned-gone", None).unwrap();
        }
        "keep-local" => {
            let revision = "1111111111111111111111111111111111111111";
            insert_git_record(store, "gone", "https://example.test/gone.git", "skills/gone", revision);
            store
                .update_skill_check_state("gone", Some(revision), "source_gone", None)
                .unwrap();
            pinning::pin(store, "gone", None).unwrap();
            let folder = root.join("mine-source");
            fs::create_dir_all(&folder).unwrap();
            insert_local_record(store, "mine", Some(&folder));
            fs::create_dir_all(central_repo::skills_dir().join("mine")).unwrap();
        }
        "kept-local" => {
            install(store, &Upstream::new(root, "clean"), "clean");
            let revision = "1111111111111111111111111111111111111111";
            insert_git_record(store, "kept", "https://example.test/kept.git", "skills/kept", revision);
            store
                .update_skill_check_state("kept", Some(revision), "source_gone", None)
                .unwrap();
            // What `skills set-source kept --local` does.
            cmd::keep_skill_as_local_internal(store, "kept", false).unwrap();
        }
        "check-states" => {
            let url = closed_port_url();
            let revision = "1111111111111111111111111111111111111111";
            for name in ["gone", "offline", "unanswered"] {
                insert_git_record(store, name, &url, &format!("skills/{name}"), revision);
            }
            store
                .update_skill_check_state("gone", Some(revision), "source_gone", None)
                .unwrap();
            store
                .update_skill_check_state(
                    "offline",
                    Some(revision),
                    "source_unreachable",
                    Some(UNREACHABLE_ERROR),
                )
                .unwrap();
        }
        "website" | "pinned" | "empty" => {}
        _ => panic!("unknown case {case}"),
    }
}

#[test]
#[ignore = "run by invoke in its own process with a temporary database"]
fn update_probe() {
    let Some(root) = probe_root() else { return };
    let skills = root.join("skills");
    central_repo::set_runtime_base_dir_override(Some(root.clone()));
    central_repo::set_runtime_skills_dir_override(Some(skills.clone()));
    fs::create_dir_all(&skills).unwrap();
    let store = SkillStore::new(&root.join("fixture.db")).unwrap();
    seed(&store, &root, &std::env::var(CASE_ENV).unwrap());
    let args = std::env::var(ARGS_ENV).unwrap();
    let parsed = Cli::try_parse_from(
        [
            "skills-manager-cli",
            "--skills-root",
            skills.to_str().unwrap(),
            "--json",
            "skills",
        ]
        .into_iter()
        .chain(args.split('\n')),
    );
    print!("{OUTPUT_START}");
    finish_cli(parsed, true, |cli| {
        assert_eq!(cli.skills_root.as_ref(), Some(&skills));
        let Commands::Skills(args) = cli.command else {
            unreachable!()
        };
        run_skills(args, &store, cli.json)
    });
    std::process::exit(0);
}
