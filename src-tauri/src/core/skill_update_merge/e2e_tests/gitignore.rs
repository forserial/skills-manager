//! sm-21g end to end: a skill's own `.gitignore` rules, and the files they
//! keep out of the library backup, through updates, unattended updates and
//! reinstalls, checked against what a real library backup commits.
//!
//! Every private file holds [`SENTINEL`]; no commit, error or pending
//! merge may ever hold it.

use super::*;
use crate::core::error::AppError;
use crate::core::fork_files::{self, ForkConcern};
use crate::core::git_backup;
use crate::core::scenario_service;
use crate::core::skill_store::SkillTargetRecord;
use crate::core::sync_engine::{self, ReplacePolicy, SyncMode};

const SENTINEL: &[u8] = b"TOP_SECRET_PRIVATE_SENTINEL\n";
const SENTINEL_TEXT: &str = "TOP_SECRET_PRIVATE_SENTINEL";

/// An update nobody watches: the auto-updater's and batch update's mode.
fn unattended(store: &SkillStore, id: &str) -> Result<UpdateSkillResult, AppError> {
    cmd::update_git_skill_with(store, id, None, None, None, MergeMode::Never)
}

/// A person's update, which may be refused.
fn try_update(store: &SkillStore, id: &str) -> Result<UpdateSkillResult, AppError> {
    cmd::update_git_skill_with(store, id, None, None, None, MergeMode::WhenLocallyChanged)
}

/// Make the library a backup repository, as turning backups on does.
fn start_backup() {
    git_backup::init_repo(&central_repo::skills_dir(), "test-device").unwrap();
}

/// Back the library up, as the scheduled backup does.
fn back_up() {
    match git_backup::commit_all(&central_repo::skills_dir(), "backup") {
        Ok(()) => {}
        Err(err) if err.to_string().contains("Nothing to commit") => {}
        Err(err) => panic!("backup failed: {err:#}"),
    }
}

/// No commit of the backup ever held `path` or the sentinel.
fn assert_never_backed_up(path: &str) {
    let lib = central_repo::skills_dir();
    let names = git_in(&lib, &["log", "--all", "--name-only", "--format="]);
    assert!(
        !names.lines().any(|name| name.ends_with(path)),
        "{path} was backed up:\n{names}"
    );
    let patches = git_in(&lib, &["log", "--all", "-p", "--text"]);
    assert!(
        !patches.contains(SENTINEL_TEXT),
        "a backup holds the private file"
    );
}

/// No file kept for a pending merge holds the sentinel.
fn assert_no_private_bytes_pending() {
    let pending = central_repo::base_dir().join("pending-merges");
    for file in walkdir::WalkDir::new(&pending)
        .into_iter()
        .flatten()
        .filter(|entry| entry.file_type().is_file())
    {
        let bytes = fs::read(file.path()).unwrap();
        assert!(
            !String::from_utf8_lossy(&bytes).contains(SENTINEL_TEXT),
            "{} holds the private file",
            file.path().display()
        );
    }
}

/// No merge left its folder behind.
fn assert_no_merge_folders() {
    let staging = central_repo::base_dir().join(".merge-staging");
    let left: Vec<PathBuf> = fs::read_dir(&staging)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

/// A folder's permission bits, where the platform has them.
#[cfg(unix)]
fn mode_of(path: &Path) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    Some(fs::metadata(path).unwrap().permissions().mode() & 0o777)
}

#[cfg(not(unix))]
fn mode_of(_path: &Path) -> Option<u32> {
    None
}

fn refusal_message(result: Result<UpdateSkillResult, AppError>) -> String {
    let message = match result {
        Ok(result) => panic!("expected a refusal, got {:?}", result.merge),
        Err(err) => err.message,
    };
    assert!(!message.contains(SENTINEL_TEXT), "{message}");
    message
}

/// The `.gitignore` texts the baseline recorded, by path.
fn recorded_rules(id: &str) -> Vec<(String, Option<String>)> {
    baseline::load_record(id)
        .unwrap()
        .unwrap()
        .gitignores
        .expect("the baseline records the .gitignore files")
        .into_iter()
        .map(|file| (file.path, file.text))
        .collect()
}

fn rules(path: &str, text: &[u8]) -> Vec<(String, Option<String>)> {
    vec![(
        path.to_string(),
        Some(String::from_utf8(text.to_vec()).unwrap()),
    )]
}

/// Rewrite the baseline as a release before sm-21g wrote it: without the
/// `.gitignore` files.
fn make_legacy(id: &str) {
    let path = fork_files::path_for(ForkConcern::Baseline, id).unwrap();
    let mut json: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    json.as_object_mut().unwrap().remove("gitignores").unwrap();
    fs::write(&path, serde_json::to_vec_pretty(&json).unwrap()).unwrap();
    assert!(baseline::load_record(id)
        .unwrap()
        .unwrap()
        .gitignores
        .is_none());
}

/// Point the baseline at a revision upstream never had, so the update cannot
/// fetch the base of a legacy baseline and falls back to comparing rules.
fn lose_legacy_base(id: &str) {
    let path = fork_files::path_for(ForkConcern::Baseline, id).unwrap();
    let mut json: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    json["revision"] = serde_json::Value::String("1".repeat(40));
    fs::write(&path, serde_json::to_vec_pretty(&json).unwrap()).unwrap();
}

fn overwritten(result: &UpdateSkillResult) -> Vec<&str> {
    result
        .pending_overwrites
        .iter()
        .map(|overwrite| overwrite.path.as_str())
        .collect()
}

/// Deploy the library copy of `id` as a copy at `target`, recorded as the
/// sync does.
fn deploy_copy(store: &SkillStore, id: &str, target: &Path) -> SkillTargetRecord {
    deploy_copy_for(store, id, "claude_code", target)
}

/// [`deploy_copy`] for `tool`: a skill has one copy per tool.
fn deploy_copy_for(store: &SkillStore, id: &str, tool: &str, target: &Path) -> SkillTargetRecord {
    let skill = store.get_skill_by_id(id).unwrap().unwrap();
    sync_engine::sync_skill(
        Path::new(&skill.central_path),
        target,
        SyncMode::Copy,
        ReplacePolicy::NoClobber,
    )
    .unwrap();
    let record = SkillTargetRecord {
        id: format!("copy-target-{tool}"),
        skill_id: id.to_string(),
        tool: tool.to_string(),
        target_path: target.display().to_string(),
        mode: "copy".to_string(),
        status: "ok".to_string(),
        synced_at: Some(1),
        last_error: None,
        source_hash: skill.content_hash.clone(),
    };
    store.insert_target(&record).unwrap();
    record
}

/// Whether the recorded copy of `id` counts as current, so a resync skips it.
fn copy_is_current(store: &SkillStore, id: &str) -> bool {
    let skill = store.get_skill_by_id(id).unwrap().unwrap();
    let target = store.get_targets_for_skill(id).unwrap().remove(0);
    scenario_service::recorded_target_is_current(
        Some(&target),
        Path::new(&skill.central_path),
        Path::new(&target.target_path),
        SyncMode::Copy,
        skill.content_hash.as_deref(),
    )
}

// ── 1. an unattended update holds an edited `.gitignore` ──

#[test]
fn an_unattended_update_holds_added_rules_before_any_private_file_exists() {
    run_probe("gitignore::unattended_probe", None);
}

#[test]
#[ignore = "run by an_unattended_update_holds_added_rules_before_any_private_file_exists"]
fn unattended_probe() {
    let Some(root) = probe_root() else { return };
    let repo = test_repo();
    let up = Upstream::new(
        &root,
        "up",
        &[(".gitignore", b"dist/\n"), ("notes.md", b"v1\n")],
    );
    let (id, dest) = install(&repo.store, &up, "demo");
    start_backup();
    // The owner keeps a file out of the backup before writing it.
    write(&dest, ".gitignore", b"dist/\nprivate.md\n");
    up.commit(&[("notes.md", b"v2\n")], &[]);

    let held = unattended(&repo.store, &id).unwrap();
    assert!(held.is_held());
    assert!(held.merge.is_none(), "unattended updates never merge");
    assert_eq!(overwritten(&held), vec![".gitignore"]);
    assert_eq!(read(&dest, ".gitignore").unwrap(), b"dist/\nprivate.md\n");
    assert_eq!(read(&dest, "notes.md").unwrap(), b"v1\n");

    write(&dest, "private.md", SENTINEL);
    back_up();
    assert_never_backed_up("private.md");
}

// ── 2. merged updates keep the owner's rules, back to back ──

const RULES: &[u8] = b"node_modules/\ndist/\n*.log\n.cache/\n";
const OWNER_RULES: &[u8] = b"private.md\nnode_modules/\ndist/\n*.log\n.cache/\n";
const RULES_V2: &[u8] = b"node_modules/\ndist/\n*.log\n.cache/\nbuild/\n";
const OWNER_RULES_V2: &[u8] = b"private.md\nnode_modules/\ndist/\n*.log\n.cache/\nbuild/\n";

#[test]
fn merged_updates_keep_the_owners_rules_and_the_backup_never_holds_the_file() {
    run_probe("gitignore::merged_probe", None);
}

#[test]
#[ignore = "run by merged_updates_keep_the_owners_rules_and_the_backup_never_holds_the_file"]
fn merged_probe() {
    let Some(root) = probe_root() else { return };
    let repo = test_repo();
    let up = Upstream::new(&root, "up", &[(".gitignore", RULES), ("notes.md", b"v1\n")]);
    let (id, dest) = install(&repo.store, &up, "demo");
    start_backup();
    write(&dest, ".gitignore", OWNER_RULES);
    write(&dest, "private.md", SENTINEL);
    back_up();

    // (a) Upstream changes SKILL.md.
    let skill_md: &[u8] = b"---\nname: demo\n---\nA better demo skill.\n";
    up.commit(&[("SKILL.md", skill_md)], &[]);
    let first = update(&repo.store, &id, None);
    assert!(!first.is_held(), "{:?}", first.merge);
    assert!(first.pending_removals.is_empty() && first.pending_overwrites.is_empty());
    assert_eq!(read(&dest, "SKILL.md").unwrap(), skill_md);
    assert_eq!(read(&dest, ".gitignore").unwrap(), OWNER_RULES);
    assert_eq!(read(&dest, "private.md").unwrap(), SENTINEL);
    assert!(first
        .merge
        .unwrap()
        .kept_local
        .contains(&".gitignore".to_string()));
    assert_eq!(
        recorded_rules(&id),
        rules(".gitignore", RULES),
        "upstream's, not the merge"
    );
    back_up();

    // (b) Upstream adds a rule away from the owner's.
    let rev = up.commit(&[(".gitignore", RULES_V2)], &[]);
    let second = update(&repo.store, &id, None);
    assert!(!second.is_held(), "{:?}", second.merge);
    assert!(second.content_changed);
    assert_eq!(second.merge.unwrap().merged, vec![".gitignore"]);
    assert_eq!(read(&dest, ".gitignore").unwrap(), OWNER_RULES_V2);
    assert_eq!(read(&dest, "private.md").unwrap(), SENTINEL);
    assert_eq!(baseline::load(&id).unwrap().unwrap().revision, rev);
    assert_eq!(recorded_rules(&id), rules(".gitignore", RULES_V2));
    back_up();

    assert_never_backed_up("private.md");
    no_staged_leftovers();
}

// ── 3. conflicts, exposure, collisions and `.gitignore`-only changes ──

/// An installed skill whose owner added `private.md` to upstream's rules
/// `upstream_rules` and wrote it.
fn customized(
    root: &Path,
    repo: &TestRepo,
    upstream_rules: &[u8],
    owner_rules: &[u8],
) -> (Upstream, String, PathBuf) {
    let up = Upstream::new(
        root,
        "up",
        &[(".gitignore", upstream_rules), ("notes.md", b"v1\n")],
    );
    let (id, dest) = install(&repo.store, &up, "demo");
    write(&dest, ".gitignore", owner_rules);
    write(&dest, "private.md", SENTINEL);
    (up, id, dest)
}

#[test]
fn clashing_rule_edits_hold_with_the_recorded_rules_as_base() {
    run_probe("gitignore::overlapping_probe", None);
}

#[test]
#[ignore = "run by clashing_rule_edits_hold_with_the_recorded_rules_as_base"]
fn overlapping_probe() {
    let Some(root) = probe_root() else { return };
    let repo = test_repo();
    let (up, id, dest) = customized(&root, &repo, b"dist/\n", b"dist/\nprivate.md\n");
    up.commit(&[(".gitignore", b"dist/\nbuild/\n")], &[]);
    let before = snapshot(&dest);

    let result = update(&repo.store, &id, None);
    assert!(result.is_held());
    assert_eq!(
        conflict_kinds(&result),
        vec![(".gitignore".to_string(), ConflictKind::Text)]
    );
    assert_eq!(snapshot(&dest), before, "a held merge changes nothing");
    assert!(pending::load(&id).unwrap().is_some());
    let versions = pending::versions_dir(&id, ".gitignore").unwrap();
    let kept: Vec<Vec<u8>> = fs::read_dir(&versions)
        .unwrap()
        .map(|entry| fs::read(entry.unwrap().path()).unwrap())
        .collect();
    assert!(
        kept.contains(&b"dist/\n".to_vec()),
        "the recorded rules are the base"
    );
    assert_no_private_bytes_pending();
    no_staged_leftovers();
}

#[test]
fn rules_that_would_uncover_a_private_file_stop_the_update() {
    run_probe("gitignore::weakening_probe", None);
}

#[test]
#[ignore = "run by rules_that_would_uncover_a_private_file_stop_the_update"]
fn weakening_probe() {
    let Some(root) = probe_root() else { return };
    let repo = test_repo();
    let (up, id, dest) = customized(
        &root,
        &repo,
        b"dist/\n*.log\n",
        b"private.md\ndist/\n*.log\n",
    );
    start_backup();
    back_up();
    up.commit(&[(".gitignore", b"dist/\n*.log\n!*.md\n")], &[]);
    let before = snapshot(&dest);

    let message = refusal_message(try_update(&repo.store, &id));
    assert!(message.starts_with("Update stopped"), "{message}");
    assert!(
        message.contains(
            "would no longer keep files that no backup holds out of the backup: private.md"
        ),
        "{message}"
    );
    assert_eq!(snapshot(&dest), before);
    assert!(pending::load(&id).unwrap().is_none());
    assert_no_merge_folders();

    // Unattended, the edited rules hold the update instead.
    let held = unattended(&repo.store, &id).unwrap();
    assert!(held.is_held());
    assert!(overwritten(&held).contains(&".gitignore"));
    assert_eq!(snapshot(&dest), before);

    back_up();
    assert_never_backed_up("private.md");
    assert_no_private_bytes_pending();
    no_staged_leftovers();
}

#[test]
fn upstream_tracking_a_private_path_stops_the_update() {
    run_probe("gitignore::collision_probe", None);
}

#[test]
#[ignore = "run by upstream_tracking_a_private_path_stops_the_update"]
fn collision_probe() {
    let Some(root) = probe_root() else { return };
    let repo = test_repo();
    let (up, id, dest) = customized(&root, &repo, b"dist/\n", b"dist/\nprivate.md\n");
    up.commit(&[("private.md", b"upstream's own notes\n")], &[]);
    let before = snapshot(&dest);

    for attempt in [try_update(&repo.store, &id), unattended(&repo.store, &id)] {
        let message = refusal_message(attempt);
        assert!(
            message.contains("would replace files that no backup holds: private.md"),
            "{message}"
        );
    }
    assert_eq!(snapshot(&dest), before);
    assert!(
        pending::load(&id).unwrap().is_none(),
        "no copy kept for a merge"
    );
    assert_no_private_bytes_pending();
    no_staged_leftovers();
}

/// Codex #9: the same bytes at the private path, with rules that no longer
/// ignore it, would have made the next backup commit the file.
#[test]
fn upstream_tracking_a_private_path_with_the_same_bytes_stops_the_update() {
    run_probe("gitignore::same_bytes_probe", None);
}

#[test]
#[ignore = "run by upstream_tracking_a_private_path_with_the_same_bytes_stops_the_update"]
fn same_bytes_probe() {
    let Some(root) = probe_root() else { return };
    let repo = test_repo();
    let (up, id, dest) = customized(&root, &repo, b"dist/\n", b"dist/\nprivate.md\n");
    start_backup();
    back_up();
    up.commit(
        &[
            (".gitignore", b"dist/\n!private.md\n"),
            ("private.md", SENTINEL),
        ],
        &[],
    );
    let before = snapshot(&dest);

    for attempt in [try_update(&repo.store, &id), unattended(&repo.store, &id)] {
        let message = refusal_message(attempt);
        assert!(
            message.contains("would replace files that no backup holds: private.md"),
            "{message}"
        );
    }
    assert_eq!(snapshot(&dest), before);
    assert_no_merge_folders();
    back_up();
    assert_never_backed_up("private.md");
    assert_no_private_bytes_pending();
    no_staged_leftovers();
}

/// Codex #11: the merge copies the private file, so it is built in a folder
/// of the app's that only this user can open, gone with the merge.
#[test]
fn a_merge_is_built_in_a_private_folder_that_goes_with_it() {
    run_probe("gitignore::staging_probe", None);
}

#[test]
#[ignore = "run by a_merge_is_built_in_a_private_folder_that_goes_with_it"]
fn staging_probe() {
    let Some(root) = probe_root() else { return };
    let repo = test_repo();
    let (up, id, _dest) = customized(&root, &repo, b"dist/\n", b"dist/\nprivate.md\n");
    let rev = up.commit(&[("notes.md", b"v2\n")], &[]);
    let skill = repo.store.get_skill_by_id(&id).unwrap().unwrap();
    let checkout =
        git_fetcher::clone_repo_ref_scoped(&up.url, None, None, None, None, None).unwrap();
    git_fetcher::checkout_revision(&checkout, &rev).unwrap();

    let prepared = prepare(&repo.store, &skill, &checkout, &rev, None)
        .unwrap()
        .expect("a merge");
    let folder = prepared.root.clone();
    assert!(folder.starts_with(central_repo::base_dir().join(".merge-staging")));
    assert_eq!(read(prepared.merged_dir(), "private.md").unwrap(), SENTINEL);
    if let Some(mode) = mode_of(&folder) {
        assert_eq!(mode, 0o700);
    }
    drop(prepared);
    git_fetcher::cleanup_temp(&checkout);
    assert!(!folder.exists());
    assert_no_merge_folders();
}

#[test]
fn an_upstream_change_to_gitignore_alone_is_applied() {
    run_probe("gitignore::ignore_only_probe", None);
}

#[test]
#[ignore = "run by an_upstream_change_to_gitignore_alone_is_applied"]
fn ignore_only_probe() {
    let Some(root) = probe_root() else { return };
    let repo = test_repo();
    let up = Upstream::new(
        &root,
        "up",
        &[(".gitignore", b"dist/\n"), ("notes.md", b"v1\n")],
    );
    let (id, dest) = install(&repo.store, &up, "demo");
    let target = root.join("agent/demo");
    deploy_copy(&repo.store, &id, &target);
    let rev = up.commit(&[(".gitignore", b"dist/\nbuild/\n")], &[]);

    let result = unattended(&repo.store, &id).unwrap();
    assert!(result.content_changed, "not skipped as up to date");
    assert!(!result.is_held());
    assert_eq!(read(&dest, ".gitignore").unwrap(), b"dist/\nbuild/\n");
    assert_eq!(baseline::load(&id).unwrap().unwrap().revision, rev);
    assert_eq!(recorded_rules(&id), rules(".gitignore", b"dist/\nbuild/\n"));
    assert_eq!(
        read(&target, ".gitignore").unwrap(),
        b"dist/\nbuild/\n",
        "the copy follows"
    );
    assert!(copy_is_current(&repo.store, &id));

    let again = unattended(&repo.store, &id).unwrap();
    assert!(
        !again.content_changed && !again.is_held(),
        "nothing new is a clean no-op"
    );
}

/// Codex #21: the content hash leaves `.gitignore` out, so after an update
/// that changed only the rules stopped while refreshing the copies, a retry
/// still finds the copies that are behind, while upstream has nothing new. A
/// copy whose rules were edited where it is deployed keeps them.
#[test]
fn a_copy_an_update_could_not_refresh_gets_the_new_rules_on_retry() {
    run_probe("gitignore::copy_retry_probe", None);
}

#[test]
#[ignore = "run by a_copy_an_update_could_not_refresh_gets_the_new_rules_on_retry"]
fn copy_retry_probe() {
    let Some(root) = probe_root() else { return };
    let repo = test_repo();
    let up = Upstream::new(
        &root,
        "up",
        &[(".gitignore", b"dist/\n"), ("notes.md", b"v1\n")],
    );
    let (id, dest) = install(&repo.store, &up, "demo");
    let first = root.join("claude/demo");
    let second = root.join("codex/demo");
    let edited = root.join("cursor/demo");
    deploy_copy_for(&repo.store, &id, "claude_code", &first);
    deploy_copy_for(&repo.store, &id, "codex", &second);
    deploy_copy_for(&repo.store, &id, "cursor", &edited);
    write(&edited, ".gitignore", b"dist/\nmine/\n");
    up.commit(&[(".gitignore", b"dist/\nbuild/\n")], &[]);

    // A file stands where the second copy was, so it cannot be rewritten.
    let moved_aside = root.join("codex/demo-aside");
    fs::rename(&second, &moved_aside).unwrap();
    fs::write(&second, b"not a folder\n").unwrap();
    let held = unattended(&repo.store, &id).unwrap();
    let approval = held.removal_approval.expect("held for approval");
    let failed = cmd::update_git_skill_with(
        &repo.store,
        &id,
        None,
        None,
        Some(&approval),
        MergeMode::Never,
    );
    assert!(failed.is_err());
    assert_eq!(read(&dest, ".gitignore").unwrap(), b"dist/\nbuild/\n");
    assert!(!baseline::replaced_ignore_files(&id).unwrap().is_empty());

    fs::remove_file(&second).unwrap();
    fs::rename(&moved_aside, &second).unwrap();
    let retried = unattended(&repo.store, &id).unwrap();
    assert!(!retried.is_held());
    for copy in [&first, &second] {
        assert_eq!(read(copy, ".gitignore").unwrap(), b"dist/\nbuild/\n");
    }
    assert_eq!(read(&edited, ".gitignore").unwrap(), b"dist/\nmine/\n");
    assert!(baseline::replaced_ignore_files(&id).unwrap().is_empty());
}

/// Codex #22: deleting a `.gitignore` from a deployed copy is an edit there.
/// Rewriting the copy for an update would bring the file back, so the update
/// asks first.
#[test]
fn a_gitignore_deleted_from_a_copy_is_not_brought_back_unasked() {
    run_probe("gitignore::deleted_in_copy_probe", None);
}

#[test]
#[ignore = "run by a_gitignore_deleted_from_a_copy_is_not_brought_back_unasked"]
fn deleted_in_copy_probe() {
    let Some(root) = probe_root() else { return };
    let repo = test_repo();
    let up = Upstream::new(
        &root,
        "up",
        &[(".gitignore", b"dist/\n"), ("notes.md", b"v1\n")],
    );
    let (id, _dest) = install(&repo.store, &up, "demo");
    let target = root.join("agent/demo");
    let copy = deploy_copy(&repo.store, &id, &target);
    fs::remove_file(target.join(".gitignore")).unwrap();
    up.commit(&[("notes.md", b"v2\n")], &[]);

    let held = unattended(&repo.store, &id).unwrap();
    assert!(held.is_held());
    let listed: Vec<(&str, &str)> = held
        .pending_removals
        .iter()
        .map(|removal| (removal.location.as_str(), removal.path.as_str()))
        .collect();
    assert_eq!(listed, vec![(copy.tool.as_str(), ".gitignore")]);
    assert_eq!(read(&target, ".gitignore"), None);
    assert_eq!(read(&target, "notes.md").unwrap(), b"v1\n");
}

/// Codex #22: an update that stopped after the library took the new version
/// leaves its copies behind. Its retry has no new version to stage and
/// rewrites them from the library, which would bring back a `.gitignore`
/// deleted from one, so it asks first too.
#[test]
fn a_retry_does_not_bring_back_a_gitignore_deleted_from_a_copy_unasked() {
    run_probe("gitignore::deleted_in_copy_retry_probe", None);
}

#[test]
#[ignore = "run by a_retry_does_not_bring_back_a_gitignore_deleted_from_a_copy_unasked"]
fn deleted_in_copy_retry_probe() {
    let Some(root) = probe_root() else { return };
    let repo = test_repo();
    let up = Upstream::new(
        &root,
        "up",
        &[(".gitignore", b"dist/\n"), ("notes.md", b"v1\n")],
    );
    let (id, dest) = install(&repo.store, &up, "demo");
    let target = root.join("agent/demo");
    let copy = deploy_copy(&repo.store, &id, &target);
    up.commit(&[("notes.md", b"v2\n")], &[]);

    // A file stands where the copy was, so it cannot be rewritten.
    let moved_aside = root.join("agent/demo-aside");
    fs::rename(&target, &moved_aside).unwrap();
    fs::write(&target, b"not a folder\n").unwrap();
    let held = unattended(&repo.store, &id).unwrap();
    let approval = held.removal_approval.expect("held for approval");
    let failed = cmd::update_git_skill_with(
        &repo.store,
        &id,
        None,
        None,
        Some(&approval),
        MergeMode::Never,
    );
    assert!(failed.is_err());
    assert_eq!(read(&dest, "notes.md").unwrap(), b"v2\n");
    fs::remove_file(&target).unwrap();
    fs::rename(&moved_aside, &target).unwrap();
    fs::remove_file(target.join(".gitignore")).unwrap();

    let held = unattended(&repo.store, &id).unwrap();
    assert!(held.is_held());
    let listed: Vec<(&str, &str)> = held
        .pending_removals
        .iter()
        .map(|removal| (removal.location.as_str(), removal.path.as_str()))
        .collect();
    assert_eq!(listed, vec![(copy.tool.as_str(), ".gitignore")]);
    assert_eq!(read(&target, ".gitignore"), None);
    assert_eq!(read(&target, "notes.md").unwrap(), b"v1\n");

    let approval = held.removal_approval.expect("held for approval");
    let approved = cmd::update_git_skill_with(
        &repo.store,
        &id,
        None,
        None,
        Some(&approval),
        MergeMode::Never,
    )
    .unwrap();
    assert!(!approved.is_held());
    assert_eq!(read(&target, ".gitignore").unwrap(), b"dist/\n");
    assert_eq!(read(&target, "notes.md").unwrap(), b"v2\n");
}

// ── 4. baselines from before `.gitignore` was recorded ──

#[test]
fn a_legacy_baseline_leaves_an_untouched_skill_clean() {
    run_probe("gitignore::legacy_probe", None);
}

#[test]
#[ignore = "run by a_legacy_baseline_leaves_an_untouched_skill_clean"]
fn legacy_probe() {
    let Some(root) = probe_root() else { return };
    let repo = test_repo();
    let up = Upstream::new(
        &root,
        "up",
        &[(".gitignore", b"dist/\n"), ("notes.md", b"v1\n")],
    );
    let (id, dest) = install(&repo.store, &up, "demo");
    deploy_copy(&repo.store, &id, &root.join("agent/demo"));
    make_legacy(&id);

    let skill = repo.store.get_skill_by_id(&id).unwrap().unwrap();
    let changes = baseline::local_changes(&repo.store, &skill).unwrap();
    assert_eq!(changes.state, baseline::LocalState::Clean, "not Edited");
    assert!(copy_is_current(&repo.store, &id));

    // Upstream changes its rules too: taken, as the skill never changed them.
    up.commit(
        &[("notes.md", b"v2\n"), (".gitignore", b"dist/\nbuild/\n")],
        &[],
    );
    let result = update(&repo.store, &id, None);
    assert!(!result.is_held(), "{:?}", result.merge);
    assert!(
        conflict_kinds(&result).is_empty(),
        "no AddAdd on .gitignore"
    );
    assert!(result.pending_overwrites.is_empty());
    assert_eq!(read(&dest, "notes.md").unwrap(), b"v2\n");
    assert_eq!(read(&dest, ".gitignore").unwrap(), b"dist/\nbuild/\n");
    assert_eq!(
        recorded_rules(&id),
        rules(".gitignore", b"dist/\nbuild/\n"),
        "recorded from now on"
    );
    assert_eq!(
        read(&root.join("agent/demo"), ".gitignore").unwrap(),
        b"dist/\nbuild/\n"
    );
    assert!(copy_is_current(&repo.store, &id));
}

/// Codex #20: the content hash leaves `.gitignore` out, so a baseline from
/// before it was recorded cannot show that upstream changed only its rules.
/// A local edit elsewhere must not make the update a no-op that takes the
/// revision.
#[test]
fn a_legacy_baseline_holds_an_upstream_change_to_gitignore_alone() {
    run_probe("gitignore::legacy_ignore_only_probe", None);
}

#[test]
#[ignore = "run by a_legacy_baseline_holds_an_upstream_change_to_gitignore_alone"]
fn legacy_ignore_only_probe() {
    let Some(root) = probe_root() else { return };
    let repo = test_repo();
    let up = Upstream::new(
        &root,
        "up",
        &[(".gitignore", b"dist/\n"), ("notes.md", b"v1\n")],
    );
    let (id, dest) = install(&repo.store, &up, "demo");
    make_legacy(&id);
    let installed_revision = repo
        .store
        .get_skill_by_id(&id)
        .unwrap()
        .unwrap()
        .source_revision;
    write(&dest, "notes.md", b"v1, edited\n");
    up.commit(&[(".gitignore", b"dist/\nbuild/\n")], &[]);

    let held = unattended(&repo.store, &id).unwrap();
    assert!(held.is_held(), "not taken as up to date");
    assert!(overwritten(&held).contains(&".gitignore"));
    let skill = repo.store.get_skill_by_id(&id).unwrap().unwrap();
    assert_eq!(skill.source_revision, installed_revision);
    assert_eq!(read(&dest, ".gitignore").unwrap(), b"dist/\n");
    assert_eq!(read(&dest, "notes.md").unwrap(), b"v1, edited\n");
}

#[test]
fn a_legacy_baseline_protects_customized_rules() {
    run_probe("gitignore::legacy_customized_probe", None);
}

#[test]
#[ignore = "run by a_legacy_baseline_protects_customized_rules"]
fn legacy_customized_probe() {
    let Some(root) = probe_root() else { return };
    let repo = test_repo();
    let up = Upstream::new(
        &root,
        "up",
        &[(".gitignore", b"dist/\n"), ("notes.md", b"v1\n")],
    );
    let (id, dest) = install(&repo.store, &up, "demo");
    make_legacy(&id);
    write(&dest, ".gitignore", b"dist/\nprivate.md\n");
    up.commit(&[("notes.md", b"v2\n")], &[]);

    // Unattended: held, the rules listed as an overwrite.
    let held = unattended(&repo.store, &id).unwrap();
    assert!(held.is_held());
    assert_eq!(overwritten(&held), vec![".gitignore"]);
    assert_eq!(read(&dest, ".gitignore").unwrap(), b"dist/\nprivate.md\n");

    // A person's update keeps them: they have every rule of upstream's.
    let result = update(&repo.store, &id, None);
    assert!(!result.is_held(), "{:?}", result.merge);
    assert_eq!(result.merge.unwrap().kept_local, vec![".gitignore"]);
    assert_eq!(read(&dest, ".gitignore").unwrap(), b"dist/\nprivate.md\n");
    assert_eq!(read(&dest, "notes.md").unwrap(), b"v2\n");
    assert_eq!(recorded_rules(&id), rules(".gitignore", b"dist/\n"));

    // From now on they are the owner's edit against a recorded base.
    write(&dest, "private.md", SENTINEL);
    up.commit(&[(".gitignore", b"build/\n")], &[]);
    let result = update(&repo.store, &id, None);
    assert!(result.is_held());
    assert_eq!(
        conflict_kinds(&result),
        vec![(".gitignore".to_string(), ConflictKind::Text)]
    );
    assert_eq!(read(&dest, ".gitignore").unwrap(), b"dist/\nprivate.md\n");
    assert_no_private_bytes_pending();
}

#[test]
fn a_legacy_baseline_merges_against_upstreams_rules_at_its_revision() {
    run_probe("gitignore::legacy_base_probe", None);
}

#[test]
#[ignore = "run by a_legacy_baseline_merges_against_upstreams_rules_at_its_revision"]
fn legacy_base_probe() {
    let Some(root) = probe_root() else { return };
    let repo = test_repo();
    let up = Upstream::new(
        &root,
        "up",
        &[(".gitignore", b"dist/\n"), ("notes.md", b"v1\n")],
    );
    let (id, dest) = install(&repo.store, &up, "demo");
    make_legacy(&id);
    // The owner replaced upstream's rule; upstream added one beside it.
    write(&dest, ".gitignore", b"private.md\n");
    up.commit(&[(".gitignore", b"dist/\nbuild/\n")], &[]);

    // Against the fetched base this is a clash of edits, not two additions.
    let result = update(&repo.store, &id, None);
    assert!(result.is_held());
    assert_eq!(
        conflict_kinds(&result),
        vec![(".gitignore".to_string(), ConflictKind::Text)]
    );
    assert_eq!(read(&dest, ".gitignore").unwrap(), b"private.md\n");
    let versions = pending::versions_dir(&id, ".gitignore").unwrap();
    let kept: Vec<Vec<u8>> = fs::read_dir(&versions)
        .unwrap()
        .map(|entry| fs::read(entry.unwrap().path()).unwrap())
        .collect();
    assert!(
        kept.contains(&b"dist/\n".to_vec()),
        "the fetched rules are the base"
    );
}

/// Codex #12, AGY MINOR-6: with no base to merge against, the owner's
/// rules are kept only when they have every rule of upstream's in order; an
/// exception upstream added never counts as one they have.
#[test]
fn a_legacy_baseline_without_a_base_holds_an_exception_against_the_owners_rule() {
    run_probe("gitignore::legacy_exception_probe", None);
}

#[test]
#[ignore = "run by a_legacy_baseline_without_a_base_holds_an_exception_against_the_owners_rule"]
fn legacy_exception_probe() {
    let Some(root) = probe_root() else { return };
    for (n, incoming) in [&b"private.md\n!private.md\n"[..], b"private.md\n!*.md\n"]
        .into_iter()
        .enumerate()
    {
        let repo = test_repo();
        let up = Upstream::new(
            &root,
            &format!("up-{n}"),
            &[(".gitignore", b"dist/\n"), ("notes.md", b"v1\n")],
        );
        let (id, dest) = install(&repo.store, &up, "demo");
        start_backup();
        make_legacy(&id);
        lose_legacy_base(&id);
        write(&dest, ".gitignore", b"private.md\n");
        up.commit(&[(".gitignore", incoming)], &[]);

        let held = update(&repo.store, &id, None);
        assert!(held.is_held(), "{:?}", held.merge);
        assert_eq!(
            conflict_kinds(&held),
            vec![(".gitignore".to_string(), ConflictKind::AddedBoth)]
        );
        assert!(unattended(&repo.store, &id).unwrap().is_held());
        assert_eq!(read(&dest, ".gitignore").unwrap(), b"private.md\n");

        write(&dest, "private.md", SENTINEL);
        back_up();
        assert_never_backed_up("private.md");
    }
}

// ── reinstall ──

#[test]
fn a_reinstall_over_private_rules_and_files_stops() {
    let repo = test_repo();
    let source = repo._tmp.path().join("source");
    write(&source, "SKILL.md", b"---\nname: demo\n---\n");
    write(&source, ".gitignore", b"dist/\n");
    let dest = central_repo::skills_dir().join("demo");
    installer::install_skill_dir_to_destination(&source, "demo", &dest).unwrap();
    write(&dest, ".gitignore", b"dist/\nprivate.md\n");
    write(&dest, "private.md", SENTINEL);
    let before = snapshot(&dest);

    let reinstall = || installer::install_skill_dir_to_destination(&source, "demo", &dest);
    let message = reinstall().err().expect("refused").to_string();
    assert!(message.starts_with("Reinstall stopped"), "{message}");
    assert!(
        message.contains(".gitignore") && !message.contains(SENTINEL_TEXT),
        "{message}"
    );
    assert_eq!(snapshot(&dest), before);

    // With the rules in the new version, the private file still stops it.
    write(&source, ".gitignore", b"dist/\nprivate.md\n");
    let message = reinstall().err().expect("refused").to_string();
    assert!(
        message.contains("replace or remove files that no backup holds: private.md"),
        "{message}"
    );
    assert_eq!(snapshot(&dest), before);

    // Once the file is moved away, the reinstall goes ahead.
    fs::remove_file(dest.join("private.md")).unwrap();
    reinstall().unwrap();
    assert_eq!(read(&dest, ".gitignore").unwrap(), b"dist/\nprivate.md\n");
}

/// Codex #10: rules above the skill folder protect a file as well as its own.
#[test]
fn a_reinstall_over_a_file_only_the_library_rules_protect_stops() {
    let repo = test_repo();
    let source = repo._tmp.path().join("source");
    write(&source, "SKILL.md", b"---\nname: demo\n---\n");
    let dest = central_repo::skills_dir().join("demo");
    installer::install_skill_dir_to_destination(&source, "demo", &dest).unwrap();
    write(&central_repo::skills_dir(), ".gitignore", b"private.md\n");
    write(&dest, "private.md", SENTINEL);
    let before = snapshot(&dest);

    let message = installer::install_skill_dir_to_destination(&source, "demo", &dest)
        .err()
        .expect("refused")
        .to_string();
    assert!(
        message.contains("replace or remove files that no backup holds: private.md"),
        "{message}"
    );
    assert_eq!(snapshot(&dest), before);
}

/// Codex #12, AGY MINOR-6: before the owner writes the file their rule
/// protects, a new version whose exception cancels the rule stops; the file
/// written afterwards stays out of the backup.
#[test]
fn a_reinstall_whose_exception_cancels_the_owners_rule_stops() {
    let repo = test_repo();
    let source = repo._tmp.path().join("source");
    write(&source, "SKILL.md", b"---\nname: demo\n---\n");
    write(&source, ".gitignore", b"dist/\n");
    let dest = central_repo::skills_dir().join("demo");
    installer::install_skill_dir_to_destination(&source, "demo", &dest).unwrap();
    write(&dest, ".gitignore", b"private.md\n");
    start_backup();

    for incoming in [&b"private.md\n!private.md\n"[..], b"private.md\n!*.md\n"] {
        write(&source, ".gitignore", incoming);
        let message = installer::install_skill_dir_to_destination(&source, "demo", &dest)
            .err()
            .expect("refused")
            .to_string();
        assert!(message.starts_with("Reinstall stopped"), "{message}");
        assert_eq!(read(&dest, ".gitignore").unwrap(), b"private.md\n");
    }

    write(&dest, "private.md", SENTINEL);
    back_up();
    assert_never_backed_up("private.md");
}

/// AGY MINOR-4: the baseline tells upstream's own `.gitignore` from the
/// owner's, so a new version may drop a rule of an unmodified one.
#[test]
fn a_reinstall_may_drop_a_rule_of_upstreams_unmodified_rules() {
    run_probe("gitignore::reinstall_upstream_rules_probe", None);
}

#[test]
#[ignore = "run by a_reinstall_may_drop_a_rule_of_upstreams_unmodified_rules"]
fn reinstall_upstream_rules_probe() {
    let Some(root) = probe_root() else { return };
    let repo = test_repo();
    let up = Upstream::new(
        &root,
        "up",
        &[(".gitignore", b"dist/\nbuild/\n"), ("notes.md", b"v1\n")],
    );
    let (_id, dest) = install(&repo.store, &up, "demo");
    let source = root.join("source");
    write(&source, "SKILL.md", b"---\nname: demo\n---\n");
    write(&source, ".gitignore", b"dist/\n");

    installer::install_skill_dir_to_destination(&source, "demo", &dest).unwrap();
    assert_eq!(read(&dest, ".gitignore").unwrap(), b"dist/\n");
}

/// AGY BLOCKER-1: after a merged update the recorded content hash counts the
/// private file, and a forced re-point must still not delete or replace it.
#[test]
fn a_forced_repoint_after_a_merged_update_keeps_the_private_file() {
    run_probe("gitignore::repoint_probe", None);
}

#[test]
#[ignore = "run by a_forced_repoint_after_a_merged_update_keeps_the_private_file"]
fn repoint_probe() {
    let Some(root) = probe_root() else { return };
    let repo = test_repo();
    let (up, id, dest) = customized(&root, &repo, b"dist/\n", b"dist/\nprivate.md\n");
    up.commit(&[("notes.md", b"v2\n")], &[]);
    let merged = update(&repo.store, &id, None);
    assert!(!merged.is_held(), "{:?}", merged.merge);
    let skill = repo.store.get_skill_by_id(&id).unwrap().unwrap();
    assert_eq!(
        skill.content_hash,
        Some(crate::core::content_hash::hash_directory(&dest).unwrap()),
        "the recorded hash counts the private file"
    );
    let before = snapshot(&dest);

    let other = Upstream::new(
        &root,
        "other",
        &[
            (".gitignore", b"dist/\nprivate.md\n"),
            ("notes.md", b"v2\n"),
        ],
    );
    let repoint = || {
        cmd::set_git_source_internal(&repo.store, &id, &other.url, None, None, None, true, false)
    };
    let message = repoint().err().expect("refused").message;
    assert!(message.starts_with("Re-point stopped"), "{message}");
    assert!(
        message.contains("replace or remove files that no backup holds: private.md"),
        "{message}"
    );
    assert_eq!(snapshot(&dest), before);

    // The other source tracks its own file despite the rule.
    write(&other.dir, "private.md", b"the other source's notes\n");
    git_in(&other.dir, &["add", "-f", "private.md"]);
    git_in(&other.dir, &["commit", "-qm", "notes"]);
    let message = repoint().err().expect("refused").message;
    assert!(message.contains("private.md"), "{message}");
    assert!(!message.contains(SENTINEL_TEXT), "{message}");
    assert_eq!(snapshot(&dest), before);
}
