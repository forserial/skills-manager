//! Push outcomes live in the library's settings, outside the backed-up worktree.
use super::{auto_backup::SETTING_LAST_ERROR, central_repo, git_backup::GitBackupStatus};
use anyhow::{Context, Result};
use chrono::Utc;
use regex::Regex;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use std::{path::Path, sync::OnceLock};

const SETTING: &str = "backup_push_health";

pub fn sanitize(text: &str) -> String {
    static USERINFO: OnceLock<Regex> = OnceLock::new();
    USERINFO
        .get_or_init(|| Regex::new(r"([a-zA-Z][a-zA-Z0-9+.\-]*://)[^/\s?#]*@").unwrap())
        .replace_all(text, "${1}")
        .into_owned()
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct PushHistory {
    pub last_push_success_at: Option<String>,
    pub last_push_failure_at: Option<String>,
    pub consecutive_push_failures: u32,
    pub last_push_error: Option<String>,
}

#[derive(Default, Serialize, Deserialize, PartialEq)]
struct Stored {
    remote: String,
    branch: String,
    tracking_at_failure: Option<String>,
    #[serde(flatten)]
    history: PushHistory,
}

// Standalone repositories do not have manager settings. Never create a
// database as a side effect of asking Git for status.
fn connection(dir: &Path) -> Result<Option<Connection>> {
    let Some(path) = central_repo::backup_settings_path(dir) else {
        return Ok(None);
    };
    if !path.try_exists()? {
        return Ok(None);
    }
    Ok(Some(Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE,
    )?))
}

fn setting(conn: &Connection, key: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row("SELECT value FROM settings WHERE key=?1", [key], |r| {
            r.get(0)
        })
        .optional()?)
}

fn save(conn: &Connection, key: &str, value: &str) -> Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO settings (key, value) VALUES (?1, ?2)",
        params![key, value],
    )?;
    Ok(())
}

fn load(raw: Option<&str>, remote: &str, branch: &str) -> Result<Stored> {
    if let Some(raw) = raw {
        let mut stored: Stored =
            serde_json::from_str(raw).context("Invalid backup push history")?;
        if stored.remote == remote && stored.branch == branch {
            stored.history.last_push_error =
                stored.history.last_push_error.as_deref().map(sanitize);
            return Ok(stored);
        }
    }
    Ok(Stored {
        remote: remote.into(),
        branch: branch.into(),
        ..Default::default()
    })
}

struct Tracking {
    tip: Option<String>,
    waiting: Option<u32>,
}

fn tracking(dir: &Path, branch: &str, fetched: bool) -> Option<Tracking> {
    let repo = git2::Repository::open(dir).ok()?;
    let head = repo.head().ok()?.target()?;
    let tip = if fetched {
        let mut fetched_tip = None;
        let branch_ref = format!("refs/heads/{branch}");
        repo.fetchhead_foreach(|name, _, oid, _| {
            if name == branch_ref {
                fetched_tip = Some(*oid);
            }
            true
        })
        .ok()?;
        fetched_tip
    } else {
        repo.refname_to_id(&format!("refs/remotes/origin/{branch}"))
            .ok()
    };
    let waiting = match tip {
        Some(tip) => repo
            .graph_ahead_behind(head, tip)
            .ok()
            .map(|(ahead, _)| ahead),
        None => {
            let mut walk = repo.revwalk().ok()?;
            walk.push(head).ok()?;
            walk.try_fold(0usize, |count, oid| oid.map(|_| count + 1))
                .ok()
        }
    };
    Some(Tracking {
        tip: tip.map(|id| id.to_string()),
        waiting: waiting.and_then(|n| n.try_into().ok()),
    })
}

pub(super) fn record_push(dir: &Path, result: Result<()>) -> Result<()> {
    let error = result
        .as_ref()
        .err()
        .map(|err| sanitize(&format!("{err:#}")));
    let saved = persist_push(dir, error.as_deref()).context("Saving backup push history");
    if let Some(error) = error {
        saved.with_context(|| error.clone())?;
        anyhow::bail!(error);
    }
    saved
}

fn persist_push(dir: &Path, error: Option<&str>) -> Result<()> {
    let Some(mut conn) = connection(dir)? else {
        return Ok(());
    };
    let remote = super::git_backup::raw_remote_url(dir)
        .map(|url| sanitize(&url))
        .unwrap_or_default();
    let branch = super::git_backup::current_branch(dir);
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut stored = load(setting(&tx, SETTING)?.as_deref(), &remote, &branch)?;
    let now = Utc::now().to_rfc3339();
    if let Some(msg) = error {
        stored.history.last_push_error = Some(msg.into());
        stored.history.last_push_failure_at = Some(now);
        stored.history.consecutive_push_failures =
            stored.history.consecutive_push_failures.saturating_add(1);
        stored.tracking_at_failure = tracking(dir, &branch, false).and_then(|t| t.tip);
    } else {
        stored.history.last_push_success_at = Some(now);
        stored.clear_failure();
        tx.execute("DELETE FROM settings WHERE key=?1", [SETTING_LAST_ERROR])?;
    }
    save(&tx, SETTING, &serde_json::to_string(&stored)?)?;
    Ok(tx.commit()?)
}

impl Stored {
    fn clear_failure(&mut self) {
        self.tracking_at_failure = None;
        self.history.last_push_error = None;
        self.history.consecutive_push_failures = 0;
    }
}

// Older releases saved failures from the entire automatic round under one
// key. A merge/commit error should continue to appear only on the Backup page.
fn looks_like_push_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    [
        "push",
        "authentication",
        "permission denied",
        "repository not found",
        "could not resolve host",
        "failed to connect",
        "read from remote repository",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

pub(super) fn apply(dir: &Path, status: &mut GitBackupStatus) -> Result<()> {
    let Some(mut conn) = connection(dir)? else {
        return Ok(());
    };
    let (history, auto_error, waiting) = read(
        &mut conn,
        dir,
        status.remote_url.as_deref().unwrap_or_default(),
        status.branch.as_deref().unwrap_or_default(),
        status.upstream_health == "no_upstream",
        false,
    )?;
    if history.last_push_error.is_some() && status.remote_url.is_some() {
        status.upstream_health = "push_failed".into();
    }
    status.commits_waiting = waiting.unwrap_or(status.ahead);
    status.push_history = history;
    status.last_auto_error = auto_error;
    Ok(())
}

pub(super) fn after_fetch(dir: &Path, branch: &str) -> Result<()> {
    let Some(mut conn) = connection(dir)? else {
        return Ok(());
    };
    let Some(remote) = super::git_backup::raw_remote_url(dir) else {
        return Ok(());
    };
    read(&mut conn, dir, &sanitize(&remote), branch, false, true)?;
    Ok(())
}

fn read(
    conn: &mut Connection,
    dir: &Path,
    remote: &str,
    branch: &str,
    no_upstream: bool,
    fetched: bool,
) -> Result<(PushHistory, Option<String>, Option<u32>)> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let raw = setting(&tx, SETTING)?;
    let legacy = setting(&tx, SETTING_LAST_ERROR)?;
    let mut auto_error = legacy
        .as_deref()
        .filter(|v| !v.trim().is_empty())
        .map(sanitize);
    let mut stored = load(raw.as_deref(), remote, branch)?;
    let had_history = stored.history != PushHistory::default();
    if raw.is_none() && !remote.is_empty() {
        if let Some(msg) = auto_error.as_ref().filter(|msg| looks_like_push_error(msg)) {
            stored.history.last_push_error = Some(msg.clone());
            stored.history.consecutive_push_failures = 1;
            auto_error = None;
        }
    }
    let mut waiting = None;
    if !remote.is_empty() && (stored.history.last_push_error.is_some() || no_upstream) {
        if let Some(refs) = tracking(dir, branch, fetched) {
            waiting = refs.waiting;
            if stored.history.last_push_error.is_some()
                && refs.waiting == Some(0)
                && refs.tip.is_some()
                && (fetched || refs.tip != stored.tracking_at_failure)
            {
                if auto_error == stored.history.last_push_error {
                    auto_error = None;
                }
                stored.clear_failure();
            }
        }
    }
    if auto_error.as_deref().unwrap_or_default() != legacy.as_deref().unwrap_or_default() {
        save(
            &tx,
            SETTING_LAST_ERROR,
            auto_error.as_deref().unwrap_or_default(),
        )?;
    }
    // Leave a different remote's history in place until this one has a push
    // of its own. Read-only status checks should ordinarily write nothing.
    if had_history || stored.history != PushHistory::default() {
        let updated = serde_json::to_string(&stored)?;
        if Some(updated.as_str()) != raw.as_deref() {
            save(&tx, SETTING, &updated)?;
        }
    }
    tx.commit()?;
    Ok((stored.history, auto_error, waiting))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{auto_backup, git_backup, skill_store::SkillStore};
    use std::fs;

    pub(super) struct ResetLibrary;

    impl Drop for ResetLibrary {
        fn drop(&mut self) {
            central_repo::set_test_base_dir_override(None);
            central_repo::set_test_home_dir_override(None);
            central_repo::set_test_config_path_override(None);
        }
    }

    #[test]
    fn first_automatic_push_failure_and_manual_sync_share_the_library_history() {
        let _lock = central_repo::test_base_dir_lock();
        let tmp = tempfile::tempdir().unwrap();
        central_repo::set_test_home_dir_override(Some(tmp.path().join("home")));
        central_repo::set_test_config_path_override(Some(tmp.path().join("config.json")));
        central_repo::set_test_base_dir_override(Some(tmp.path().join("library")));
        let _reset = ResetLibrary;
        let dir = central_repo::skills_dir();
        fs::create_dir_all(&dir).unwrap();
        let store = SkillStore::new(&central_repo::db_path()).unwrap();
        let remote = tmp.path().join("remote.git");
        git2::Repository::init_bare(&remote).unwrap();
        git_backup::init_repo_unlocked(&dir, "Test Device").unwrap();
        git_backup::set_remote_unlocked(&dir, remote.to_str().unwrap()).unwrap();

        // Seed the exact bytes a pre-upgrade installation could contain.
        let legacy = "failed to push to ssh://old:secret@git.test/repo";
        save(&store.conn.lock().unwrap(), SETTING_LAST_ERROR, legacy).unwrap();
        let status = git_backup::get_status(&dir).unwrap();
        assert_eq!(status.upstream_health, "push_failed");
        assert_eq!(status.ahead, 0, "legacy count still requires an upstream");
        assert_eq!(status.commits_waiting, 1);
        assert!(status.push_history.last_push_failure_at.is_none());
        assert_eq!(
            status.push_history.last_push_error.as_deref(),
            Some("failed to push to ssh://git.test/repo")
        );
        assert!(!setting(&store.conn.lock().unwrap(), SETTING_LAST_ERROR)
            .unwrap()
            .unwrap_or_default()
            .contains("secret"));

        let offline = tmp.path().join("offline.git");
        fs::rename(&remote, &offline).unwrap();
        assert!(matches!(
            auto_backup::run_round_blocking(&store),
            auto_backup::Outcome::PushFailed(_)
        ));
        let failed = git_backup::get_status(&dir).unwrap();
        assert_eq!(failed.upstream_health, "push_failed");
        assert_eq!(failed.push_history.consecutive_push_failures, 2);
        assert!(failed.push_history.last_push_failure_at.is_some());
        fs::rename(offline, remote).unwrap();
        let sync = crate::commands::git_backup::run_sync_blocking(&store, &dir, "retry").unwrap();
        assert!(sync.pushed);
        let recovered = git_backup::get_status(&dir).unwrap();
        assert_eq!(recovered.upstream_health, "healthy");
        assert_eq!(recovered.push_history.consecutive_push_failures, 0);
        assert!(recovered.push_history.last_push_success_at.is_some());
        assert!(recovered.push_history.last_push_error.is_none());
        assert!(recovered.last_auto_error.is_none());
    }

    #[test]
    fn strips_userinfo_from_each_url_without_changing_paths_or_lines() {
        let source = "https://a.test/@path (ssh://user:key@git.test/repo)\nhttps://token@b.test,https://u:p@c.test/";
        assert_eq!(
            sanitize(source),
            "https://a.test/@path (ssh://git.test/repo)\nhttps://b.test,https://c.test/"
        );
    }
}

// Build the CLI integration fixture in the library test harness so it can
// isolate the process-wide library paths using the same lock as other tests.
#[cfg(test)]
#[path = "../../tests/cli/backup_health.rs"]
mod cli_tests;
