//! The audit log's policy (sm-2eo.2), through the writers every update
//! caller uses: the app's update and batch commands and `skills update`.

use super::*;
use crate::commands::skills::{self as cmd, PendingRemoval};
use crate::core::audit_log::AuditEntry;
use crate::core::baseline::{OverwriteReason, PendingOverwrite};
use crate::core::skill_store::{SkillRecord, SkillStore};
use crate::core::skill_update_merge::{ConflictKind, MergeConflict, MergeReport};
use crate::core::{central_repo, pinning};
use std::path::PathBuf;
use std::sync::MutexGuard;
use tempfile::{tempdir, TempDir};

const REV1: &str = "1111111111111111111111111111111111111111";
const REV2: &str = "2222222222222222222222222222222222222222";

/// A scratch library: the fixtures read pins and fork files under the base
/// folder, so every folder the library would open is redirected.
struct Library {
    _lock: MutexGuard<'static, ()>,
    _tmp: TempDir,
    db_path: PathBuf,
    store: SkillStore,
}

impl Drop for Library {
    fn drop(&mut self) {
        central_repo::set_test_config_path_override(None);
        central_repo::set_test_home_dir_override(None);
        central_repo::set_test_base_dir_override(None);
    }
}

fn library() -> Library {
    let lock = central_repo::test_base_dir_lock();
    let tmp = tempdir().unwrap();
    let base = tmp.path().join("repo");
    central_repo::set_test_home_dir_override(Some(tmp.path().join("home")));
    central_repo::set_test_config_path_override(Some(tmp.path().join("config.json")));
    central_repo::set_test_base_dir_override(Some(base.clone()));
    std::fs::create_dir_all(central_repo::skills_dir()).unwrap();
    let db_path = base.join("test.db");
    let store = SkillStore::new(&db_path).unwrap();
    Library {
        _lock: lock,
        _tmp: tmp,
        db_path,
        store,
    }
}

fn add_git_skill(store: &SkillStore, id: &str) -> SkillRecord {
    let record = SkillRecord {
        id: id.to_string(),
        name: id.to_string(),
        description: None,
        source_type: "git".to_string(),
        source_ref: Some("https://example.invalid/repo.git".to_string()),
        source_ref_resolved: Some("https://example.invalid/repo.git".to_string()),
        source_subpath: None,
        source_branch: None,
        source_revision: Some(REV1.to_string()),
        remote_revision: Some(REV1.to_string()),
        central_path: central_repo::skills_dir()
            .join(id)
            .to_string_lossy()
            .to_string(),
        content_hash: None,
        enabled: true,
        created_at: 1,
        updated_at: 1,
        status: "ok".to_string(),
        update_status: "update_available".to_string(),
        last_checked_at: None,
        last_check_error: None,
    };
    store.upsert_skill(&record).unwrap();
    record
}

/// Upstream moved on to `revision`, as an update records before it holds.
fn upstream_at(store: &SkillStore, id: &str, revision: &str) {
    store
        .update_skill_check_state(id, Some(revision), "update_available", None)
        .unwrap();
}

/// What an update of `id` returns when it changed nothing and holds nothing.
fn unchanged(store: &SkillStore, id: &str) -> UpdateSkillResult {
    UpdateSkillResult {
        skill: cmd::managed_skill_by_id(store, id).unwrap(),
        content_changed: false,
        pending_removals: Vec::new(),
        removal_approval: None,
        pending_overwrites: Vec::new(),
        overwrite_reason: None,
        merge: None,
    }
}

fn applied(store: &SkillStore, id: &str) -> UpdateSkillResult {
    UpdateSkillResult {
        content_changed: true,
        ..unchanged(store, id)
    }
}

fn held_over_local_edits(store: &SkillStore, id: &str, files: &[&str]) -> UpdateSkillResult {
    UpdateSkillResult {
        removal_approval: Some("approval".to_string()),
        pending_overwrites: files
            .iter()
            .map(|path| PendingOverwrite {
                location: "library".to_string(),
                path: path.to_string(),
                local: None,
            })
            .collect(),
        overwrite_reason: Some(OverwriteReason::LocalChanges),
        ..unchanged(store, id)
    }
}

fn held_merge(store: &SkillStore, id: &str, conflicts: &[&str]) -> UpdateSkillResult {
    let skill = cmd::managed_skill_by_id(store, id).unwrap();
    let target_revision = skill.remote_revision.clone().unwrap();
    UpdateSkillResult {
        merge: Some(MergeReport {
            target_revision,
            baseline_revision: REV1.to_string(),
            merged: Vec::new(),
            kept_local: Vec::new(),
            resolved: Vec::new(),
            conflicts: conflicts
                .iter()
                .map(|path| MergeConflict {
                    path: path.to_string(),
                    kind: ConflictKind::Text,
                    local_sha256: Some("mine".to_string()),
                    upstream_sha256: Some("theirs".to_string()),
                })
                .collect(),
            base_source: None,
            base_message: None,
        }),
        ..unchanged(store, id)
    }
}

fn update_rows(store: &SkillStore) -> Vec<AuditEntry> {
    let mut rows: Vec<AuditEntry> = store
        .list_audit(None)
        .unwrap()
        .into_iter()
        .filter(|row| row.action == "update")
        .collect();
    rows.reverse(); // oldest first, in the order they were written
    rows
}

fn details(rows: &[AuditEntry]) -> Vec<&str> {
    rows.iter()
        .map(|row| row.detail.as_deref().unwrap_or(""))
        .collect()
}

#[test]
fn an_update_held_over_local_edits_writes_one_held_row_with_its_reason_and_file_count() {
    let lib = library();
    add_git_skill(&lib.store, "a");

    let held = held_over_local_edits(&lib.store, "a", &["notes.md", "guide.md"]);
    cmd::log_update_outcome(&lib.store, "a", "git", Ok(&held));

    let rows = update_rows(&lib.store);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].skill_id.as_deref(), Some("a"));
    assert!(rows[0].success);
    let detail = rows[0].detail.as_deref().unwrap();
    assert_eq!(
        detail,
        "git; held_overwrites — would replace 2 locally edited file(s) (local_changes); remote 111111111111"
    );
    assert!(!detail.contains("unchanged"), "{detail}");
}

#[test]
fn a_held_merge_writes_one_held_row_with_its_conflict_count() {
    let lib = library();
    add_git_skill(&lib.store, "a");

    let held = held_merge(&lib.store, "a", &["SKILL.md", "notes.md"]);
    cmd::log_update_outcome(&lib.store, "a", "git", Ok(&held));

    let rows = lib.store.list_audit(None).unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].action, "update");
    assert_eq!(
        rows[0].detail.as_deref(),
        Some("git; held_merge_conflict — 2 conflict(s) to resolve; remote 111111111111")
    );
}

#[test]
fn an_update_held_over_removals_names_the_overwrites_it_holds_too() {
    let lib = library();
    add_git_skill(&lib.store, "a");

    let held = UpdateSkillResult {
        pending_removals: vec![PendingRemoval {
            location: "library".to_string(),
            path: "old.md".to_string(),
        }],
        ..held_over_local_edits(&lib.store, "a", &["notes.md"])
    };
    cmd::log_update_outcome(&lib.store, "a", "git", Ok(&held));

    assert_eq!(
        details(&update_rows(&lib.store)),
        ["git; held_removals — would remove 1 path(s) and would replace 1 locally edited file(s) (local_changes); remote 111111111111"]
    );
}

#[test]
fn an_update_that_changes_and_holds_nothing_writes_no_row() {
    let lib = library();
    let record = add_git_skill(&lib.store, "a");

    cmd::log_update_outcome(&lib.store, "a", "git", Ok(&unchanged(&lib.store, "a")));
    // A merge that carried the same local edits again merged nothing.
    let carried = UpdateSkillResult {
        merge: Some(MergeReport {
            kept_local: vec!["SKILL.md".to_string()],
            conflicts: Vec::new(),
            ..held_merge(&lib.store, "a", &[]).merge.unwrap()
        }),
        ..unchanged(&lib.store, "a")
    };
    cmd::log_update_outcome(&lib.store, "a", "git", Ok(&carried));
    // A pin refused it: skipped, as the owner asked, not failed.
    pinning::pin(&lib.store, "a", None).unwrap();
    let refused = pinning::refuse_update_if_pinned(&record).unwrap_err();
    cmd::log_update_outcome(&lib.store, "a", "git", Err(&refused));

    let rows = update_rows(&lib.store);
    assert!(rows.is_empty(), "{rows:?}");

    cmd::log_update_outcome(&lib.store, "a", "git", Ok(&applied(&lib.store, "a")));
    assert_eq!(details(&update_rows(&lib.store)), ["git; applied"]);
}

#[test]
fn the_same_hold_attempted_twice_at_one_remote_revision_leaves_one_row() {
    let lib = library();
    add_git_skill(&lib.store, "a");
    add_git_skill(&lib.store, "b");
    let hold_a = |files: &[&str]| {
        let held = held_over_local_edits(&lib.store, "a", files);
        cmd::log_update_outcome(&lib.store, "a", "git", Ok(&held));
    };

    hold_a(&["notes.md"]);
    // Another skill's row in between does not end a's hold.
    let held_b = held_over_local_edits(&lib.store, "b", &["notes.md"]);
    cmd::log_update_outcome(&lib.store, "b", "git", Ok(&held_b));
    hold_a(&["notes.md"]);
    let rows = update_rows(&lib.store);
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(
        rows.iter()
            .filter(|row| row.skill_id.as_deref() == Some("a"))
            .count(),
        1
    );

    // A new remote revision, a different hold or an applied update in
    // between each make the next hold news again.
    upstream_at(&lib.store, "a", REV2);
    hold_a(&["notes.md"]);
    hold_a(&["notes.md"]);
    let merge = held_merge(&lib.store, "a", &["SKILL.md"]);
    cmd::log_update_outcome(&lib.store, "a", "git", Ok(&merge));
    cmd::log_update_outcome(&lib.store, "a", "git", Ok(&merge));
    cmd::log_update_outcome(&lib.store, "a", "git", Ok(&applied(&lib.store, "a")));
    hold_a(&["notes.md"]);

    let rows: Vec<AuditEntry> = update_rows(&lib.store)
        .into_iter()
        .filter(|row| row.skill_id.as_deref() == Some("a"))
        .collect();
    assert_eq!(
        details(&rows),
        [
            "git; held_overwrites — would replace 1 locally edited file(s) (local_changes); remote 111111111111",
            "git; held_overwrites — would replace 1 locally edited file(s) (local_changes); remote 222222222222",
            "git; held_merge_conflict — 1 conflict(s) to resolve; remote 222222222222",
            "git; applied",
            "git; held_overwrites — would replace 1 locally edited file(s) (local_changes); remote 222222222222",
        ]
    );
}

#[test]
fn a_reimport_held_twice_over_the_same_removals_leaves_one_row() {
    let lib = library();
    add_git_skill(&lib.store, "a");
    let held = ReimportSkillResult {
        skill: cmd::managed_skill_by_id(&lib.store, "a").unwrap(),
        pending_removals: vec![PendingRemoval {
            location: "library".to_string(),
            path: "old.md".to_string(),
        }],
        removal_approval: Some("approval".to_string()),
    };

    cmd::log_reimport_outcome(&lib.store, "a", Ok(&held));
    cmd::log_reimport_outcome(&lib.store, "a", Ok(&held));

    assert_eq!(
        details(&update_rows(&lib.store)),
        ["local; held_removals — would remove 1 path(s)"]
    );
}

#[test]
fn updates_and_checks_are_high_volume_and_every_other_action_is_rare() {
    for action in ["update", "check", "merge"] {
        assert_eq!(RowKind::of(action), RowKind::HighVolume, "{action}");
    }
    for action in [
        "install",
        "remove",
        "import",
        "deploy",
        "undeploy",
        "enable",
        "disable",
        "convert_sync_mode",
        "deploy_preset",
        "undeploy_preset",
        "sync",
        "sync_merge",
        "resolve_conflict",
        "keep_local",
        "evaluate",
        "add_custom_agent",
        "enable_agent",
        "disable_agent",
    ] {
        assert_eq!(RowKind::of(action), RowKind::Rare, "{action}");
    }
    assert_eq!(HIGH_VOLUME_ROWS + RARE_ROWS, MAX_ROWS);
    assert_eq!(crate::core::audit_log::MAX_ENTRIES, MAX_ROWS);
}

/// Write `count` rows of `action` straight into the table, in one
/// transaction: writing them one by one would take minutes.
fn seed_rows(db_path: &PathBuf, action: &str, count: i64) {
    let mut conn = Connection::open(db_path).unwrap();
    let tx = conn.transaction().unwrap();
    for n in 0..count {
        tx.execute(
            "INSERT INTO audit_log (ts, action, skill_id, skill_name, tool, success, detail)
             VALUES (?1, ?2, 'seeded', 'seeded', NULL, 1, ?3)",
            params![n, action, format!("seeded {n}")],
        )
        .unwrap();
    }
    tx.commit().unwrap();
}

fn count_rows(store: &SkillStore, action: &str) -> usize {
    store
        .list_audit(None)
        .unwrap()
        .iter()
        .filter(|row| row.action == action)
        .count()
}

#[test]
fn update_rows_beyond_their_limit_leave_an_older_install_in_place() {
    let lib = library();
    lib.store
        .log_audit(AuditDraft::new("install").skill("old", "old").ok());
    // As many as the whole table holds: one cap shared by every kind would
    // drop the install on the next write.
    seed_rows(&lib.db_path, "update", MAX_ROWS);

    for n in 0..5 {
        lib.store.log_audit(
            AuditDraft::new("update")
                .skill("busy", "busy")
                .detail(format!("{n}"))
                .ok(),
        );
    }

    let rows = lib.store.list_audit(None).unwrap();
    let install = rows.iter().find(|row| row.action == "install");
    assert_eq!(install.and_then(|row| row.skill_id.as_deref()), Some("old"));
    assert_eq!(count_rows(&lib.store, "update") as i64, HIGH_VOLUME_ROWS);
    // The oldest update rows went, the newest stayed.
    assert_eq!(rows[0].detail.as_deref(), Some("4"));
    assert!(!rows
        .iter()
        .any(|row| row.detail.as_deref() == Some("seeded 0")));
}

#[test]
fn rare_rows_beyond_their_limit_leave_update_rows_in_place_and_the_table_bounded() {
    let lib = library();
    seed_rows(&lib.db_path, "update", HIGH_VOLUME_ROWS);
    seed_rows(&lib.db_path, "deploy", RARE_ROWS);

    lib.store
        .log_audit(AuditDraft::new("remove").skill("gone", "gone").ok());
    lib.store
        .log_audit(AuditDraft::new("update").skill("busy", "busy").ok());

    assert_eq!(count_rows(&lib.store, "update") as i64, HIGH_VOLUME_ROWS);
    assert_eq!(count_rows(&lib.store, "remove"), 1);
    assert_eq!(count_rows(&lib.store, "deploy") as i64, RARE_ROWS - 1);
    assert_eq!(lib.store.list_audit(None).unwrap().len() as i64, MAX_ROWS);
}

/// No migration: the table keeps the columns it was created with.
#[test]
fn the_audit_table_keeps_its_columns() {
    let lib = library();
    let conn = Connection::open(&lib.db_path).unwrap();
    let mut stmt = conn
        .prepare("SELECT name FROM pragma_table_info('audit_log')")
        .unwrap();
    let columns: Vec<String> = stmt
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(
        columns,
        [
            "id",
            "ts",
            "action",
            "skill_id",
            "skill_name",
            "tool",
            "success",
            "detail"
        ]
    );
}
