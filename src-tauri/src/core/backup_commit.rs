//! The commit step that a sync, a conflict resolution and a snapshot restore
//! run before they change anything (sm-m4g).
//!
//! On a checkout where Git converts line endings, files can differ from the
//! index in their line endings only. `git status` lists them as changed, then
//! `git add` normalizes them and nothing is staged. That is a normal outcome of
//! the step, so it is a value here and not an error. Whether there is anything
//! to commit is decided after staging and before `git commit` runs. A tree that
//! is clean after a failed commit proves nothing: a hook can undo the change
//! and still refuse the commit.

use std::path::Path;

use anyhow::Result;

use super::git_backup;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CommitOutcome {
    Committed,
    /// Staging found no difference from the last commit.
    Unchanged,
}

/// Commit whatever is uncommitted, if anything. Caller holds the repo lock.
pub(crate) fn commit_pending_unlocked(skills_dir: &Path, message: &str) -> Result<CommitOutcome> {
    if !git_backup::has_uncommitted_changes(skills_dir)? {
        return Ok(CommitOutcome::Unchanged);
    }
    git_backup::stage_and_commit_unlocked(skills_dir, message)
}
