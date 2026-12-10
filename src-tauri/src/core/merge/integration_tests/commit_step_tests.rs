//! sm-m4g: the commit step that a full sync, a conflict resolution and a
//! snapshot restore run before they change anything. Finding nothing to commit
//! is not a failure there; a commit Git refuses always is.

use super::*;
use crate::commands::git_backup::run_sync_blocking;
use crate::core::git_credentials;

/// Check the tree out again the way Git for Windows would by default, then let
/// the app write its metadata. What remains differs from the index in line
/// endings only, and `git status` reports it as changed.
pub(super) fn leave_line_ending_only_changes(device: &Device) {
    device.activate();
    git(&device.skills, &["config", "core.autocrlf", "true"]);
    git(&device.skills, &["rm", "-r", "-q", "--cached", "."]);
    git(&device.skills, &["reset", "-q", "--hard"]);
    let schema = std::fs::read(device.skills.join(".skills-manager/schema.json")).unwrap();
    assert!(
        schema.windows(2).any(|w| w == b"\r\n"),
        "metadata is checked out in CRLF"
    );

    sync_metadata::write_all_from_db_unlocked(&device.store).unwrap();
    assert!(git_backup::has_uncommitted_changes(&device.skills).unwrap());
}

/// A and B edited the same skill, B pushed first, and A pulled: A has one
/// conflict waiting for a decision.
fn device_with_a_pending_conflict(env: &Env) -> Device {
    let (a, b) = seeded_pair(env);
    b.activate();
    b.write_skill("skill-1", "alpha", "edited on B");
    b.commit("edit on B");
    b.push();

    a.activate();
    a.write_skill("skill-1", "alpha", "edited on A");
    a.commit("edit on A");
    a.pull();
    assert_eq!(a.store.list_pending_conflicts().unwrap().len(), 1);
    a
}

/// A device whose skill reads "new content", and the snapshot tag of the
/// commit where it still read "base content".
fn device_with_an_older_snapshot(env: &Env) -> (Device, String) {
    let a = env.device_a();
    a.write_skill("skill-1", "alpha", "base content");
    a.commit("seed");
    let older = git_backup::create_snapshot_tag_unlocked(&a.skills).unwrap();
    a.write_skill("skill-1", "alpha", "new content");
    a.commit("edit");
    (a, older)
}

pub(super) fn commit_of(device: &Device, revision: &str) -> String {
    git(&device.skills, &["rev-parse", &format!("{revision}^{{commit}}")])
}

fn snapshot_tags(device: &Device) -> String {
    git(&device.skills, &["tag", "--list", "sm-v-*"])
}

// ── nothing to commit ──

#[test]
fn sync_merges_a_remote_change_over_line_ending_only_changes() {
    git_credentials::use_mock_keyring();
    let env = setup();
    let (a, b) = seeded_pair(&env);
    a.activate();
    a.write_skill("skill-1", "alpha", "edited on A");
    a.commit("edit on A");
    a.push();
    leave_line_ending_only_changes(&b);

    let outcome = run_sync_blocking(&b.store, &b.skills, "backup").unwrap();

    assert!(!outcome.committed, "{outcome:?}");
    assert!(outcome.merge.is_some(), "{outcome:?}");
    assert_eq!(b.skill_md("alpha"), "edited on A");
}

#[test]
fn resolving_a_conflict_takes_its_safety_snapshot_over_line_ending_only_changes() {
    let env = setup();
    let a = device_with_a_pending_conflict(&env);
    leave_line_ending_only_changes(&a);
    let head_before = commit_of(&a, "HEAD");

    let safety_tag =
        resolve_conflict_unlocked(&a.store, &a.skills, "skill-1", ResolveAction::UseRemote)
            .unwrap();

    assert_eq!(commit_of(&a, &safety_tag), head_before);
    assert_eq!(a.skill_md("alpha"), "edited on B");
    assert!(a.store.list_pending_conflicts().unwrap().is_empty());
}

#[test]
fn restoring_a_snapshot_takes_its_safety_snapshot_over_line_ending_only_changes() {
    let env = setup();
    let (a, older) = device_with_an_older_snapshot(&env);
    leave_line_ending_only_changes(&a);
    let head_before = commit_of(&a, "HEAD");

    let safety_tag = git_backup::restore_snapshot_version_unlocked(&a.skills, &older).unwrap();

    assert_eq!(commit_of(&a, &safety_tag), head_before);
    assert_eq!(a.skill_md("alpha"), "base content");
}

/// The Backup page's and the CLI's own commit action keep saying so when there
/// is nothing to commit.
#[test]
fn an_explicit_commit_still_reports_nothing_to_commit() {
    let env = setup();
    let (a, _) = device_with_an_older_snapshot(&env);
    let refusal = || format!("{:#}", git_backup::commit_all(&a.skills, "backup").unwrap_err());

    assert_eq!(refusal(), "Nothing to commit");
    leave_line_ending_only_changes(&a);
    assert_eq!(refusal(), "Nothing to commit");
}

// ── a refused commit ──

/// Refuses every commit and leaves the change staged.
pub(super) const REFUSING_HOOK: &str = "#!/bin/sh\necho 'refused by policy' >&2\nexit 1\n";
/// Refuses every commit and undoes the change, so the tree is clean afterwards.
/// An operation that looks at the tree to judge the error would miss it.
const UNDOING_HOOK: &str =
    "#!/bin/sh\ngit reset -q --hard\necho 'refused by policy' >&2\nexit 1\n";

pub(super) fn install_pre_commit_hook(device: &Device, script: &str) {
    let hooks = device.skills.join(".git/hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    let hook = hooks.join("pre-commit");
    std::fs::write(&hook, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    git(&device.skills, &["config", "core.hooksPath", hooks.to_str().unwrap()]);
}

/// Runs `operation` on a fresh local edit under each hook. It must fail with
/// the hook's message and leave the history and the snapshots as they were.
fn assert_refused_commit_fails<T: std::fmt::Debug>(
    device: &Device,
    operation: impl Fn() -> anyhow::Result<T>,
) {
    let head_before = commit_of(device, "HEAD");
    let tags_before = snapshot_tags(device);

    for (hook, leaves_clean_tree) in [(UNDOING_HOOK, true), (REFUSING_HOOK, false)] {
        install_pre_commit_hook(device, hook);
        device.write_skill("skill-1", "alpha", "local edit");

        let message = format!("{:#}", operation().unwrap_err());

        assert!(message.contains("refused by policy"), "{message}");
        assert_eq!(
            !git_backup::has_uncommitted_changes(&device.skills).unwrap(),
            leaves_clean_tree
        );
        assert_eq!(commit_of(device, "HEAD"), head_before);
        assert_eq!(snapshot_tags(device), tags_before);
    }
}

#[test]
fn sync_fails_when_a_hook_refuses_its_commit() {
    git_credentials::use_mock_keyring();
    let env = setup();
    let (a, b) = seeded_pair(&env);
    a.activate();
    a.write_skill("skill-1", "alpha", "edited on A");
    a.commit("edit on A");
    a.push();
    b.activate();
    // Settle B's metadata, so that the edit is all there is to commit.
    sync_metadata::write_all_from_db_unlocked(&b.store).unwrap();
    b.commit("metadata");

    assert_refused_commit_fails(&b, || run_sync_blocking(&b.store, &b.skills, "backup"));
}

#[test]
fn resolving_a_conflict_fails_when_a_hook_refuses_its_commit() {
    let env = setup();
    let a = device_with_a_pending_conflict(&env);

    assert_refused_commit_fails(&a, || {
        resolve_conflict_unlocked(&a.store, &a.skills, "skill-1", ResolveAction::UseRemote)
    });

    assert_eq!(a.store.list_pending_conflicts().unwrap().len(), 1);
}

#[test]
fn restoring_a_snapshot_fails_when_a_hook_refuses_its_commit() {
    let env = setup();
    let (a, older) = device_with_an_older_snapshot(&env);

    assert_refused_commit_fails(&a, || {
        git_backup::restore_snapshot_version_unlocked(&a.skills, &older)
    });
}
