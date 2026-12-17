//! The audit log's policy (sm-2eo.2), through the writers every update
//! caller uses: the app's update and batch commands and `skills update`.

use super::*;
use crate::commands::skills::{self as cmd, AttemptedSource, PendingRemoval};
use crate::core::audit_log::AuditEntry;
use crate::core::baseline::{OverwriteReason, PendingOverwrite};
use crate::core::error::AppError;
use crate::core::merge::apply::UpdatedSkill;
use crate::core::merge::MergeSummary;
use crate::core::skill_store::{SkillRecord, SkillStore};
use crate::core::skill_update_merge::{ConflictKind, MergeConflict, MergeReport};
use crate::core::{central_repo, installer, pinning};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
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
    let record = git_record(id);
    fs::create_dir_all(&record.central_path).unwrap();
    let skill_md = format!("---\nname: {id}\n---\n");
    fs::write(
        PathBuf::from(&record.central_path).join("SKILL.md"),
        skill_md,
    )
    .unwrap();
    store.upsert_skill(&record).unwrap();
    record
}

/// The record of a git skill installed at [`REV1`], with its library folder
/// under the scratch library.
fn git_record(id: &str) -> SkillRecord {
    let folder = central_repo::skills_dir().join(id);
    SkillRecord {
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
        central_path: folder.to_string_lossy().to_string(),
        content_hash: None,
        enabled: true,
        created_at: 1,
        updated_at: 1,
        status: "ok".to_string(),
        update_status: "update_available".to_string(),
        last_checked_at: None,
        last_check_error: None,
    }
}

/// Upstream moved on to `revision`, as an update records before it holds.
fn upstream_at(store: &SkillStore, id: &str, revision: &str) {
    store
        .update_skill_check_state(id, Some(revision), "update_available", None)
        .unwrap();
}

/// What an update of `id` returns when it changed nothing and holds nothing,
/// having decided against the source and remote revision on record.
fn unchanged(store: &SkillStore, id: &str) -> UpdateSkillResult {
    let skill = cmd::managed_skill_by_id(store, id).unwrap();
    let attempted = AttemptedSource {
        source_ref: skill.source_ref.clone(),
        revision: skill.remote_revision.clone(),
        ..AttemptedSource::default()
    };
    UpdateSkillResult {
        skill,
        content_changed: false,
        pending_removals: Vec::new(),
        removal_approval: None,
        pending_overwrites: Vec::new(),
        overwrite_reason: None,
        merge: None,
        attempted,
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
    cmd::log_update_outcome(&lib.store, "a", "git", Ok(&held), None);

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
    cmd::log_update_outcome(&lib.store, "a", "git", Ok(&held), None);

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
    cmd::log_update_outcome(&lib.store, "a", "git", Ok(&held), None);

    assert_eq!(
        details(&update_rows(&lib.store)),
        ["git; held_removals — would remove 1 path(s) and would replace 1 locally edited file(s) (local_changes); remote 111111111111"]
    );
}

#[test]
fn an_update_that_changes_and_holds_nothing_writes_no_row() {
    let lib = library();
    let record = add_git_skill(&lib.store, "a");

    cmd::log_update_outcome(
        &lib.store,
        "a",
        "git",
        Ok(&unchanged(&lib.store, "a")),
        None,
    );
    // A merge that carried the same local edits again merged nothing.
    let carried = UpdateSkillResult {
        merge: Some(MergeReport {
            kept_local: vec!["SKILL.md".to_string()],
            conflicts: Vec::new(),
            ..held_merge(&lib.store, "a", &[]).merge.unwrap()
        }),
        ..unchanged(&lib.store, "a")
    };
    cmd::log_update_outcome(&lib.store, "a", "git", Ok(&carried), None);
    // A pin refused it: skipped, as the owner asked, not failed.
    pinning::pin(&lib.store, "a", None).unwrap();
    let refused = pinning::refuse_update_if_pinned(&record).unwrap_err();
    cmd::log_update_outcome(&lib.store, "a", "git", Err(&refused), None);

    let rows = update_rows(&lib.store);
    assert!(rows.is_empty(), "{rows:?}");

    cmd::log_update_outcome(&lib.store, "a", "git", Ok(&applied(&lib.store, "a")), None);
    assert_eq!(details(&update_rows(&lib.store)), ["git; applied"]);
}

#[test]
fn the_same_hold_attempted_twice_at_one_remote_revision_leaves_one_row() {
    let lib = library();
    add_git_skill(&lib.store, "a");
    add_git_skill(&lib.store, "b");
    let hold_a = |files: &[&str]| {
        let held = held_over_local_edits(&lib.store, "a", files);
        cmd::log_update_outcome(&lib.store, "a", "git", Ok(&held), None);
    };

    hold_a(&["notes.md"]);
    // Another skill's row in between does not end a's hold.
    let held_b = held_over_local_edits(&lib.store, "b", &["notes.md"]);
    cmd::log_update_outcome(&lib.store, "b", "git", Ok(&held_b), None);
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
    cmd::log_update_outcome(&lib.store, "a", "git", Ok(&merge), None);
    cmd::log_update_outcome(&lib.store, "a", "git", Ok(&merge), None);
    cmd::log_update_outcome(&lib.store, "a", "git", Ok(&applied(&lib.store, "a")), None);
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
        content_changed: false,
        pending_removals: vec![PendingRemoval {
            location: "library".to_string(),
            path: "old.md".to_string(),
        }],
        removal_approval: Some("approval".to_string()),
        attempted: AttemptedSource {
            source_ref: Some("/somewhere/a".to_string()),
            ..AttemptedSource::default()
        },
    };

    cmd::log_reimport_outcome(&lib.store, "a", Ok(&held), None);
    cmd::log_reimport_outcome(&lib.store, "a", Ok(&held), None);

    assert_eq!(
        details(&update_rows(&lib.store)),
        ["local; held_removals — would remove 1 path(s)"]
    );
}

#[test]
fn updates_and_checks_are_high_volume_and_every_other_action_is_rare() {
    for action in ["update", "check", "merge"] {
        assert!(HIGH_VOLUME_ACTIONS.contains(&action), "{action}");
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
        assert!(!HIGH_VOLUME_ACTIONS.contains(&action), "{action}");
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

// ── round 1 review (sm-2eo.2) ──

/// Hold `id` over one local edit, as an update reports it.
fn hold_over_one_edit(store: &SkillStore, id: &str) {
    let held = held_over_local_edits(store, id, &["notes.md"]);
    cmd::log_update_outcome(store, id, "git", Ok(&held), None);
}

#[test]
fn a_skill_removed_and_installed_again_under_its_id_logs_its_next_hold() {
    let lib = library();
    add_git_skill(&lib.store, "a");
    hold_over_one_edit(&lib.store, "a");

    cmd::delete_managed_skills_by_ids(&lib.store, &["a".to_string()]).unwrap();
    add_git_skill(&lib.store, "a");
    hold_over_one_edit(&lib.store, "a");

    assert_eq!(
        update_rows(&lib.store).len(),
        2,
        "{:?}",
        update_rows(&lib.store)
    );
}

#[test]
fn a_hold_after_a_pin_is_lifted_is_logged_again() {
    let lib = library();
    add_git_skill(&lib.store, "a");
    hold_over_one_edit(&lib.store, "a");

    crate::commands::pinning::pin_skill_internal(&lib.store, "a", None).unwrap();
    crate::commands::pinning::unpin_skill_internal(&lib.store, "a").unwrap();
    hold_over_one_edit(&lib.store, "a");

    assert_eq!(
        update_rows(&lib.store).len(),
        2,
        "{:?}",
        update_rows(&lib.store)
    );
}

/// The app and the CLI each hold their own connection to one database.
#[test]
fn two_connections_writing_the_same_hold_at_once_leave_one_row() {
    let lib = library();
    let cli = SkillStore::new(&lib.db_path).unwrap();
    let ids: Vec<String> = (0..40).map(|n| format!("race-{n}")).collect();
    for id in &ids {
        add_git_skill(&lib.store, id);
    }

    for id in &ids {
        let held = held_over_local_edits(&lib.store, id, &["notes.md"]);
        let start = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            for store in [&lib.store, &cli] {
                let (held, start) = (&held, &start);
                scope.spawn(move || {
                    start.wait();
                    cmd::log_update_outcome(store, id, "git", Ok(held), None);
                });
            }
        });
    }

    let rows = update_rows(&lib.store);
    for id in &ids {
        let written = rows
            .iter()
            .filter(|row| row.skill_id.as_deref() == Some(id.as_str()))
            .count();
        assert_eq!(written, 1, "{id}");
    }
}

#[test]
fn an_unreachable_source_row_keeps_its_state_beside_the_error() {
    let lib = library();
    add_git_skill(&lib.store, "a");
    lib.store
        .update_skill_check_state("a", Some(REV1), "source_unreachable", Some("fatal: 403"))
        .unwrap();

    cmd::log_update_outcome(
        &lib.store,
        "a",
        "git",
        Ok(&unchanged(&lib.store, "a")),
        None,
    );

    let rows = update_rows(&lib.store);
    assert_eq!(details(&rows), ["git; source_unreachable; fatal: 403"]);
    assert!(!rows[0].success);
}

/// A table written before the two kinds were kept apart may hold nothing
/// but installs: the first write of any kind brings it within bounds.
#[test]
fn a_legacy_table_full_of_installs_is_bounded_by_the_first_update_row() {
    let lib = library();
    seed_rows(&lib.db_path, "install", MAX_ROWS);

    lib.store
        .log_audit(AuditDraft::new("update").skill("busy", "busy").ok());

    assert_eq!(count_rows(&lib.store, "install") as i64, RARE_ROWS);
    assert!(lib.store.list_audit(None).unwrap().len() as i64 <= MAX_ROWS);
}

/// A local skill installed from its own source folder, which is returned.
fn add_local_skill(lib: &Library, id: &str) -> PathBuf {
    let source = lib._tmp.path().join("sources").join(id);
    fs::create_dir_all(&source).unwrap();
    fs::write(
        source.join("SKILL.md"),
        format!("---\nname: {id}\n---\nBody\n"),
    )
    .unwrap();
    let folder = central_repo::skills_dir().join(id);
    let installed =
        installer::install_from_local_to_destination(&source, Some(id), &folder).unwrap();
    lib.store
        .upsert_skill(&SkillRecord {
            source_type: "local".to_string(),
            source_ref: Some(source.to_string_lossy().to_string()),
            source_ref_resolved: None,
            source_revision: None,
            remote_revision: None,
            central_path: folder.to_string_lossy().to_string(),
            content_hash: Some(installed.content_hash),
            update_status: "local_only".to_string(),
            ..git_record(id)
        })
        .unwrap();
    source
}

#[test]
fn refreshing_an_unchanged_local_skill_reports_unchanged_and_writes_no_row() {
    let lib = library();
    let source = add_local_skill(&lib, "mine");

    for _ in 0..2 {
        let batch =
            cmd::batch_update_skills_internal(&lib.store, vec!["mine".to_string()]).unwrap();
        assert_eq!((batch.refreshed, batch.unchanged), (0, 1));
    }
    let again = cmd::reimport_local_skill_internal(&lib.store, "mine", None).unwrap();
    assert_eq!(
        UpdateOutcome::from_reimport(&again),
        UpdateOutcome::Unchanged
    );
    let rows = update_rows(&lib.store);
    assert!(rows.is_empty(), "{rows:?}");

    fs::write(source.join("notes.md"), "new\n").unwrap();
    let batch = cmd::batch_update_skills_internal(&lib.store, vec!["mine".to_string()]).unwrap();
    assert_eq!((batch.refreshed, batch.unchanged), (1, 0));
    assert_eq!(details(&update_rows(&lib.store)), ["local; applied"]);
}

// ── round 2 review (sm-2eo.2) ──

/// The reindex keeps a savepoint open on the store's one connection, which
/// other threads share while it runs.
#[test]
fn an_audit_row_logged_while_a_reindex_transaction_is_open_is_kept() {
    let lib = library();
    add_git_skill(&lib.store, "a");

    let reindex = crate::core::reindex_guard::ReindexTransaction::begin(&lib.store).unwrap();
    let logged = lib
        .store
        .try_log_audit(AuditDraft::new("deploy").skill("a", "a").ok());
    reindex.commit().unwrap();

    assert!(logged.is_ok(), "{logged:?}");
    assert_eq!(count_rows(&lib.store, "deploy"), 1);
}

/// A reindex or a sync deletes rows directly, writing no "remove" row.
#[test]
fn a_skill_row_a_reindex_deleted_logs_its_next_hold_when_it_comes_back() {
    let lib = library();
    add_git_skill(&lib.store, "a");
    hold_over_one_edit(&lib.store, "a");

    let reindex = crate::core::reindex_guard::ReindexTransaction::begin(&lib.store).unwrap();
    lib.store.delete_skill("a").unwrap();
    reindex.commit().unwrap();
    add_git_skill(&lib.store, "a");
    hold_over_one_edit(&lib.store, "a");

    let rows = update_rows(&lib.store);
    assert_eq!(rows.len(), 2, "{rows:?}");
}

#[test]
fn unpinning_a_skill_that_was_not_pinned_leaves_its_hold_as_one() {
    let lib = library();
    add_git_skill(&lib.store, "a");
    hold_over_one_edit(&lib.store, "a");

    crate::commands::pinning::unpin_skill_internal(&lib.store, "a").unwrap();
    hold_over_one_edit(&lib.store, "a");

    let rows = update_rows(&lib.store);
    assert_eq!(rows.len(), 1, "{rows:?}");
}

#[test]
fn a_resolved_library_conflict_ends_the_hold_of_its_skill_only() {
    let lib = library();
    add_git_skill(&lib.store, "a");
    add_git_skill(&lib.store, "b");
    hold_over_one_edit(&lib.store, "a");
    hold_over_one_edit(&lib.store, "b");

    lib.store.log_audit(
        AuditDraft::new("resolve_conflict")
            .skill("a", "a")
            .detail("action=KeepLocal")
            .ok(),
    );
    hold_over_one_edit(&lib.store, "a");
    hold_over_one_edit(&lib.store, "b");

    let rows = update_rows(&lib.store);
    let written = |id: &str| {
        rows.iter()
            .filter(|row| row.skill_id.as_deref() == Some(id))
            .count()
    };
    assert_eq!((written("a"), written("b")), (2, 1), "{rows:?}");
}

/// What a pull reports that took `updated` from the remote, as the object
/// merge does.
fn pulled(updated: &[&str]) -> MergeSummary {
    MergeSummary {
        engine: "object".to_string(),
        updated: updated
            .iter()
            .map(|id| UpdatedSkill {
                skill_id: id.to_string(),
                path: id.to_string(),
                from_device: "laptop".to_string(),
            })
            .collect(),
        ..MergeSummary::default()
    }
}

/// How many of `rows` are about `id`.
fn rows_of(rows: &[AuditEntry], id: &str) -> usize {
    rows.iter()
        .filter(|row| row.skill_id.as_deref() == Some(id))
        .count()
}

#[test]
fn a_library_sync_that_changed_no_skill_leaves_every_hold_as_one() {
    let lib = library();
    add_git_skill(&lib.store, "a");
    hold_over_one_edit(&lib.store, "a");

    let before = HeldBeforePull::snapshot(&lib.store);
    before.end_holds_it_changed(&lib.store, Some(&pulled(&[])));
    hold_over_one_edit(&lib.store, "a");

    assert_eq!(update_rows(&lib.store).len(), 1);
}

#[test]
fn a_library_sync_ends_the_holds_of_the_skills_it_changed_only() {
    let lib = library();
    add_git_skill(&lib.store, "a");
    add_git_skill(&lib.store, "b");
    hold_over_one_edit(&lib.store, "a");
    hold_over_one_edit(&lib.store, "b");

    let before = HeldBeforePull::snapshot(&lib.store);
    before.end_holds_it_changed(&lib.store, Some(&pulled(&["b"])));
    hold_over_one_edit(&lib.store, "a");
    hold_over_one_edit(&lib.store, "b");

    let rows = update_rows(&lib.store);
    assert_eq!(
        (rows_of(&rows, "a"), rows_of(&rows, "b")),
        (1, 2),
        "{rows:?}"
    );
}

/// A line-level merge names no skills; the library folders show which ones
/// it changed: the files of `b`, and `c`, gone. The hash the database keeps
/// is no witness: the reindex after a pull that changed nothing can still
/// record a hash `a`'s folder had before (sm-2eo.2, round 4).
#[test]
fn a_line_level_sync_ends_the_holds_of_the_skills_whose_folders_it_changed() {
    let lib = library();
    for id in ["a", "b", "c"] {
        add_git_skill(&lib.store, id);
        hold_over_one_edit(&lib.store, id);
    }

    let before = HeldBeforePull::snapshot(&lib.store);
    fs::write(
        central_repo::skills_dir().join("b").join("SKILL.md"),
        "pulled\n",
    )
    .unwrap();
    fs::remove_dir_all(central_repo::skills_dir().join("c")).unwrap();
    lib.store
        .upsert_skill(&SkillRecord {
            content_hash: Some("reindexed".to_string()),
            ..git_record("a")
        })
        .unwrap();
    let line_level = MergeSummary {
        engine: "system".to_string(),
        ..MergeSummary::default()
    };
    before.end_holds_it_changed(&lib.store, Some(&line_level));

    assert!(held(&lib, "a").is_some());
    assert_eq!((held(&lib, "b"), held(&lib, "c")), (None, None));
}

const SECRET_URL: &str = "https://user:super-secret-token@example.com/repo.git?token=query-secret";

/// Every settings key and value, and every audit row's text.
fn stored_text(lib: &Library) -> Vec<String> {
    let conn = Connection::open(&lib.db_path).unwrap();
    let mut text = Vec::new();
    for sql in [
        "SELECT key || ' ' || value FROM settings",
        "SELECT action || ' ' || coalesce(skill_name, '') || ' ' || coalesce(detail, '') FROM audit_log",
    ] {
        let mut stmt = conn.prepare(sql).unwrap();
        let rows = stmt.query_map([], |row| row.get::<_, String>(0)).unwrap();
        text.extend(rows.map(Result::unwrap));
    }
    text
}

#[test]
fn a_source_url_with_a_token_stays_out_of_the_settings_and_the_log() {
    let lib = library();
    add_git_skill(&lib.store, "a");
    lib.store
        .upsert_skill(&SkillRecord {
            source_ref: Some(SECRET_URL.to_string()),
            source_ref_resolved: Some(SECRET_URL.to_string()),
            ..git_record("a")
        })
        .unwrap();

    let no_secret_stored = || {
        for text in stored_text(&lib) {
            assert!(!text.contains("super-secret-token"), "{text}");
            assert!(!text.contains("query-secret"), "{text}");
        }
    };
    // The hold the skill is in, while it is in it.
    hold_over_one_edit(&lib.store, "a");
    no_secret_stored();
    // A row whose error names the source.
    lib.store
        .update_skill_check_state(
            "a",
            Some(REV1),
            "source_unreachable",
            Some(&format!("fatal: unable to access '{SECRET_URL}/': 403")),
        )
        .unwrap();
    let unreachable = update_entry("git", &unchanged(&lib.store, "a")).unwrap();
    lib.store.log_audit(unreachable);
    no_secret_stored();

    assert_eq!(update_rows(&lib.store).len(), 2);
}

fn set_read_only(path: &std::path::Path, read_only: bool) {
    let mut permissions = fs::metadata(path).unwrap().permissions();
    permissions.set_readonly(read_only);
    fs::set_permissions(path, permissions).unwrap();
}

/// The installer copies a file's permissions with it, so a change to them
/// alone is a change to the skill.
#[test]
fn refreshing_a_local_skill_whose_only_change_is_its_read_only_flag_applies_it() {
    let lib = library();
    let source = add_local_skill(&lib, "mine");
    let source_file = source.join("SKILL.md");
    let library_file = central_repo::skills_dir().join("mine").join("SKILL.md");

    set_read_only(&source_file, true);
    let refreshed = cmd::reimport_local_skill_internal(&lib.store, "mine", None);
    let library_read_only = fs::metadata(&library_file)
        .unwrap()
        .permissions()
        .readonly();
    // Writable again before anything can fail, so the scratch folder goes.
    set_read_only(&source_file, false);
    set_read_only(&library_file, false);

    assert!(refreshed.unwrap().content_changed);
    assert!(library_read_only);
    assert_eq!(details(&update_rows(&lib.store)), ["local; applied"]);
}

#[cfg(unix)]
#[test]
fn refreshing_a_local_skill_whose_only_change_is_its_execute_bit_applies_it() {
    use std::os::unix::fs::PermissionsExt;
    let lib = library();
    let source = add_local_skill(&lib, "mine");
    let script = source.join("run.sh");
    fs::write(&script, "#!/bin/sh\necho hi\n").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o644)).unwrap();
    cmd::reimport_local_skill_internal(&lib.store, "mine", None).unwrap();

    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    let refreshed = cmd::reimport_local_skill_internal(&lib.store, "mine", None).unwrap();

    assert!(refreshed.content_changed);
    let installed = central_repo::skills_dir().join("mine").join("run.sh");
    let mode = fs::metadata(installed).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o755);
    assert_eq!(
        details(&update_rows(&lib.store)),
        ["local; applied", "local; applied"]
    );
}

/// An attempt that decides now holds `id` over one local edit, and its row
/// is written later, as `late` says when.
fn hold_decided_at(store: &SkillStore, id: &str, files: &[&str], late: Option<DecidedAt>) {
    let mut held = held_over_local_edits(store, id, files);
    held.attempted.decided = late;
    cmd::log_update_outcome(store, id, "git", Ok(&held), None);
}

/// [`hold_decided_at`] for an attempt whose row follows its decision.
fn hold_decided_now(store: &SkillStore, id: &str) {
    hold_decided_at(store, id, &["notes.md"], decide(store, id));
}

/// The digest of the hold `id` is in.
fn held(lib: &Library, id: &str) -> Option<String> {
    let conn = Connection::open(&lib.db_path).unwrap();
    hold_slot(&conn, id).unwrap().hold
}

#[test]
fn a_failure_superseded_by_a_newer_hold_leaves_that_hold_as_one() {
    let lib = library();
    add_git_skill(&lib.store, "a");

    // A starts reading the source; meanwhile B decides and logs a hold.
    let a_started = decide(&lib.store, "a");
    hold_decided_now(&lib.store, "a");
    // A finds the skill answered by B, and fails last.
    let superseded = AppError::invalid_input(
        "a was removed, re-pointed, made local or updated again while its source was being read; nothing was recorded",
    );
    cmd::log_update_outcome(&lib.store, "a", "git", Err(&superseded), a_started.as_ref());
    assert!(held(&lib, "a").is_some());
    // The next attempt meets B's hold again.
    hold_decided_now(&lib.store, "a");

    let rows = update_rows(&lib.store);
    let holds = rows.iter().filter(|row| row.success).count();
    assert_eq!((rows.len(), holds), (2, 1), "{rows:?}");
}

#[test]
fn a_pin_after_an_attempt_decided_is_not_undone_by_the_row_it_writes_later() {
    let lib = library();
    add_git_skill(&lib.store, "a");
    hold_decided_now(&lib.store, "a");

    // The next attempt decides the same hold, then works off the lock while
    // the owner pins the skill.
    let late = decide(&lib.store, "a");
    crate::commands::pinning::pin_skill_internal(&lib.store, "a", None).unwrap();
    hold_decided_at(&lib.store, "a", &["notes.md"], late);

    let rows = update_rows(&lib.store);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(held(&lib, "a"), None);
}

#[test]
fn a_pin_after_an_attempt_decided_a_new_hold_keeps_its_row_but_not_its_hold() {
    let lib = library();
    add_git_skill(&lib.store, "a");

    let late = decide(&lib.store, "a");
    crate::commands::pinning::pin_skill_internal(&lib.store, "a", None).unwrap();
    hold_decided_at(&lib.store, "a", &["notes.md"], late);

    assert_eq!(update_rows(&lib.store).len(), 1);
    assert_eq!(held(&lib, "a"), None);
}

#[test]
fn an_older_attempts_hold_written_late_does_not_replace_a_newer_one() {
    let lib = library();
    add_git_skill(&lib.store, "a");

    let older = decide(&lib.store, "a");
    let newer = decide(&lib.store, "a");
    hold_decided_at(&lib.store, "a", &["notes.md", "guide.md"], newer);
    let newer_hold = held(&lib, "a");
    hold_decided_at(&lib.store, "a", &["notes.md"], older);
    assert_eq!(held(&lib, "a"), newer_hold);
    // The newer hold met again is not news; the older one was, when decided.
    hold_decided_at(
        &lib.store,
        "a",
        &["notes.md", "guide.md"],
        decide(&lib.store, "a"),
    );

    let rows = update_rows(&lib.store);
    assert_eq!(rows.len(), 2, "{rows:?}");
}

#[test]
fn an_unchanged_attempt_decided_before_a_newer_hold_does_not_end_it() {
    let lib = library();
    add_git_skill(&lib.store, "a");

    let unchanged_at = decide(&lib.store, "a");
    hold_decided_now(&lib.store, "a");
    let mut nothing = unchanged(&lib.store, "a");
    nothing.attempted.decided = unchanged_at;
    cmd::log_update_outcome(&lib.store, "a", "git", Ok(&nothing), None);
    hold_decided_now(&lib.store, "a");

    let rows = update_rows(&lib.store);
    assert_eq!(rows.len(), 1, "{rows:?}");
}

// ── round 3 review (sm-2eo.2) ──

/// The epoch that left the hold `id` is in.
fn hold_epoch(lib: &Library, id: &str) -> u64 {
    let conn = Connection::open(&lib.db_path).unwrap();
    hold_slot(&conn, id).unwrap().epoch
}

#[test]
fn a_hold_met_again_outranks_a_failure_decided_before_it() {
    let lib = library();
    add_git_skill(&lib.store, "a");
    hold_decided_now(&lib.store, "a");

    // An attempt decides; another meets the same hold again before it fails.
    let older = decide(&lib.store, "a");
    let again = decide(&lib.store, "a");
    hold_decided_at(&lib.store, "a", &["notes.md"], again.clone());
    assert_eq!(hold_epoch(&lib, "a"), again.unwrap().epoch);
    let failed = AppError::invalid_input("the network went away");
    cmd::log_update_outcome(&lib.store, "a", "git", Err(&failed), older.as_ref());
    assert!(held(&lib, "a").is_some());
    hold_decided_now(&lib.store, "a");

    let rows = update_rows(&lib.store);
    let holds = rows.iter().filter(|row| row.success).count();
    assert_eq!((rows.len(), holds), (2, 1), "{rows:?}");
}

#[test]
fn a_hold_met_again_outranks_an_unchanged_attempt_decided_before_it() {
    let lib = library();
    add_git_skill(&lib.store, "a");
    hold_decided_now(&lib.store, "a");

    let older = decide(&lib.store, "a");
    hold_decided_now(&lib.store, "a");
    let mut nothing = unchanged(&lib.store, "a");
    nothing.attempted.decided = older;
    cmd::log_update_outcome(&lib.store, "a", "git", Ok(&nothing), None);
    hold_decided_now(&lib.store, "a");

    assert_eq!(update_rows(&lib.store).len(), 1);
}

/// Where rows wait that cannot be written yet.
fn journal_file(lib: &Library) -> PathBuf {
    lib.db_path.with_file_name("pending-audit-events.json")
}

/// How many decided rows the library keeps for their attempts.
fn intents(lib: &Library) -> usize {
    let conn = Connection::open(&lib.db_path).unwrap();
    conn.query_row(
        "SELECT COUNT(*) FROM settings WHERE key LIKE 'audit_pending:%'",
        [],
        |row| row.get::<_, i64>(0),
    )
    .unwrap() as usize
}

/// The reindex keeps a savepoint open on the store's one connection, which
/// other threads share; a row logged meanwhile is no part of it.
#[test]
fn an_audit_row_logged_while_a_reindex_transaction_rolls_back_is_kept() {
    let lib = library();
    add_git_skill(&lib.store, "a");

    let reindex = crate::core::reindex_guard::ReindexTransaction::begin(&lib.store).unwrap();
    let logged = lib
        .store
        .try_log_audit(AuditDraft::new("deploy").skill("a", "a").ok());
    assert_eq!(count_rows(&lib.store, "deploy"), 0);
    assert!(journal_file(&lib).exists());
    drop(reindex);

    assert!(logged.is_ok(), "{logged:?}");
    assert_eq!(count_rows(&lib.store, "deploy"), 1);
    assert!(!journal_file(&lib).exists());
}

#[test]
fn a_row_waiting_in_the_journal_is_free_of_credentials() {
    let lib = library();

    let reindex = crate::core::reindex_guard::ReindexTransaction::begin(&lib.store).unwrap();
    lib.store.log_audit(
        AuditDraft::new("backup").fail(format!("fatal: unable to access '{SECRET_URL}/': 403")),
    );
    let journaled = fs::read_to_string(journal_file(&lib)).unwrap();
    reindex.commit().unwrap();

    assert!(!journaled.contains("super-secret-token"), "{journaled}");
    assert!(!journaled.contains("query-secret"), "{journaled}");
    assert_eq!(count_rows(&lib.store, "backup"), 1);
}

/// The app committed the row of `stopped`, with its mark, and stopped before
/// taking the entry out of the journal. A flush that stops at an entry it
/// cannot write leaves that mark in place, so the row is not written twice.
#[test]
fn a_row_committed_before_the_app_stopped_is_written_once() {
    let lib = library();
    let conn = Connection::open(&lib.db_path).unwrap();
    conn.execute_batch(
        "INSERT INTO audit_log (ts, action, success) VALUES (1, 'stopped', 1);
         INSERT INTO settings (key, value) VALUES ('audit_event_written:stopped', '1');
         CREATE TRIGGER refuse_blocked BEFORE INSERT ON audit_log
         WHEN NEW.action = 'blocked' BEGIN SELECT RAISE(ABORT, 'not now'); END;",
    )
    .unwrap();
    let entry =
        |id: &str, ts: i64| serde_json::json!({ "id": id, "ts": ts, "draft": { "action": id } });
    let journal = serde_json::json!({
        "entries": [entry("first", 2), entry("blocked", 3), entry("stopped", 1)],
    });
    fs::write(journal_file(&lib), journal.to_string()).unwrap();

    assert_eq!(count_rows(&lib.store, "first"), 1);
    conn.execute_batch("DROP TRIGGER refuse_blocked;").unwrap();

    assert_eq!(count_rows(&lib.store, "blocked"), 1);
    assert_eq!(count_rows(&lib.store, "stopped"), 1);
    assert!(!journal_file(&lib).exists());
}

/// What an attempt that holds `id` over one local edit decided under the
/// repo lock, with its row reserved then, before it refines the reason off
/// it.
fn decided_hold(store: &SkillStore, id: &str, reason: OverwriteReason) -> UpdateSkillResult {
    let mut held = held_over_local_edits(store, id, &["notes.md"]);
    held.overwrite_reason = Some(reason);
    held.attempted.decided = Some(reserve(store, id, update_entry("git", &held), None).unwrap());
    held
}

#[test]
fn an_update_decided_before_the_app_stopped_logs_its_row_when_the_library_next_opens() {
    let lib = library();
    add_git_skill(&lib.store, "a");
    {
        let app = SkillStore::new(&lib.db_path).unwrap();
        decided_hold(&app, "a", OverwriteReason::LocalChanges);
        // While the app may still log the attempt, nobody else writes its row.
        assert!(update_rows(&lib.store).is_empty());
        // The app stops here, before it logs the attempt's outcome.
    }

    let reopened = SkillStore::new(&lib.db_path).unwrap();
    assert_eq!(
        details(&update_rows(&reopened)),
        ["git; held_overwrites — would replace 1 locally edited file(s) (local_changes); remote 111111111111"]
    );
    drop(reopened);
    // Written once, and the hold it logged is the skill's.
    let again = SkillStore::new(&lib.db_path).unwrap();
    hold_over_one_edit(&again, "a");
    assert_eq!(update_rows(&again).len(), 1);
    assert_eq!(intents(&lib), 0);
}

#[test]
fn an_update_logs_its_decided_row_once_with_the_reason_refined_off_the_lock() {
    let lib = library();
    add_git_skill(&lib.store, "a");
    let mut held = decided_hold(&lib.store, "a", OverwriteReason::BaselineNotBackfilled);

    // The log is written and read meanwhile, here and by another process.
    lib.store.log_audit(AuditDraft::new("deploy").ok());
    let other = SkillStore::new(&lib.db_path).unwrap();
    assert!(update_rows(&other).is_empty());
    // Off the lock, the attempt finds the baseline's revision gone upstream.
    held.overwrite_reason = Some(OverwriteReason::BaselineUnrecoverable);
    cmd::log_update_outcome(&lib.store, "a", "git", Ok(&held), None);

    let rows = update_rows(&other);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert!(
        details(&rows)[0].contains("(baseline_unrecoverable)"),
        "{rows:?}"
    );
    drop(other);
    assert_eq!(
        update_rows(&SkillStore::new(&lib.db_path).unwrap()).len(),
        1
    );
    assert_eq!(intents(&lib), 0);
}

/// The database refuses rows of `action` until the trigger is dropped.
fn refuse_rows(lib: &Library, action: &str) -> Connection {
    let conn = Connection::open(&lib.db_path).unwrap();
    conn.execute_batch(&format!(
        "CREATE TRIGGER refuse_rows BEFORE INSERT ON audit_log
         WHEN NEW.action = '{action}' BEGIN SELECT RAISE(ABORT, 'refused'); END;"
    ))
    .unwrap();
    conn
}

/// A caller that acts only once its row is recorded, as the startup
/// conversion does, is told when the row cannot be written, and the row is
/// not written later behind its back.
#[test]
fn a_row_the_database_refuses_is_reported_and_not_written_later() {
    let lib = library();

    let refusing = refuse_rows(&lib, "deploy");
    let logged = lib.store.try_log_audit(AuditDraft::new("deploy").ok());
    refusing.execute_batch("DROP TRIGGER refuse_rows;").unwrap();

    assert!(logged.is_err());
    assert_eq!(count_rows(&lib.store, "deploy"), 0);
    assert!(!journal_file(&lib).exists());
}

/// An update whose final row cannot be written keeps the row it decided
/// under the repo lock, written once the app that decided it is closed.
#[test]
fn an_update_whose_final_row_is_refused_keeps_the_row_it_decided() {
    let lib = library();
    add_git_skill(&lib.store, "a");
    {
        let app = SkillStore::new(&lib.db_path).unwrap();
        let held = decided_hold(&app, "a", OverwriteReason::LocalChanges);
        let refusing = refuse_rows(&lib, "update");
        cmd::log_update_outcome(&app, "a", "git", Ok(&held), None);
        refusing.execute_batch("DROP TRIGGER refuse_rows;").unwrap();
        assert!(update_rows(&lib.store).is_empty());
    }

    let rows = update_rows(&lib.store);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert!(details(&rows)[0].contains("(local_changes)"), "{rows:?}");
    assert_eq!(intents(&lib), 0);
}

/// Pinning and unpinning end the hold themselves, before they return, so
/// nothing their callers do afterwards can end a hold an update takes once
/// the pin is lifted.
#[test]
fn pinning_and_unpinning_end_the_hold_before_they_return() {
    let lib = library();
    add_git_skill(&lib.store, "a");
    hold_over_one_edit(&lib.store, "a");

    pinning::pin(&lib.store, "a", None).unwrap();
    assert_eq!(held(&lib, "a"), None);
    pinning::unpin(&lib.store, "a").unwrap();
    // An update holds the skill as soon as it is unpinned; the hold stands.
    hold_over_one_edit(&lib.store, "a");
    assert!(held(&lib, "a").is_some());
    hold_over_one_edit(&lib.store, "a");

    assert_eq!(update_rows(&lib.store).len(), 2);
}

#[test]
fn an_scp_like_source_keeps_its_query_and_fragment_out_of_the_log() {
    let lib = library();
    lib.store.log_audit(AuditDraft::new("backup").fail(
        "push to git@github.com:owner/repo.git?token=relative-secret failed; \
         so did git@host.example:/srv/repo.git?token=absolute-secret and \
         git@host.example:/srv/repo.git#fragment-secret",
    ));

    let detail = lib.store.list_audit(None).unwrap()[0]
        .detail
        .clone()
        .unwrap();
    for kept_out in [
        "relative-secret",
        "absolute-secret",
        "fragment-secret",
        "git@",
    ] {
        assert!(!detail.contains(kept_out), "{detail}");
    }
    assert!(
        detail.contains("github.com:owner/repo.git failed"),
        "{detail}"
    );
    assert!(
        detail.contains("host.example:/srv/repo.git and"),
        "{detail}"
    );
}

// ── round 4 review (sm-2eo.2) ──

/// The claim files in the library's state folder, by name.
fn claim_files(lib: &Library) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(lib.store.state_dir())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("pending-audit-events.") && name.ends_with(".owner"))
        .collect();
    names.sort();
    names
}

fn claim_file(owner: &str) -> String {
    format!("pending-audit-events.{owner}.owner")
}

/// What an app killed while it claimed `owner` leaves: the claim file,
/// which nobody holds any more.
fn leave_claim_behind(lib: &Library, owner: &str) {
    fs::write(lib.store.state_dir().join(claim_file(owner)), "").unwrap();
}

/// The database refuses the intents of update attempts until the trigger is
/// dropped.
fn refuse_intents(lib: &Library) -> Connection {
    let conn = Connection::open(&lib.db_path).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER refuse_intents BEFORE INSERT ON settings
         WHEN NEW.key LIKE 'audit_pending:%' BEGIN SELECT RAISE(ABORT, 'refused'); END;",
    )
    .unwrap();
    conn
}

/// What an update that replaces the folder of `skill` with `content_hash`
/// says it puts there.
fn lands(skill: &SkillRecord, content_hash: &str) -> AppliedUpdate {
    AppliedUpdate {
        skill_dir: skill.central_path.clone(),
        content_hash: content_hash.to_string(),
    }
}

/// An update of `id` decides under the lock to replace its folder with one
/// whose content hash is `content_hash`, in a store that stops right after.
fn decided_to_apply(lib: &Library, skill: &SkillRecord, content_hash: &str) {
    let app = SkillStore::new(&lib.db_path).unwrap();
    let row = update_entry("git", &applied(&app, &skill.id));
    reserve(&app, &skill.id, row, Some(lands(skill, content_hash))).unwrap();
    assert_eq!(intents(lib), 1);
}

#[test]
fn an_update_the_app_stopped_before_its_files_landed_logs_nothing_when_the_library_next_opens() {
    let lib = library();
    let skill = add_git_skill(&lib.store, "a");
    decided_to_apply(&lib, &skill, "the hash of a folder never swapped in");

    let reopened = SkillStore::new(&lib.db_path).unwrap();
    assert!(update_rows(&reopened).is_empty());
    assert_eq!(intents(&lib), 0);
}

#[test]
fn an_update_the_app_stopped_after_its_files_landed_logs_its_row_once_when_the_library_next_opens()
{
    let lib = library();
    let skill = add_git_skill(&lib.store, "a");
    // The folder was swapped in; the database does not record it yet.
    let landed = crate::core::content_hash::hash_directory(Path::new(&skill.central_path)).unwrap();
    decided_to_apply(&lib, &skill, &landed);

    let reopened = SkillStore::new(&lib.db_path).unwrap();
    assert_eq!(details(&update_rows(&reopened)), ["git; applied"]);
    drop(reopened);
    let again = SkillStore::new(&lib.db_path).unwrap();
    assert_eq!(update_rows(&again).len(), 1);
    assert_eq!(intents(&lib), 0);
}

/// A repository on a local port nothing listens on, so the connection is
/// refused. Port 1 is outside the ephemeral range: no other test's server can
/// take it, as one could a port bound and released (sm-7rw). Each call names
/// another repository.
fn closed_port_url() -> String {
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    let call = CALLS.fetch_add(1, Ordering::Relaxed);
    format!("http://127.0.0.1:1/unreachable-{call}/skills.git")
}

/// A git skill from the repository at `url`.
fn add_git_skill_from(lib: &Library, id: &str, url: &str) {
    add_git_skill(&lib.store, id);
    lib.store
        .upsert_skill(&SkillRecord {
            source_ref: Some(url.to_string()),
            source_ref_resolved: Some(url.to_string()),
            ..git_record(id)
        })
        .unwrap();
}

/// A git skill whose repository does not answer: an update finds it
/// unreachable.
fn add_unreachable_skill(lib: &Library, id: &str) {
    add_git_skill_from(lib, id, &closed_port_url());
}

fn update_now(store: &SkillStore, id: &str) -> Result<UpdateSkillResult, AppError> {
    let never = crate::core::skill_update_merge::MergeMode::Never;
    cmd::update_git_skill_with(store, id, None, None, None, never)
}

/// An update keeps the row it decided before it records its outcome: one
/// whose row cannot be kept records nothing.
#[test]
fn an_update_whose_row_cannot_be_kept_stops_before_it_records_its_outcome() {
    let lib = library();
    add_unreachable_skill(&lib, "a");

    let refusing = refuse_intents(&lib);
    let refused = update_now(&lib.store, "a");
    refusing
        .execute_batch("DROP TRIGGER refuse_intents;")
        .unwrap();

    assert!(refused.is_err(), "{refused:?}");
    let skill = lib.store.get_skill_by_id("a").unwrap().unwrap();
    assert_eq!(
        (skill.update_status.as_str(), skill.last_check_error),
        ("update_available", None)
    );
    assert_eq!(intents(&lib), 0);
    // Once the row can be kept, the next attempt records the outcome.
    let recorded = update_now(&lib.store, "a").unwrap();
    assert_eq!(recorded.skill.update_status, "source_unreachable");
}

#[test]
fn an_unreachable_source_the_app_was_killed_before_logging_is_logged_once_when_the_library_next_opens(
) {
    let lib = library();
    add_unreachable_skill(&lib, "a");
    let owner = {
        let app = SkillStore::new(&lib.db_path).unwrap();
        let refusing = refuse_rows(&lib, "update");
        let unreachable = update_now(&app, "a").unwrap();
        refusing.execute_batch("DROP TRIGGER refuse_rows;").unwrap();
        assert_eq!(unreachable.skill.update_status, "source_unreachable");
        // Nobody else writes its row while the app may still write it.
        assert!(update_rows(&lib.store).is_empty());
        app.audit_owner.claim(app.state_dir()).unwrap()
    };
    leave_claim_behind(&lib, &owner);

    let reopened = SkillStore::new(&lib.db_path).unwrap();
    let rows = update_rows(&reopened);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert!(details(&rows)[0].contains("source_unreachable"), "{rows:?}");
    assert!(claim_files(&lib).is_empty(), "{:?}", claim_files(&lib));
    drop(reopened);
    assert_eq!(
        update_rows(&SkillStore::new(&lib.db_path).unwrap()).len(),
        1
    );
}

#[test]
fn a_claim_a_killed_app_left_is_removed_when_the_library_next_opens_and_a_live_one_is_kept() {
    let lib = library();
    let live = SkillStore::new(&lib.db_path).unwrap();
    let live_owner = live.audit_owner.claim(live.state_dir()).unwrap();
    leave_claim_behind(&lib, &uuid::Uuid::now_v7().simple().to_string());
    // Not a name a claim is made under: nobody's to remove.
    leave_claim_behind(&lib, "notes");

    drop(SkillStore::new(&lib.db_path).unwrap());

    let mut kept = vec![claim_file(&live_owner), claim_file("notes")];
    kept.sort();
    assert_eq!(claim_files(&lib), kept);
}

/// Two attempts decide the same hold before either writes its row; the
/// owner then pins the skill, and both rows come in. The hold was one.
#[test]
fn two_attempts_that_decided_one_hold_leave_one_row_whenever_they_write() {
    let lib = library();
    add_git_skill(&lib.store, "a");
    let first = decided_hold(&lib.store, "a", OverwriteReason::LocalChanges);
    let second = decided_hold(&lib.store, "a", OverwriteReason::LocalChanges);
    assert!(held(&lib, "a").is_some());

    pinning::pin(&lib.store, "a", None).unwrap();
    cmd::log_update_outcome(&lib.store, "a", "git", Ok(&first), None);
    cmd::log_update_outcome(&lib.store, "a", "git", Ok(&second), None);

    assert_eq!(update_rows(&lib.store).len(), 1);
    assert_eq!(held(&lib, "a"), None);
    assert_eq!(intents(&lib), 0);
}

#[test]
fn an_attempt_that_decides_on_no_hold_ends_the_hold_as_it_decides() {
    let lib = library();
    add_git_skill(&lib.store, "a");
    hold_over_one_edit(&lib.store, "a");

    let mut nothing = unchanged(&lib.store, "a");
    let row = update_entry("git", &nothing);
    nothing.attempted.decided = Some(reserve(&lib.store, "a", row, None).unwrap());
    assert_eq!(held(&lib, "a"), None);
    cmd::log_update_outcome(&lib.store, "a", "git", Ok(&nothing), None);
    // The same hold met next is news again.
    hold_over_one_edit(&lib.store, "a");

    assert_eq!(update_rows(&lib.store).len(), 2);
}

/// Two unpins of a pinned skill: the second waits for the repo lock while
/// the first unpins it and an update holds it. The second finds the skill
/// unpinned and leaves that hold.
#[test]
fn an_unpin_that_waited_for_another_leaves_the_hold_an_update_took_meanwhile() {
    let lib = library();
    add_git_skill(&lib.store, "a");
    pinning::pin(&lib.store, "a", None).unwrap();

    std::thread::scope(|scope| {
        let lock = crate::core::repo_lock::RepoLock::acquire_foreground("first unpin").unwrap();
        let second = scope.spawn(|| pinning::unpin(&lib.store, "a").map(|_| ()));
        std::thread::sleep(std::time::Duration::from_millis(300));
        pinning::unpin(&lib.store, "a").unwrap();
        let held_update = decided_hold(&lib.store, "a", OverwriteReason::LocalChanges);
        cmd::log_update_outcome(&lib.store, "a", "git", Ok(&held_update), None);
        drop(lock);
        second.join().unwrap().unwrap();
    });

    assert!(held(&lib, "a").is_some());
    assert_eq!(update_rows(&lib.store).len(), 1);
}

/// git's scp-like addresses, each with a query or fragment and some with a
/// user, all of which are kept out, and the host and path each is kept as.
const SCP_ADDRESSES: [(&str, &str); 7] = [
    (
        "mirror.test:/srv/r.git?review_marker=sample",
        "mirror.test:/srv/r.git",
    ),
    (
        "mirror.test:owner/r.git?review_marker=sample#frag",
        "mirror.test:owner/r.git",
    ),
    (
        "git@[::1]:/srv/r.git?review_marker=sample",
        "[::1]:/srv/r.git",
    ),
    ("[::1]:/srv/r.git?review_marker=sample", "[::1]:/srv/r.git"),
    // An IPv6 host with its interface zone.
    (
        "git@[fe80::1%eth0]:/srv/r.git?review_marker=sample#frag",
        "[fe80::1%eth0]:/srv/r.git",
    ),
    (
        "secret_user@[::1]:/srv/r.git?review_marker=sample",
        "[::1]:/srv/r.git",
    ),
    // An SSH alias of one letter, which a user tells from a drive.
    ("git@h:owner/r.git?review_marker=sample", "h:owner/r.git"),
];

fn assert_no_marker(text: &str) {
    assert!(!text.contains("review_marker"), "{text}");
    assert!(!text.contains("frag"), "{text}");
    assert!(!text.contains('@'), "{text}");
}

/// The detail of a failed push to `address`, which names it twice.
fn failed_push_detail(address: &str) -> String {
    format!("push to {address} failed; fatal: '{address}'")
}

/// Log `detail` as a failure, then again while a reindex's transaction is
/// open, and return the journal as it was then.
fn log_now_and_journaled(lib: &Library, details: &[String]) -> String {
    let failed = |detail: &String| AuditDraft::new("backup").fail(detail.clone());
    for detail in details {
        lib.store.log_audit(failed(detail));
    }
    let reindex = crate::core::reindex_guard::ReindexTransaction::begin(&lib.store).unwrap();
    for detail in details {
        lib.store.log_audit(failed(detail));
    }
    let journaled = fs::read_to_string(journal_file(lib)).unwrap();
    reindex.commit().unwrap();
    journaled
}

#[test]
fn every_scp_like_address_keeps_its_query_and_fragment_out_of_the_log_and_the_journal() {
    let lib = library();
    let details: Vec<String> = SCP_ADDRESSES
        .iter()
        .map(|(address, _)| failed_push_detail(address))
        .collect();

    let journaled = log_now_and_journaled(&lib, &details);

    assert_no_marker(&journaled);
    let rows = lib.store.list_audit(None).unwrap();
    assert_eq!(rows.len(), 2 * SCP_ADDRESSES.len());
    for row in &rows {
        assert_no_marker(row.detail.as_deref().unwrap());
    }
    let mut written: Vec<String> = rows.iter().filter_map(|row| row.detail.clone()).collect();
    let mut kept: Vec<String> = SCP_ADDRESSES
        .iter()
        .flat_map(|(_, kept)| [failed_push_detail(kept), failed_push_detail(kept)])
        .collect();
    written.sort();
    kept.sort();
    assert_eq!(written, kept);
    for (_, kept) in SCP_ADDRESSES {
        assert!(journaled.contains(&failed_push_detail(kept)), "{journaled}");
    }
}

// ── a real update the app is killed in (sm-2eo.2 review 4) ──
//
// Updates refuse `file://` URLs, so the update runs in a child test process
// whose git is told, through `GIT_CONFIG_*` in the child's environment only,
// to fetch a made-up https host from a local repository, as in
// `core::source_state`. Nothing leaves the machine.

const PROBE_ENV: &str = "SKILLS_MANAGER_AUDIT_PROBE";
const FAKE_HOST: &str = "https://audit-policy-test.invalid/";

fn git_in(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.email=t@t",
            "-c",
            "user.name=t",
            "-c",
            "core.autocrlf=false",
        ])
        .args(args)
        .output()
        .expect("git must be runnable");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// `file://` wants forward slashes and, on Windows, a slash before the drive.
fn file_url(path: &Path) -> String {
    let raw = path.display().to_string().replace('\\', "/");
    if raw.starts_with('/') {
        format!("file://{raw}")
    } else {
        format!("file:///{raw}")
    }
}

fn write_at(dir: &Path, rel: &str, body: &str) {
    let path = dir.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
}

fn commit_all(dir: &Path, subject: &str) -> String {
    git_in(dir, &["add", "-A"]);
    git_in(dir, &["commit", "-qm", subject]);
    git_in(dir, &["rev-parse", "HEAD"])
}

/// Install `subpath` of `url` at `revision`, as the install command does.
fn install(store: &SkillStore, url: &str, subpath: &str, revision: &str) -> String {
    let checkout =
        crate::core::git_fetcher::clone_repo_ref_scoped(url, None, Some(subpath), None, None, None)
            .unwrap();
    crate::core::git_fetcher::checkout_revision(&checkout, revision).unwrap();
    let name = Path::new(subpath).file_name().unwrap().to_str().unwrap();
    let dest = central_repo::skills_dir().join(name);
    let result =
        installer::install_skill_dir_to_destination(&checkout.join(subpath), name, &dest).unwrap();
    crate::core::git_fetcher::cleanup_temp(&checkout);
    let meta = cmd::InstallSourceMetadata {
        source_type: "git".to_string(),
        source_ref: Some(url.to_string()),
        source_ref_resolved: Some(url.to_string()),
        source_subpath: Some(subpath.to_string()),
        source_branch: None,
        source_revision: Some(revision.to_string()),
        remote_revision: Some(revision.to_string()),
        update_status: "up_to_date".to_string(),
    };
    let _lock = crate::core::repo_lock::RepoLock::acquire_foreground("test").unwrap();
    cmd::store_installed_skill_unlocked(store, &result, &meta, None).unwrap()
}

/// The rows of updates that applied.
fn applied_rows(lib: &Library) -> usize {
    let conn = Connection::open(&lib.db_path).unwrap();
    conn.query_row(
        "SELECT COUNT(*) FROM audit_log WHERE action = 'update' AND detail = 'git; applied'",
        [],
        |row| row.get::<_, i64>(0),
    )
    .unwrap() as usize
}

#[test]
fn a_real_update_the_app_was_killed_in_after_its_files_landed_is_logged_once() {
    run_probe("applied_update_probe");
}

/// Run the ignored test `probe` of this module in a child process, whose git
/// fetches [`FAKE_HOST`] from repositories in a scratch folder, and fail if
/// it fails.
fn run_probe(probe: &str) {
    let root = tempdir().unwrap();
    let module = module_path!().split_once("::").unwrap().1;
    let name = format!("{module}::{probe}");
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            &name,
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(PROBE_ENV, root.path())
        .env("GIT_CONFIG_COUNT", "2")
        .env(
            "GIT_CONFIG_KEY_0",
            format!("url.{}/.insteadOf", file_url(root.path())),
        )
        .env("GIT_CONFIG_VALUE_0", FAKE_HOST)
        .env("GIT_CONFIG_KEY_1", "uploadpack.allowFilter")
        .env("GIT_CONFIG_VALUE_1", "true")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
#[ignore = "run by a_real_update_the_app_was_killed_in_after_its_files_landed_is_logged_once in a child process"]
fn applied_update_probe() {
    let Some(root) = std::env::var_os(PROBE_ENV).map(PathBuf::from) else {
        return;
    };
    let lib = library();
    let up = root.join("up");
    write_at(&up, "skills/app/SKILL.md", "---\nname: app\n---\nv1\n");
    write_at(&up, ".gitattributes", "* -text\n");
    git_in(&up, &["init", "-q", "-b", "main"]);
    let v1 = commit_all(&up, "v1");
    let id = install(&lib.store, &format!("{FAKE_HOST}up"), "skills/app", &v1);
    let skill_md = PathBuf::from(
        &lib.store
            .get_skill_by_id(&id)
            .unwrap()
            .unwrap()
            .central_path,
    )
    .join("SKILL.md");
    write_at(&up, "skills/app/SKILL.md", "---\nname: app\n---\nv2\n");
    commit_all(&up, "v2");

    // An update whose row cannot be kept changes nothing.
    let refusing = refuse_intents(&lib);
    let refused = update_now(&lib.store, &id);
    refusing
        .execute_batch("DROP TRIGGER refuse_intents;")
        .unwrap();
    assert!(refused.is_err(), "{refused:?}");
    assert!(fs::read_to_string(&skill_md).unwrap().contains("v1"));
    let skill = lib.store.get_skill_by_id(&id).unwrap().unwrap();
    assert_eq!(skill.source_revision.as_deref(), Some(v1.as_str()));
    assert_eq!(intents(&lib), 0);

    // An app updates the skill and is killed before it writes the row: the
    // journal's lock is held elsewhere until then.
    let owner = {
        let app = SkillStore::new(&lib.db_path).unwrap();
        let owner = app.audit_owner.claim(app.state_dir()).unwrap();
        let journal = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(app.state_dir().join("pending-audit-events.lock"))
            .unwrap();
        fs2::FileExt::lock_exclusive(&journal).unwrap();
        let updated = update_now(&app, &id).unwrap();
        assert!(updated.content_changed, "{updated:?}");
        assert!(fs::read_to_string(&skill_md).unwrap().contains("v2"));
        assert_eq!((applied_rows(&lib), intents(&lib)), (0, 1));
        owner
    };
    leave_claim_behind(&lib, &owner);

    let reopened = SkillStore::new(&lib.db_path).unwrap();
    assert_eq!((applied_rows(&lib), intents(&lib)), (1, 0));
    // The killed app's claim is gone; the open library keeps its own, made
    // by the update it refused.
    let own = lib.store.audit_owner.claim(lib.store.state_dir()).unwrap();
    assert_eq!(claim_files(&lib), [claim_file(&own)]);
    drop(reopened);
    drop(SkillStore::new(&lib.db_path).unwrap());
    assert_eq!(applied_rows(&lib), 1);
}

// ── round 5 review (sm-2eo.2) ──

/// The decision times kept by the intents waiting, oldest first.
fn intent_times(lib: &Library) -> Vec<i64> {
    let conn = Connection::open(&lib.db_path).unwrap();
    let mut stmt = conn
        .prepare("SELECT value FROM settings WHERE key LIKE 'audit_pending:%' ORDER BY key")
        .unwrap();
    let values = stmt.query_map([], |row| row.get::<_, String>(0)).unwrap();
    values
        .map(|value| {
            let intent: serde_json::Value = serde_json::from_str(&value.unwrap()).unwrap();
            intent["ts"].as_i64().unwrap()
        })
        .collect()
}

/// The times of the rows of updates that applied, in the order written.
fn applied_row_times(lib: &Library) -> Vec<i64> {
    let conn = Connection::open(&lib.db_path).unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT ts FROM audit_log WHERE action = 'update' AND detail = 'git; applied'
             ORDER BY id",
        )
        .unwrap();
    let times = stmt.query_map([], |row| row.get::<_, i64>(0)).unwrap();
    times.map(Result::unwrap).collect()
}

#[test]
fn two_updates_applied_before_either_row_was_written_are_both_logged_when_the_library_next_opens() {
    run_probe("sequential_updates_probe");
}

#[test]
#[ignore = "run by two_updates_applied_before_either_row_was_written_are_both_logged_when_the_library_next_opens in a child process"]
fn sequential_updates_probe() {
    let Some(root) = std::env::var_os(PROBE_ENV).map(PathBuf::from) else {
        return;
    };
    let lib = library();
    let up = root.join("up");
    write_at(&up, "skills/app/SKILL.md", "---\nname: app\n---\nv1\n");
    write_at(&up, ".gitattributes", "* -text\n");
    git_in(&up, &["init", "-q", "-b", "main"]);
    let v1 = commit_all(&up, "v1");
    let id = install(&lib.store, &format!("{FAKE_HOST}up"), "skills/app", &v1);

    // An app applies v2 and then v3, and closes while the database refuses
    // the final rows of both.
    let decided = {
        let app = SkillStore::new(&lib.db_path).unwrap();
        let refusing = refuse_rows(&lib, "update");
        for version in ["v2", "v3"] {
            let skill_md = format!("---\nname: app\n---\n{version}\n");
            write_at(&up, "skills/app/SKILL.md", &skill_md);
            commit_all(&up, version);
            let updated = update_now(&app, &id).unwrap();
            assert!(updated.content_changed, "{updated:?}");
        }
        refusing.execute_batch("DROP TRIGGER refuse_rows;").unwrap();
        assert_eq!((applied_rows(&lib), intents(&lib)), (0, 2));
        intent_times(&lib)
    };

    drop(SkillStore::new(&lib.db_path).unwrap());
    assert_eq!(applied_row_times(&lib), decided);
    assert_eq!(intents(&lib), 0);
}

/// A local HTTP host of one repository, whose `main` is at [`REV2`]: it
/// shows its refs, and turns every fetch of objects away as not found.
fn host_that_hides_its_objects() -> String {
    use std::io::Write;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/owner/skills.git", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let request = read_request(&mut stream);
            let reply = if request.starts_with(b"POST ") {
                "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .as_bytes()
                    .to_vec()
            } else {
                ref_advertisement(REV2)
            };
            let _ = stream.write_all(&reply);
        }
    });
    url
}

/// A request, read to its end: closing a connection with part of a request
/// unread resets it, and the client then sees no answer.
fn read_request(stream: &mut std::net::TcpStream) -> Vec<u8> {
    use std::io::Read;
    let mut request = Vec::new();
    let mut chunk = [0u8; 8192];
    let body_starts = |request: &[u8]| {
        request
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .map(|end| end + 4)
    };
    while body_starts(&request).is_none() {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return request,
            Ok(read) => request.extend_from_slice(&chunk[..read]),
        }
    }
    let start = body_starts(&request).unwrap();
    let headers = String::from_utf8_lossy(&request[..start]).to_ascii_lowercase();
    let length = headers
        .lines()
        .find_map(|line| line.strip_prefix("content-length:"))
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(0);
    while request.len() < start + length {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(read) => request.extend_from_slice(&chunk[..read]),
        }
    }
    request
}

/// A smart HTTP ref advertisement of a repository whose `main`, its default
/// branch, is at `head`.
fn ref_advertisement(head: &str) -> Vec<u8> {
    let pkt = |payload: &str| format!("{:04x}{payload}", payload.len() + 4);
    let capabilities = "multi_ack_detailed no-done side-band-64k shallow filter \
                        allow-tip-sha1-in-want allow-reachable-sha1-in-want";
    let body = format!(
        "{}0000{}{}0000",
        pkt("# service=git-upload-pack\n"),
        pkt(&format!("{head} HEAD\0{capabilities}\n")),
        pkt(&format!("{head} refs/heads/main\n")),
    );
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/x-git-upload-pack-advertisement\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

/// An update marks its skill updating before it fetches the revision it
/// found. One whose fetch fails and whose row cannot be kept stops there,
/// and takes the marker back.
#[test]
fn an_update_whose_fetch_fails_while_its_row_cannot_be_kept_is_not_left_updating() {
    let lib = library();
    add_git_skill_from(&lib, "a", &host_that_hides_its_objects());

    let refusing = refuse_intents(&lib);
    let refused = cmd::update_git_skill_internal(&lib.store, "a", None, None, None);
    refusing
        .execute_batch("DROP TRIGGER refuse_intents;")
        .unwrap();

    assert!(refused.is_err(), "{refused:?}");
    let skill = lib.store.get_skill_by_id("a").unwrap().unwrap();
    assert_eq!(
        (skill.update_status.as_str(), skill.last_check_error),
        ("update_available", None)
    );
    assert_eq!(intents(&lib), 0);
    // The fetch failed as a repository that does not answer: once the row
    // can be kept, the next attempt records that.
    let recorded = update_now(&lib.store, "a").unwrap();
    assert_eq!(recorded.skill.update_status, "source_unreachable");
}

/// An attempt at `id` that holds it over one local edit, decided for the
/// reason `decided` under the repo lock and refined to `refined` off it.
fn hold_refined(store: &SkillStore, id: &str, decided: OverwriteReason, refined: OverwriteReason) {
    let mut held = decided_hold(store, id, decided);
    held.overwrite_reason = Some(refined);
    cmd::log_update_outcome(store, id, "git", Ok(&held), None);
}

#[test]
fn a_reason_a_later_attempt_refines_at_the_same_hold_is_logged_once() {
    use OverwriteReason::{BaselineNotBackfilled as NotBackfilled, BaselineUnrecoverable};
    let lib = library();
    add_git_skill(&lib.store, "a");

    hold_refined(&lib.store, "a", NotBackfilled, NotBackfilled);
    assert_eq!(update_rows(&lib.store).len(), 1);
    // The next attempt decides the same hold, and finds the baseline's
    // revision gone upstream off the lock.
    hold_refined(&lib.store, "a", NotBackfilled, BaselineUnrecoverable);
    let rows = update_rows(&lib.store);
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert!(
        details(&rows)[1].contains("(baseline_unrecoverable)"),
        "{rows:?}"
    );
    // The one after that finds the same.
    hold_refined(&lib.store, "a", NotBackfilled, BaselineUnrecoverable);

    assert_eq!(update_rows(&lib.store).len(), 2);
    assert_eq!(intents(&lib), 0);
}

#[test]
fn a_reason_refined_after_its_hold_was_ended_writes_no_row() {
    let reason = OverwriteReason::BaselineNotBackfilled;
    let lib = library();
    add_git_skill(&lib.store, "a");
    let first = decided_hold(&lib.store, "a", reason);
    let mut second = decided_hold(&lib.store, "a", reason);

    pinning::pin(&lib.store, "a", None).unwrap();
    cmd::log_update_outcome(&lib.store, "a", "git", Ok(&first), None);
    second.overwrite_reason = Some(OverwriteReason::BaselineUnrecoverable);
    cmd::log_update_outcome(&lib.store, "a", "git", Ok(&second), None);

    assert_eq!(update_rows(&lib.store).len(), 1);
}

#[test]
fn two_attempts_that_decided_one_hold_leave_one_row_when_the_later_writes_first() {
    let lib = library();
    add_git_skill(&lib.store, "a");
    let first = decided_hold(&lib.store, "a", OverwriteReason::LocalChanges);
    let second = decided_hold(&lib.store, "a", OverwriteReason::LocalChanges);

    cmd::log_update_outcome(&lib.store, "a", "git", Ok(&second), None);
    cmd::log_update_outcome(&lib.store, "a", "git", Ok(&first), None);

    assert_eq!(update_rows(&lib.store).len(), 1);
    assert_eq!(intents(&lib), 0);
}

/// Attempts that decide the same hold for a baseline not backfilled before
/// any logs its outcome, and find it off the lock for the reasons `found`:
/// upstream can drop the baseline's revision between their probes, or
/// bring it back.
fn hold_found_as<const N: usize>(
    store: &SkillStore,
    id: &str,
    found: [OverwriteReason; N],
) -> [UpdateSkillResult; N] {
    found.map(|reason| {
        let mut held = decided_hold(store, id, OverwriteReason::BaselineNotBackfilled);
        held.overwrite_reason = Some(reason);
        held
    })
}

/// Two attempts decide the same hold for a baseline not backfilled, and
/// both find its revision gone upstream off the lock.
fn hold_refined_twice(store: &SkillStore, id: &str) -> [UpdateSkillResult; 2] {
    hold_found_as(store, id, [OverwriteReason::BaselineUnrecoverable; 2])
}

/// The update rows of `lib` hold its skill for `reasons`, oldest first, and
/// no intent is left.
fn assert_reasons_logged(lib: &Library, reasons: &[OverwriteReason], case: &str) {
    assert_eq!(logged_reasons(lib), reasons, "{case}");
    assert_eq!(intents(lib), 0, "{case}");
}

/// The reason each update row of `lib` holds its skill for, oldest first.
fn logged_reasons(lib: &Library) -> Vec<OverwriteReason> {
    use OverwriteReason::*;
    let rows = update_rows(&lib.store);
    details(&rows)
        .into_iter()
        .map(|detail| {
            [
                LocalChanges,
                BaselineNotBackfilled,
                BaselineUnrecoverable,
                BaselineSuspect,
            ]
            .into_iter()
            .find(|reason| detail.contains(&format!("({})", wire_name(reason))))
            .unwrap_or_else(|| panic!("no reason in {detail:?}"))
        })
        .collect()
}

/// Log the outcomes of `attempts` in the `order` of their indexes.
fn log_in_order(lib: &Library, attempts: &[UpdateSkillResult], order: &[usize]) {
    for &index in order {
        cmd::log_update_outcome(&lib.store, "a", "git", Ok(&attempts[index]), None);
    }
}

fn assert_one_unrecoverable_row(lib: &Library) {
    assert_reasons_logged(lib, &[OverwriteReason::BaselineUnrecoverable], "");
}

#[test]
fn two_attempts_that_refine_one_hold_alike_leave_one_row_when_the_later_writes_first() {
    let lib = library();
    add_git_skill(&lib.store, "a");
    let [first, second] = hold_refined_twice(&lib.store, "a");

    cmd::log_update_outcome(&lib.store, "a", "git", Ok(&second), None);
    cmd::log_update_outcome(&lib.store, "a", "git", Ok(&first), None);

    assert_one_unrecoverable_row(&lib);
}

#[test]
fn an_attempt_that_refines_its_hold_as_a_later_one_wrote_leaves_no_row_after_the_hold_ended() {
    let lib = library();
    add_git_skill(&lib.store, "a");
    let [first, second] = hold_refined_twice(&lib.store, "a");

    cmd::log_update_outcome(&lib.store, "a", "git", Ok(&second), None);
    pinning::pin(&lib.store, "a", None).unwrap();
    cmd::log_update_outcome(&lib.store, "a", "git", Ok(&first), None);

    assert_one_unrecoverable_row(&lib);
}

#[test]
fn a_hold_a_later_attempt_refined_is_not_logged_again_when_the_library_next_opens() {
    let lib = library();
    add_git_skill(&lib.store, "a");
    {
        let app = SkillStore::new(&lib.db_path).unwrap();
        decided_hold(&app, "a", OverwriteReason::BaselineNotBackfilled);
        let mut second = decided_hold(&lib.store, "a", OverwriteReason::BaselineNotBackfilled);
        second.overwrite_reason = Some(OverwriteReason::BaselineUnrecoverable);
        cmd::log_update_outcome(&lib.store, "a", "git", Ok(&second), None);
        // The app stops here, before it logs the first attempt's outcome.
    }

    drop(SkillStore::new(&lib.db_path).unwrap());

    assert_one_unrecoverable_row(&lib);
}

/// Both directions a hold's reason can change in between two attempts'
/// probes: to a revision gone upstream, and back.
const REASON_CHANGES: [[OverwriteReason; 2]; 2] = {
    use OverwriteReason::{BaselineNotBackfilled as NotBackfilled, BaselineUnrecoverable};
    [
        [NotBackfilled, BaselineUnrecoverable],
        [BaselineUnrecoverable, NotBackfilled],
    ]
};

/// Two attempts decide the same hold and each finds it for a reason of its
/// own. Both are logged once, whichever writes first, and the later
/// decision's stays the hold's: an attempt that finds it again is no news.
#[test]
fn two_attempts_that_find_one_hold_for_different_reasons_log_both_in_either_order() {
    for found in REASON_CHANGES {
        for later_writes_first in [false, true] {
            let case = format!("{found:?}, the later writes first: {later_writes_first}");
            let lib = library();
            add_git_skill(&lib.store, "a");
            let mut attempts = hold_found_as(&lib.store, "a", found);
            if later_writes_first {
                attempts.reverse();
            }

            for held in &attempts {
                cmd::log_update_outcome(&lib.store, "a", "git", Ok(held), None);
            }
            let written = attempts.map(|held| held.overwrite_reason.unwrap());
            assert_reasons_logged(&lib, &written, &case);

            let [decided, later] = [OverwriteReason::BaselineNotBackfilled, found[1]];
            hold_refined(&lib.store, "a", decided, later);
            assert_reasons_logged(&lib, &written, &case);
        }
    }
}

#[test]
fn an_attempt_that_found_its_hold_for_another_reason_logs_it_after_the_hold_ended() {
    for found in REASON_CHANGES {
        let case = format!("{found:?}");
        let lib = library();
        add_git_skill(&lib.store, "a");
        let [first, second] = hold_found_as(&lib.store, "a", found);

        cmd::log_update_outcome(&lib.store, "a", "git", Ok(&second), None);
        pinning::pin(&lib.store, "a", None).unwrap();
        cmd::log_update_outcome(&lib.store, "a", "git", Ok(&first), None);

        assert_reasons_logged(&lib, &[found[1], found[0]], &case);
    }
}

/// Three attempts decide the same hold before any logs its outcome. An
/// older attempt logged after a newer one, which finds what the decision
/// before it found, is no news, and the newest decision's reason stays the
/// hold's.
#[test]
fn an_older_attempt_logged_after_a_newer_one_leaves_the_newer_reason_the_holds() {
    use OverwriteReason::{BaselineNotBackfilled as NotBackfilled, BaselineUnrecoverable};
    let lib = library();
    add_git_skill(&lib.store, "a");
    let attempts = hold_found_as(
        &lib.store,
        "a",
        [NotBackfilled, NotBackfilled, BaselineUnrecoverable],
    );

    log_in_order(&lib, &attempts, &[0, 2, 1]);
    let logged = [NotBackfilled, BaselineUnrecoverable];
    assert_reasons_logged(&lib, &logged, "logged out of order");

    hold_refined(&lib.store, "a", NotBackfilled, BaselineUnrecoverable);
    assert_reasons_logged(&lib, &logged, "the newest reason again");
}

/// The hold is logged for one reason. Of two attempts that meet it, the
/// older finds the other reason and the newer finds the logged one again,
/// and the newer is logged first. The older's reason is logged once, and
/// the newer's stays the hold's (Codex R9 #1).
#[test]
fn an_older_attempt_that_finds_another_reason_leaves_the_newer_confirmed_one_the_holds() {
    use OverwriteReason::BaselineNotBackfilled as NotBackfilled;
    for [logged, other] in REASON_CHANGES {
        let case = format!("held as {logged:?}, then {other:?}");
        let lib = library();
        add_git_skill(&lib.store, "a");
        let attempts = hold_found_as(&lib.store, "a", [logged, other, logged]);

        log_in_order(&lib, &attempts, &[0, 2, 1]);
        assert_reasons_logged(&lib, &[logged, other], &case);

        hold_refined(&lib.store, "a", NotBackfilled, logged);
        assert_reasons_logged(
            &lib,
            &[logged, other],
            &format!("{case}, then {logged:?} again"),
        );
    }
}

/// Two older attempts that find the same other reason are both logged after
/// the newest one: that reason is logged once, whichever of them comes
/// first.
#[test]
fn two_older_attempts_that_find_one_other_reason_log_it_once_in_either_order() {
    use OverwriteReason::BaselineNotBackfilled as NotBackfilled;
    for [logged, other] in REASON_CHANGES {
        for order in [[0, 3, 1, 2], [0, 3, 2, 1]] {
            let case = format!("held as {logged:?}, then {other:?}, in the order {order:?}");
            let lib = library();
            add_git_skill(&lib.store, "a");
            let attempts = hold_found_as(&lib.store, "a", [logged, other, other, logged]);

            log_in_order(&lib, &attempts, &order);
            assert_reasons_logged(&lib, &[logged, other], &case);

            hold_refined(&lib.store, "a", NotBackfilled, logged);
            let case = format!("{case}, then {logged:?} again");
            assert_reasons_logged(&lib, &[logged, other], &case);
        }
    }
}

/// The attempt that began a hold is logged after two later ones that found
/// different reasons, in either order. While the hold lasts, its row is
/// news only if its reason differs from the one the decision after it
/// found (Codex R9 #1: B, C, then A).
#[test]
fn the_attempt_that_began_a_hold_logged_last_is_news_beside_the_decision_after_it() {
    use OverwriteReason::BaselineNotBackfilled as NotBackfilled;
    for [later, newest] in REASON_CHANGES {
        for opener in [later, newest] {
            for later_ones in [[1, 2], [2, 1]] {
                let found = [opener, later, newest];
                let case = format!("{found:?} logged in the order {later_ones:?}, then 0");
                let lib = library();
                add_git_skill(&lib.store, "a");
                let attempts = hold_found_as(&lib.store, "a", found);

                log_in_order(&lib, &attempts, &[later_ones[0], later_ones[1], 0]);
                let mut logged: Vec<_> = later_ones.iter().map(|&index| found[index]).collect();
                if opener != later {
                    logged.push(opener);
                }
                assert_reasons_logged(&lib, &logged, &case);

                hold_refined(&lib.store, "a", NotBackfilled, newest);
                let case = format!("{case}, then {newest:?} again");
                assert_reasons_logged(&lib, &logged, &case);
            }
        }
    }
}

/// Every order three or four attempts that decide the same hold, each
/// finding it for either reason, can be logged in: each row is news unless
/// the decision just before or just after its own, of those logged already,
/// found the same reason. No intent is left, and an attempt that finds the
/// newest decision's reason again is no news.
#[test]
fn attempts_at_one_hold_log_a_reason_where_it_changes_in_every_order() {
    check_every_order::<3>();
    check_every_order::<4>();
}

fn check_every_order<const N: usize>() {
    use OverwriteReason::{BaselineNotBackfilled as NotBackfilled, BaselineUnrecoverable};
    let reasons = [NotBackfilled, BaselineUnrecoverable];
    for choice in 0..1usize << N {
        let found: [OverwriteReason; N] =
            std::array::from_fn(|index| reasons[(choice >> index) & 1]);
        for order in every_order(N) {
            let case = format!("{found:?} logged in the order {order:?}");
            let lib = library();
            add_git_skill(&lib.store, "a");
            let attempts = hold_found_as(&lib.store, "a", found);

            log_in_order(&lib, &attempts, &order);
            let expected = reasons_where_they_change(&found, &order);
            assert_reasons_logged(&lib, &expected, &case);

            hold_refined(&lib.store, "a", NotBackfilled, found[N - 1]);
            assert_reasons_logged(&lib, &expected, &format!("{case}, then the newest again"));
        }
    }
}

/// Every order the indexes `0..n` can come in.
fn every_order(n: usize) -> Vec<Vec<usize>> {
    let Some(last) = n.checked_sub(1) else {
        return vec![Vec::new()];
    };
    every_order(last)
        .into_iter()
        .flat_map(|order| {
            (0..n).map(move |at| {
                let mut order = order.clone();
                order.insert(at, last);
                order
            })
        })
        .collect()
}

/// The reasons logged when attempts that decided in index order and found
/// `found` are logged in `order`: each is news unless the decision just
/// before or just after its own, of those logged already, found the same.
fn reasons_where_they_change(found: &[OverwriteReason], order: &[usize]) -> Vec<OverwriteReason> {
    let mut logged: Vec<usize> = Vec::new();
    let mut reasons = Vec::new();
    for &index in order {
        let at = logged.partition_point(|&other| other < index);
        let before = at.checked_sub(1).map(|before| logged[before]);
        let after = logged.get(at).copied();
        if ![before, after]
            .into_iter()
            .flatten()
            .any(|neighbour| found[neighbour] == found[index])
        {
            reasons.push(found[index]);
        }
        logged.insert(at, index);
    }
    reasons
}

/// A slot kept before runs reads as the run of the row it says its episode
/// wrote, at that row's epoch, and is written again without saying it the
/// old way. One kept before hold episodes reads as its hold; one whose
/// episode has no row written yet, or that is in no hold, as none.
#[test]
fn a_slot_kept_before_runs_reads_as_the_row_it_says_was_written() {
    let lib = library();
    let conn = Connection::open(&lib.db_path).unwrap();
    let kept_slots = [
        (
            r#"{"hold":"h","epoch":7,"episode":5,"published":"p","published_epoch":6}"#,
            Some(PublishedRun::at(6, "p")),
        ),
        (
            r#"{"hold":"h","epoch":7,"episode":5,"published":null,"opened_by":"k"}"#,
            None,
        ),
        (r#"{"hold":"h","epoch":7}"#, Some(PublishedRun::at(7, "h"))),
        (r#"{"hold":null,"epoch":7}"#, None),
    ];
    for (kept, run) in kept_slots {
        write_setting(&conn, &active_hold_key("a"), kept).unwrap();
        let mut slot = hold_slot(&conn, "a").unwrap();
        assert_eq!(slot.runs, Vec::from_iter(run.clone()), "{kept}");

        set_hold_slot(&conn, "a", &slot).unwrap();
        let written = read_setting(&conn, &active_hold_key("a")).unwrap().unwrap();
        assert!(!written.contains("published"), "{written}");
        if let Some(run) = run {
            assert!(!slot.settle_row(run.end_epoch + 2, &run.identity), "{kept}");
            assert!(slot.settle_row(run.end_epoch + 4, "another"), "{kept}");
        }
    }
}

/// The app stops before it logs an attempt that began a hold. The next
/// store to open the library writes its row, and an attempt that finds the
/// same hold after that is no news.
#[test]
fn a_hold_logged_when_the_library_next_opens_is_not_logged_again_by_the_next_attempt() {
    use OverwriteReason::BaselineNotBackfilled as NotBackfilled;
    let lib = library();
    add_git_skill(&lib.store, "a");
    {
        let app = SkillStore::new(&lib.db_path).unwrap();
        decided_hold(&app, "a", NotBackfilled);
        // The app stops here, before it logs the attempt's outcome.
    }
    drop(SkillStore::new(&lib.db_path).unwrap());
    assert_reasons_logged(&lib, &[NotBackfilled], "recovered");

    hold_refined(&lib.store, "a", NotBackfilled, NotBackfilled);

    assert_reasons_logged(&lib, &[NotBackfilled], "found again");
}

#[test]
fn a_windows_path_in_a_detail_is_kept_whole_in_the_log_and_the_journal() {
    let lib = library();
    let detail = r"could not read C:\Users\alice\skill\SKILL.md: access denied";

    let journaled = log_now_and_journaled(&lib, &[detail.to_string()]);

    let journaled_detail = serde_json::to_string(detail).unwrap();
    assert!(journaled.contains(&journaled_detail), "{journaled}");
    let rows = lib.store.list_audit(None).unwrap();
    assert_eq!(rows.len(), 2);
    for row in rows {
        assert_eq!(row.detail.as_deref(), Some(detail));
    }
}

#[test]
fn opening_the_library_removes_a_stale_claim_and_leaves_names_a_claim_is_never_made_under() {
    let lib = library();
    leave_claim_behind(&lib, &uuid::Uuid::now_v7().simple().to_string());
    // Hex digits, but not the simple form of a UUIDv7 a claim is made under.
    let not_claims = [
        "cafe".to_string(),
        uuid::Uuid::new_v4().simple().to_string(),
        // Version 7, but not of the variant a UUIDv7 is made with.
        "00000000000070000000000000000000".to_string(),
    ];
    for name in &not_claims {
        leave_claim_behind(&lib, name);
    }

    drop(SkillStore::new(&lib.db_path).unwrap());

    let mut kept: Vec<String> = not_claims.iter().map(|name| claim_file(name)).collect();
    kept.sort();
    assert_eq!(claim_files(&lib), kept);
}

/// An attempt finds the repository of a skill unreachable. Right after it
/// lets go of the repo lock, another finds the skill, re-pointed meanwhile,
/// unreachable too, for another reason. Each reports and logs its own
/// diagnosis.
#[test]
fn an_unreachable_attempt_reports_its_own_diagnosis_when_another_answers_right_after_it() {
    let lib = library();
    add_unreachable_skill(&lib, "a");
    let db_path = lib.db_path.clone();
    cmd::AFTER_UNREACHABLE_RECORDED.set(Some(Box::new(move || {
        let other = SkillStore::new(&db_path).unwrap();
        let repointed = host_that_hides_its_objects();
        other
            .upsert_skill(&SkillRecord {
                source_ref: Some(repointed.clone()),
                source_ref_resolved: Some(repointed),
                ..git_record("a")
            })
            .unwrap();
        let second = update_now(&other, "a").unwrap();
        let error = second.skill.last_check_error.unwrap_or_default();
        assert!(error.contains("404"), "{error}");
    })));

    let first = update_now(&lib.store, "a").unwrap();

    let error = first.skill.last_check_error.clone().unwrap();
    assert!(!error.contains("404"), "{error}");
    let rows = update_rows(&lib.store);
    assert_eq!(rows.len(), 2, "{rows:?}");
    let [second_row, first_row] = details(&rows)[..] else {
        unreachable!()
    };
    assert!(second_row.contains("404"), "{rows:?}");
    assert!(first_row.contains(error.trim()), "{rows:?}");
    assert!(!first_row.contains("404"), "{rows:?}");
}

/// Make `id`'s hold slot read as one kept before slots named their held
/// outcome.
fn unname_hold(lib: &Library, id: &str) {
    let conn = Connection::open(&lib.db_path).unwrap();
    let slot = HoldSlot {
        held_as: None,
        ..hold_slot(&conn, id).unwrap()
    };
    set_hold_slot(&conn, id, &slot).unwrap();
}

#[test]
fn a_hold_kept_before_slots_named_it_learns_its_outcome_when_met_again() {
    let lib = library();
    add_git_skill(&lib.store, "a");
    let named = || active_holds(&lib.store).unwrap()["a"];
    let held = held_over_local_edits(&lib.store, "a", &["notes.md"]);

    cmd::log_update_outcome(&lib.store, "a", "git", Ok(&held), None);
    unname_hold(&lib, "a");
    assert_eq!(named(), None);
    // Met again by a row written without a decision first.
    cmd::log_update_outcome(&lib.store, "a", "git", Ok(&held), None);
    assert_eq!(named(), Some(UpdateOutcome::HeldOverwrites));

    unname_hold(&lib, "a");
    // Met again by an attempt deciding under the repo lock.
    reserve(&lib.store, "a", update_entry("git", &held), None).unwrap();
    assert_eq!(named(), Some(UpdateOutcome::HeldOverwrites));
    assert_eq!(update_rows(&lib.store).len(), 1);
}
