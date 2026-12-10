//! Exercise the production parser, update dispatch, output and process status.
//! The child opens a scratch database directly: production startup would put
//! external-checkout metadata under the real home even with --skills-root.
use super::*;
use app_lib::core::skill_store::SkillRecord;
use serde_json::json;

const CASE_ENV: &str = "SKILLS_MANAGER_CLI_OUTCOME_CASE";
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
    let temp = tempdir().unwrap();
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
        .env(PROBE_ENV, temp.path())
        .env(CASE_ENV, case)
        .env("SKILLS_MANAGER_CLI_OUTCOME_TARGET", target)
        .env("GIT_CONFIG_COUNT", "1")
        .env(
            "GIT_CONFIG_KEY_0",
            format!("url.{}/.insteadOf", file_url(&temp.path().join("up"))),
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
            "refreshed": false, "error": null, "outcome": "skipped", "skipped": true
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
    assert_eq!(rows["reimport"]["outcome"], "applied");
    assert_eq!(rows["reimport"]["refreshed"], true);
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
                "pinned": true, "refreshed": false, "skipped": false, "error": null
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
            insert_record(store, "missing", "local");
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
    let target = std::env::var("SKILLS_MANAGER_CLI_OUTCOME_TARGET").unwrap();
    let parsed = Cli::try_parse_from([
        "skills-manager-cli",
        "--skills-root",
        skills.to_str().unwrap(),
        "--json",
        "skills",
        "update",
        &target,
    ]);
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
