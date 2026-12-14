//! The audit log's policy (sm-2eo.2), through the writers every update
//! caller uses: the app's update and batch commands and `skills update`.

use super::*;
use crate::commands::git_backup::{record_pull, LibraryContents};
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

    let before = LibraryContents::of(&lib.store);
    record_pull(&lib.store, &pulled(&[]), &before);
    hold_over_one_edit(&lib.store, "a");

    assert_eq!(update_rows(&lib.store).len(), 1);
    assert_eq!(count_rows(&lib.store, "sync_merge"), 1);
}

#[test]
fn a_library_sync_ends_the_holds_of_the_skills_it_changed_only() {
    let lib = library();
    add_git_skill(&lib.store, "a");
    add_git_skill(&lib.store, "b");
    hold_over_one_edit(&lib.store, "a");
    hold_over_one_edit(&lib.store, "b");

    let before = LibraryContents::of(&lib.store);
    record_pull(&lib.store, &pulled(&["b"]), &before);
    hold_over_one_edit(&lib.store, "a");
    hold_over_one_edit(&lib.store, "b");

    let rows = update_rows(&lib.store);
    assert_eq!(
        (rows_of(&rows, "a"), rows_of(&rows, "b")),
        (1, 2),
        "{rows:?}"
    );
}

/// A line-level merge names no skills; the reindex after it shows which
/// ones it changed.
#[test]
fn a_line_level_sync_ends_the_hold_of_a_skill_whose_files_it_changed() {
    let lib = library();
    add_git_skill(&lib.store, "a");
    add_git_skill(&lib.store, "b");
    hold_over_one_edit(&lib.store, "a");
    hold_over_one_edit(&lib.store, "b");

    let before = LibraryContents::of(&lib.store);
    lib.store
        .upsert_skill(&SkillRecord {
            content_hash: Some("pulled".to_string()),
            ..git_record("b")
        })
        .unwrap();
    let line_level = MergeSummary {
        engine: "system".to_string(),
        ..MergeSummary::default()
    };
    record_pull(&lib.store, &line_level, &before);
    hold_over_one_edit(&lib.store, "a");
    hold_over_one_edit(&lib.store, "b");

    let rows = update_rows(&lib.store);
    assert_eq!(
        (rows_of(&rows, "a"), rows_of(&rows, "b")),
        (1, 2),
        "{rows:?}"
    );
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
/// repo lock, before it refines the reason off it.
fn decided_hold(store: &SkillStore, id: &str, reason: OverwriteReason) -> UpdateSkillResult {
    let mut held = held_over_local_edits(store, id, &["notes.md"]);
    held.overwrite_reason = Some(reason);
    held.attempted.decided = decide(store, id);
    held
}

#[test]
fn an_update_decided_before_the_app_stopped_logs_its_row_when_the_library_next_opens() {
    let lib = library();
    add_git_skill(&lib.store, "a");
    {
        let app = SkillStore::new(&lib.db_path).unwrap();
        let held = decided_hold(&app, "a", OverwriteReason::LocalChanges);
        journal_decided(&app, "git", &held);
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
    assert!(!journal_file(&lib).exists());
}

#[test]
fn an_update_logs_its_decided_row_once_with_the_reason_refined_off_the_lock() {
    let lib = library();
    add_git_skill(&lib.store, "a");
    let mut held = decided_hold(&lib.store, "a", OverwriteReason::BaselineNotBackfilled);
    journal_decided(&lib.store, "git", &held);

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
    assert!(!journal_file(&lib).exists());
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
        journal_decided(&app, "git", &held);
        let refusing = refuse_rows(&lib, "update");
        cmd::log_update_outcome(&app, "a", "git", Ok(&held), None);
        refusing.execute_batch("DROP TRIGGER refuse_rows;").unwrap();
        assert!(update_rows(&lib.store).is_empty());
    }

    let rows = update_rows(&lib.store);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert!(details(&rows)[0].contains("(local_changes)"), "{rows:?}");
    assert!(!journal_file(&lib).exists());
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
