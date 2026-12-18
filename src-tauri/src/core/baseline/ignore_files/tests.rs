use super::*;
use crate::core::baseline::Origin;
use std::fs;
use tempfile::tempdir;

fn write(dir: &Path, path: &str, body: &[u8]) {
    let path = dir.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
}

fn baseline() -> Baseline {
    Baseline {
        skill_id: "demo".to_string(),
        revision: "a".repeat(40),
        origin: Origin::Install,
        recorded_at: 1,
        tree_id: None,
        content_hash: None,
        files: vec![BaselineFile {
            path: "SKILL.md".to_string(),
            sha256: "0".repeat(64),
        }],
    }
}

#[test]
fn every_gitignore_counts_nested_ones_too_but_not_inside_git() {
    let tmp = tempdir().unwrap();
    write(tmp.path(), ".gitignore", b"dist/\r\n");
    write(tmp.path(), "notes/.gitignore", b"*.txt\n");
    write(tmp.path(), ".git/.gitignore", b"ignored\n");
    write(tmp.path(), "SKILL.md", b"---\nname: demo\n---\n");

    assert_eq!(
        ignore_file_paths(tmp.path()).unwrap(),
        vec![".gitignore", "notes/.gitignore"]
    );
    let files = ignore_files_of(tmp.path()).unwrap();
    assert_eq!(
        files[0].text.as_deref(),
        Some("dist/\r\n"),
        "upstream's bytes, as they are"
    );
    assert_eq!(
        files[0].sha256,
        folded_sha256(b"dist/\n"),
        "line endings aside"
    );
}

#[test]
fn trees_differing_only_in_line_endings_hold_the_same_rules() {
    let tmp = tempdir().unwrap();
    let (left, right) = (tmp.path().join("left"), tmp.path().join("right"));
    write(&left, ".gitignore", b"dist/\n");
    write(&right, ".gitignore", b"dist/\r\n");
    assert!(same_ignore_files(&left, &right).unwrap());

    write(&right, "notes/.gitignore", b"*.txt\n");
    assert!(!same_ignore_files(&left, &right).unwrap());
}

#[test]
fn a_baseline_written_before_gitignores_were_recorded_reads_as_unrecorded() {
    let json = serde_json::to_value(baseline()).unwrap();
    assert!(json.get("gitignores").is_none());

    let record: BaselineRecord = serde_json::from_value(json).unwrap();
    assert_eq!(record.baseline, baseline());
    assert_eq!(record.gitignores, None);
    assert_eq!(record.ignore_manifest(), None);
}

#[test]
fn a_record_keeps_empty_apart_from_unrecorded_and_old_readers_still_read_it() {
    let empty = BaselineRecord {
        baseline: baseline(),
        gitignores: Some(Vec::new()),
        checkpoint_note: None,
    };
    let json = serde_json::to_value(&empty).unwrap();
    assert_eq!(json["gitignores"], serde_json::json!([]));
    assert_eq!(
        serde_json::from_value::<BaselineRecord>(json.clone()).unwrap(),
        empty
    );
    assert_eq!(
        serde_json::from_value::<Baseline>(json).unwrap(),
        baseline()
    );

    let recorded = BaselineRecord {
        baseline: baseline(),
        gitignores: Some(vec![IgnoreFile {
            path: GITIGNORE.to_string(),
            sha256: folded_sha256(b"dist/\n"),
            text: Some("dist/\n".to_string()),
        }]),
        checkpoint_note: None,
    };
    let json = serde_json::to_value(&recorded).unwrap();
    assert_eq!(
        serde_json::from_value::<BaselineRecord>(json).unwrap(),
        recorded
    );
    assert_eq!(
        recorded.ignore_manifest(),
        Some(vec![BaselineFile {
            path: GITIGNORE.to_string(),
            sha256: folded_sha256(b"dist/\n"),
        }])
    );
}
