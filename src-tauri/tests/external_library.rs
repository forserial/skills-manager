//! The CLI uses OS known folders on Windows. Only run these subprocesses
//! where HOME redirects the entire user profile into the fixture.
#![cfg(unix)]

use std::{fs, path::Path, process::Command};

use rusqlite::Connection;
use serde_json::Value;

fn cli(home: &Path, cwd: &Path, root: &Path, args: &[&str]) -> Value {
    let output = Command::new(env!("CARGO_BIN_EXE_skills-manager-cli"))
        .current_dir(cwd)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_COUNT", "1")
        .env(
            "GIT_CONFIG_KEY_0",
            format!(
                "url.file://{}.insteadOf",
                home.parent().unwrap().join("source").display()
            ),
        )
        .env(
            "GIT_CONFIG_VALUE_0",
            "https://github.com/fixture/skills-root-test.git",
        )
        .env("GIT_ALLOW_PROTOCOL", "file")
        .args(["--json", "--skills-root"])
        .arg(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn relative_external_library_keeps_new_and_legacy_records_in_the_same_library() {
    for (db_only, legacy_path) in [
        (false, "./my-skills/demo"),
        (true, "./my-skills/demo"),
        (true, "./demo"),
    ] {
        let fixture = tempfile::tempdir().unwrap();
        let canonical = fixture.path().canonicalize().unwrap();
        let cwd = canonical.as_path();
        let home = cwd.join("home");
        let source = cwd.join("source");
        let other = cwd.join("other");
        let root = cwd.join("my-skills");
        let decoy = other.join("my-skills/demo");
        for dir in [&home, &source, &decoy] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::create_dir(source.join("demo")).unwrap();
        fs::write(
            source.join("demo/SKILL.md"),
            "---\nname: demo\ndescription: fixture\n---\n",
        )
        .unwrap();
        fs::write(decoy.join("marker"), "keep").unwrap();
        for args in [
            &["init", "-q"][..],
            &["add", "demo/SKILL.md"],
            &["commit", "-qm", "fixture"],
        ] {
            let status = Command::new("git")
                .current_dir(&source)
                .env("HOME", &home)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .args([
                    "-c",
                    "user.name=Fixture",
                    "-c",
                    "user.email=test@example.invalid",
                ])
                .args(args)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        }

        let install = [
            "skills",
            "install",
            "fixture/skills-root-test@demo",
            "--skillssh",
        ];
        let installed = cli(&home, cwd, Path::new("./my-skills"), &install);
        assert_eq!(
            Path::new(installed["central_path"].as_str().unwrap()),
            root.join("demo")
        );
        let id = installed["skill_id"].as_str().unwrap();
        let reinstalled = if legacy_path == "./demo" {
            cli(&home, &root, Path::new("."), &install)
        } else {
            cli(&home, cwd, Path::new("my-skills"), &install)
        };
        assert_eq!(reinstalled["skill_id"], id);
        let status = cli(
            &home,
            &other,
            Path::new("../my-skills"),
            &["repo", "status"],
        );
        assert_eq!(status["skill_count"], 1);
        let db = Path::new(status["db_path"].as_str().unwrap());
        assert!(db.starts_with(&home));

        // Model the row written by the old CLI. Without metadata, the
        // startup reindex cannot repair it on behalf of the CLI.
        let conn = Connection::open(db).unwrap();
        assert_eq!(
            conn.execute(
                "UPDATE skills SET central_path = ?1 WHERE id = ?2",
                [legacy_path, id]
            )
            .unwrap(),
            1
        );
        drop(conn);
        if db_only {
            fs::rename(root.join(".skills-manager"), cwd.join("saved-metadata")).unwrap();
        }
        let removed = cli(&home, &other, &root, &["skills", "remove", id, "--yes"]);
        assert_eq!(removed["deleted"], 1);
        assert!(!root.join("demo").exists());
        assert_eq!(fs::read_to_string(decoy.join("marker")).unwrap(), "keep");
        assert!(source.join("demo/SKILL.md").is_file());
    }
}

#[test]
fn legacy_local_sources_survive_reindex_and_reimport_from_another_directory() {
    for (kind, db_only, adopted) in [
        ("local", false, true),
        ("import", true, true),
        ("import", false, false),
        ("local", true, false),
    ] {
        let fixture = tempfile::tempdir().unwrap();
        let cwd = fixture.path().canonicalize().unwrap();
        let home = cwd.join("home");
        let source = cwd.join("original");
        let root = cwd.join("my-skills");
        let central = root.join("demo");
        let other = cwd.join("other");
        let legacy = "my-skills/demo";
        let decoy = other.join(legacy);
        for dir in [&home, &source, &decoy] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::write(source.join("SKILL.md"), "---\nname: demo\n---\n").unwrap();
        fs::write(source.join("content"), "installed").unwrap();
        fs::copy(source.join("SKILL.md"), decoy.join("SKILL.md")).unwrap();
        fs::write(decoy.join("content"), "decoy").unwrap();
        let installed = cli(
            &home,
            &cwd,
            Path::new("my-skills"),
            &[
                "skills",
                "install",
                source.to_str().unwrap(),
                "--local",
                "--name",
                "demo",
            ],
        );
        let id = installed["skill_id"].as_str().unwrap();
        let status = cli(&home, &cwd, &root, &["repo", "status"]);
        let db = Connection::open(status["db_path"].as_str().unwrap()).unwrap();

        // Adoption used the exact recorded path as the source. A separate
        // original is stored only in the DB, even when metadata is present.
        let old_source = if adopted {
            legacy
        } else {
            source.to_str().unwrap()
        };
        assert_eq!(db.execute(
            "UPDATE skills SET central_path = ?1, source_type = ?2, source_ref = ?3 WHERE id = ?4",
            [legacy, kind, old_source, id],
        ).unwrap(), 1);
        let metadata = root.join(".skills-manager");
        if db_only {
            fs::rename(metadata, cwd.join("saved-metadata")).unwrap();
        } else {
            let file = metadata.join("skills").join(format!("{id}.json"));
            let mut record: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
            assert!(record["source"]["ref"].is_null());
            record["source"]["type"] = kind.into();
            fs::write(file, serde_json::to_vec(&record).unwrap()).unwrap();
        }
        fs::write(source.join("content"), "original changed").unwrap();

        let expected_source = if adopted { &central } else { &source };
        let read_paths = || {
            db.query_row(
                "SELECT central_path, source_ref FROM skills WHERE id = ?1",
                [id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .unwrap()
        };
        let check = cli(&home, &other, &root, &["skills", "check", id, "--force"]);
        assert_eq!(
            check[0]["update_status"],
            if adopted {
                "up_to_date"
            } else {
                "update_available"
            }
        );
        let paths = read_paths();
        assert_eq!(Path::new(&paths.0), central);
        assert_eq!(Path::new(&paths.1), expected_source);
        // An adopted source is the library copy itself: the update finds it
        // unchanged and leaves it in place (sm-2eo.2).
        let update = cli(&home, &other, &root, &["skills", "update", id]);
        assert_eq!(update[0]["refreshed"], !adopted, "{update}");
        assert_eq!(
            update[0]["outcome"],
            if adopted { "unchanged" } else { "applied" },
            "{update}"
        );
        assert_eq!(
            fs::read_to_string(central.join("content")).unwrap(),
            if adopted {
                "installed"
            } else {
                "original changed"
            }
        );
        assert_eq!(fs::read_to_string(decoy.join("content")).unwrap(), "decoy");

        let check = cli(
            &home,
            &other,
            Path::new("../my-skills"),
            &["skills", "check", id, "--force"],
        );
        assert_eq!(check[0]["update_status"], "up_to_date");
        assert_eq!(read_paths(), paths);
    }
}
