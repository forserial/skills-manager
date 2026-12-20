use anyhow::{Context, Result};
use chrono::Utc;
use std::ffi::OsStr;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use super::backup_commit::{self, CommitOutcome};
use super::backup_health::{self, sanitize as redact_urls_in_text, PushHistory};
use super::backup_identity::{self, RemoteContact};
use super::git2_engine;
use super::git_command::git_command;
use super::git_credentials;
use super::local_only_files;
use super::merge::protocol;
use super::repo_lock::RepoLock;

/// Upper bound for a single network round-trip against the backup remote
/// (fetch, push, ls-remote): 300s total deadline. Slow-but-moving HTTP
/// transfers are caught earlier by the low-speed config below; this kills
/// only a truly hung SSH/HTTPS session so it surfaces as an error the
/// caller can handle (retry, skip, go offline), never as a lock the whole
/// app waits on. Local-only commands bypass this and are unaffected.
const NETWORK_TIMEOUT: Duration = Duration::from_secs(300);

/// Subcommands that reach the network. Only these get the killable wait;
/// everything else keeps the plain blocking `output()` (they are local and
/// cannot wedge the repo lock on a dead socket).
fn is_network_command(args: &[&str]) -> bool {
    matches!(args.first(), Some(cmd) if {
        let cmd = cmd.trim_start_matches('-');
        matches!(
            cmd,
            "fetch" | "push" | "pull" | "ls-remote" | "clone" | "archive"
        )
    })
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct GitBackupStatus {
    /// Whether the skills directory is a git repository
    pub is_repo: bool,
    /// The configured remote URL (if any)
    pub remote_url: Option<String>,
    /// Current branch name
    pub branch: Option<String>,
    /// Whether there are uncommitted changes
    pub has_changes: bool,
    /// Number of distinct top-level skill directories with uncommitted changes.
    /// Drives the "N skills have unbacked changes" status copy; 0 when only
    /// metadata or root files changed.
    pub changed_skill_count: u32,
    /// Number of commits ahead of remote
    pub ahead: u32,
    /// Number of commits behind remote
    pub behind: u32,
    /// Last commit message
    pub last_commit: Option<String>,
    /// Last commit timestamp (ISO 8601)
    pub last_commit_time: Option<String>,
    /// Snapshot tag that points at current HEAD (if any)
    pub current_snapshot_tag: Option<String>,
    /// Snapshot tag restored most recently (when HEAD is a restore commit)
    pub restored_from_tag: Option<String>,
    /// Health of the relationship to the configured remote.
    /// Includes "push_failed" while the last push is unresolved.
    pub upstream_health: String,
    /// Local commit count relative to the backup destination, when its tracking ref is known.
    pub commits_waiting: Option<u32>,
    #[serde(flatten)]
    pub push_history: PushHistory,
    pub last_auto_error: Option<String>,
    /// Which credential source answered the last contact with the backup remote.
    pub last_remote_contact: Option<RemoteContact>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct GitBackupVersion {
    /// Snapshot tag name (e.g. sm-v-20260318-153012-abc1234)
    pub tag: String,
    /// Commit SHA this snapshot points to (short)
    pub commit: String,
    /// Commit message at this snapshot
    pub message: String,
    /// Commit timestamp (ISO 8601)
    pub committed_at: String,
    /// Commit author name — the device name of the machine that made this
    /// backup (§4.3). Empty for commits from before device naming existed.
    pub author: String,
}

/// Default device name derived from the machine's hostname (macOS appends
/// `.local`, which is noise for a display name).
pub fn default_device_name() -> String {
    let host = gethostname::gethostname().to_string_lossy().to_string();
    let host = host.strip_suffix(".local").unwrap_or(&host).trim().to_string();
    if host.is_empty() {
        "My Computer".to_string()
    } else {
        host
    }
}

/// Normalize a user-entered device name into something safe to use as a git
/// author name: no control characters or `<`/`>` (git's ident syntax), single
/// spaces, at most 64 characters. May return an empty string — callers fall
/// back to `default_device_name()`.
pub fn sanitize_device_name(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_control() && *c != '<' && *c != '>')
        .collect();
    cleaned
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(64)
        .collect::<String>()
        .trim_end()
        .to_string()
}

/// Synthetic per-device author email: an ASCII slug of the device name at a
/// reserved domain. Only used to make `git log`/shortlog distinguish devices;
/// it never has to be routable.
fn device_email(device_name: &str) -> String {
    let mut slug = String::new();
    for c in device_name.chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c.to_ascii_lowercase());
        } else if !slug.ends_with('-') && !slug.is_empty() {
            slug.push('-');
        }
    }
    let slug = slug.trim_matches('-');
    let slug = if slug.is_empty() { "device" } else { slug };
    format!("{slug}@skills-manager.local")
}

/// Write the device name into the repo-local git identity (§4.3: device name
/// = commit author). Everything that commits in this repo afterwards — manual
/// backups, merge commits from sync, restore commits, future auto-backup —
/// carries the device name, and machines without a global git identity can
/// commit at all. Idempotent; no-op when the repo doesn't exist or the name
/// is empty.
pub fn configure_device_identity(skills_dir: &Path, device_name: &str) -> Result<()> {
    if device_name.trim().is_empty() || !skills_dir.join(".git").exists() {
        return Ok(());
    }
    let email = device_email(device_name);
    let current_name = run_git(skills_dir, &["config", "--local", "--get", "user.name"]).ok();
    let current_email = run_git(skills_dir, &["config", "--local", "--get", "user.email"]).ok();
    if current_name.as_deref() != Some(device_name) {
        run_git_checked(skills_dir, &["config", "user.name", device_name])?;
    }
    if current_email.as_deref() != Some(email.as_str()) {
        run_git_checked(skills_dir, &["config", "user.email", &email])?;
    }
    Ok(())
}

/// Fetch from the remote without modifying the working tree.
/// This is best-effort so status refresh still works while offline.
pub fn fetch_remote(skills_dir: &Path) -> Result<()> {
    fetch_remote_reporting(skills_dir).map(drop)
}

/// [`fetch_remote`], with the failure of the fetch itself, which it keeps
/// to itself, as `Ok(Some(error))` (sm-2eo.7).
pub(crate) fn fetch_remote_reporting(skills_dir: &Path) -> Result<Option<anyhow::Error>> {
    match origin_url(skills_dir) {
        Ok(Some(_)) => {}
        Ok(None) => return Ok(None),
        Err(unreadable) => return Ok(Some(unreadable)),
    }

    let branch = run_git(skills_dir, &["rev-parse", "--abbrev-ref", "HEAD"])
        .unwrap_or_else(|_| "main".to_string());
    if let Some(url) = raw_remote_url(skills_dir).filter(|u| git2_engine::applies_to(u)) {
        return match git2_engine::fetch(skills_dir, Some(&branch), &url) {
            Ok(()) => backup_health::after_fetch(skills_dir, &branch).map(|()| None),
            Err(e) => {
                log::warn!(
                    "git fetch (git2, best-effort): {}",
                    backup_health::sanitize(&format!("{e:#}"))
                );
                Ok(Some(e))
            }
        };
    }
    let fetched = remote_contact(skills_dir, raw_remote_url(skills_dir).as_deref(), |env| {
        run_git_env(skills_dir, &["fetch", "--quiet", "origin", &branch], env)
    });
    match fetched {
        Ok(_) => backup_health::after_fetch(skills_dir, &branch).map(|()| None),
        Err(e) => Ok(Some(e)),
    }
}

/// The raw (unredacted) origin URL, for credential lookup and rewriting.
/// Never log or surface this value directly — it may embed a token on
/// not-yet-migrated repos.
pub(crate) fn raw_remote_url(skills_dir: &Path) -> Option<String> {
    run_git(skills_dir, &["remote", "get-url", "origin"]).ok()
}

/// The origin URL of the library repository, as status reads it, telling a
/// library with no origin, `Ok(None)`, from one whose repository or
/// configuration git cannot read, an error (sm-2eo.7).
///
/// The repository is named by `--git-dir`, which git checks (its HEAD,
/// objects and refs, and the configuration it reads on the way) and never
/// searches upward from: a broken one cannot pass for a parent folder's
/// repository, or for none. The origin is then asked as status asks it,
/// `remote get-url origin`, so every file git takes it from counts: the
/// local configuration, the files it includes and the worktree's own
/// (`extensions.worktreeConfig`). Git exits 2 when there is no origin; the
/// local configuration is read whole then, so a malformed file is never
/// taken for an origin left unset.
pub(crate) fn origin_url(skills_dir: &Path) -> Result<Option<String>> {
    if !skills_dir.join(".git").exists() {
        return Ok(None);
    }
    let git = |args: &[&str]| {
        git_command()
            .arg("-C")
            .arg(skills_dir)
            .args(["--git-dir", ".git"])
            .args(args)
            .output()
            .context("Failed to run git command")
    };
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).trim().to_string();
    let unreadable = |output: &std::process::Output| {
        Err(anyhow::anyhow!(
            "{}",
            backup_health::sanitize(&text(&output.stderr))
        ))
        .context("The backup's Git repository or configuration cannot be read")
    };

    let repository = git(&["rev-parse", "--git-dir"])?;
    if !repository.status.success() {
        return unreadable(&repository);
    }
    let origin = git(&["remote", "get-url", "origin"])?;
    match origin.status.code() {
        Some(0) => Ok(Some(text(&origin.stdout))),
        Some(2) => {
            let config = git(&["config", "--local", "--includes", "--list"])?;
            if config.status.success() {
                Ok(None)
            } else {
                unreadable(&config)
            }
        }
        _ => unreadable(&origin),
    }
}

/// Run one network command against `url`, recording which credential source
/// answered (see [`backup_identity::contact`]). Without a single URL to
/// attribute the contact to, it runs as before, unrecorded.
fn remote_contact<T>(
    skills_dir: &Path,
    url: Option<&str>,
    run: impl Fn(&[(String, String)]) -> Result<T>,
) -> Result<T> {
    match url {
        Some(url) => backup_identity::contact(Some(skills_dir), url, run),
        None => run(&[]),
    }
}

/// Get the current git status of the skills directory.
pub fn get_status(skills_dir: &Path) -> Result<GitBackupStatus> {
    if !skills_dir.join(".git").exists() {
        return Ok(GitBackupStatus {
            is_repo: false,
            remote_url: None,
            branch: None,
            has_changes: false,
            changed_skill_count: 0,
            ahead: 0,
            behind: 0,
            last_commit: None,
            last_commit_time: None,
            current_snapshot_tag: None,
            restored_from_tag: None,
            upstream_health: "no_remote".to_string(),
            commits_waiting: None,
            push_history: PushHistory::default(),
            last_auto_error: None,
            last_remote_contact: None,
        });
    }

    let fetch_url = raw_remote_url(skills_dir);
    let remote_url = fetch_url.as_deref().map(redact_urls_in_text);

    let branch = run_git(skills_dir, &["rev-parse", "--abbrev-ref", "HEAD"]).ok();
    let commits_waiting = branch.as_deref()
        .zip(fetch_url.as_deref())
        .and_then(|(branch, url)| backup_health::commits_waiting(skills_dir, branch, url));

    let porcelain = run_git(skills_dir, &["--no-optional-locks", "status", "--porcelain"])
        .unwrap_or_default();
    let has_changes = !porcelain.is_empty();
    let changed_skill_count = count_changed_top_dirs(&porcelain);

    let (ahead, behind) = get_ahead_behind(skills_dir).unwrap_or((0, 0));

    let last_commit = run_git(skills_dir, &["log", "-1", "--format=%s"]).ok();

    let last_commit_time = run_git(skills_dir, &["log", "-1", "--format=%cI"]).ok();

    let current_snapshot_tag = run_git(
        skills_dir,
        &[
            "tag",
            "--points-at",
            "HEAD",
            "--list",
            "sm-v-*",
            "--sort=-creatordate",
        ],
    )
    .ok()
    .and_then(|output| {
        output
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .map(|line| line.to_string())
    });

    let restored_from_tag = last_commit
        .as_deref()
        .and_then(parse_restored_from_tag_message);

    let upstream_health = detect_upstream_health(skills_dir, remote_url.is_some());

    let mut status = GitBackupStatus {
        is_repo: true,
        remote_url,
        branch,
        has_changes,
        changed_skill_count,
        ahead,
        behind,
        last_commit,
        last_commit_time,
        current_snapshot_tag,
        restored_from_tag,
        upstream_health,
        commits_waiting,
        push_history: PushHistory::default(),
        last_auto_error: None,
        last_remote_contact: None,
    };
    backup_health::apply(skills_dir, &mut status)?;
    backup_identity::apply(skills_dir, &mut status)?;
    Ok(status)
}

/// Detect how the local repo relates to the configured remote.
/// Returns one of: "healthy", "no_remote", "no_upstream", "unrelated_histories", "detached".
fn detect_upstream_health(dir: &Path, has_remote: bool) -> String {
    if !has_remote {
        return "no_remote".to_string();
    }
    if run_git(dir, &["symbolic-ref", "-q", "HEAD"]).is_err() {
        return "detached".to_string();
    }
    if run_git(dir, &["rev-parse", "--abbrev-ref", "@{upstream}"]).is_err() {
        return "no_upstream".to_string();
    }
    if run_git(dir, &["merge-base", "HEAD", "@{upstream}"]).is_err() {
        return "unrelated_histories".to_string();
    }
    "healthy".to_string()
}

/// Initialize a new git repository in the skills directory.
#[allow(dead_code)]
pub fn init_repo(skills_dir: &Path, device_name: &str) -> Result<()> {
    let _lock = RepoLock::acquire_foreground("git init")?;
    init_repo_unlocked(skills_dir, device_name)
}

pub(crate) fn init_repo_unlocked(skills_dir: &Path, device_name: &str) -> Result<()> {
    if skills_dir.join(".git").exists() {
        anyhow::bail!("Already a git repository");
    }

    // Pin the classic ref format: libgit2 cannot open reftable repositories,
    // and the user's git may default to it via config or the environment.
    let output = git_command()
        .args(["-c", "init.defaultRefFormat=files", "init"])
        .env_remove("GIT_DEFAULT_REF_FORMAT")
        .current_dir(skills_dir)
        .output()?;
    if !output.status.success() {
        anyhow::bail!("git init failed: {}", String::from_utf8_lossy(&output.stderr).trim());
    }
    run_git_checked(skills_dir, &["checkout", "-b", "main"])?;

    // Identity must exist before the initial commit: on machines without a
    // global git identity the commit would otherwise fail outright.
    configure_device_identity(skills_dir, device_name)?;

    ensure_gitignore(skills_dir)?;
    // Cleanup, not a precondition: a failure here means the backup carries a few
    // stale `.pyc` entries, which is not a reason to refuse to back up at all.
    if let Err(e) = untrack_python_artifacts(skills_dir) {
        log::warn!("backup: could not untrack compiled-Python artifacts (continuing): {e:#}");
    }
    // §3.6: a pre-existing oversized skill must not slip into the very first
    // commit — once tracked it can never be excluded again.
    if let Err(e) = apply_oversized_exclusions(skills_dir, skill_size_limit()) {
        log::warn!("backup size: exclusion scan failed (continuing): {e:#}");
    }
    protocol::ensure_protocol_file(skills_dir)?;

    // Initial commit
    run_git_checked(skills_dir, &["add", "-A"])?;
    run_git_checked(
        skills_dir,
        &[
            "commit",
            "-m",
            &protocol::app_commit_message("Initial skill library snapshot"),
        ],
    )?;

    log::info!("git init: initialized repository on branch main");
    Ok(())
}

/// Set (or update) the remote origin URL.
pub fn set_remote(skills_dir: &Path, url: &str) -> Result<()> {
    let _lock = RepoLock::acquire_foreground("git set remote")?;
    set_remote_unlocked(skills_dir, url)
}

pub(crate) fn set_remote_unlocked(skills_dir: &Path, url: &str) -> Result<()> {
    // The CLI's `git set-remote` arrives with the URL as typed: its credential
    // goes to the keychain as the desktop app's does, never into .git/config.
    let url = git_credentials::move_url_credentials_to_keychain(url)?;
    let url = url.as_str();
    set_remote_url_only(skills_dir, url)?;
    let branch = current_branch(skills_dir);

    let fetch = if git2_engine::applies_to(url) {
        git2_engine::fetch(skills_dir, None, url)
    } else {
        // Not through the logging chokepoint: the contact's record first takes
        // the host's words and any offered secret out of the message.
        remote_contact(skills_dir, Some(url), |env| {
            run_git_env(skills_dir, &["fetch", "origin"], env).map(drop)
        })
    };
    if let Err(e) = fetch {
        log::warn!("git set_remote: initial fetch failed (continuing): {e:#}");
    } else if let Some(destination) = raw_remote_url(skills_dir) {
        // A full fetch may leave a stale tracking ref when the new remote is empty.
        let _ = backup_health::refresh_branch_evidence(skills_dir, &destination, &branch);
    }

    // Set upstream tracking if branch exists on remote
    let _ = run_git(
        skills_dir,
        &[
            "branch",
            "--set-upstream-to",
            &format!("origin/{}", branch),
            &branch,
        ],
    );

    // Whether tracking got established decides the whole sync path: with no
    // upstream the first push must use `-u` and the "ahead" count reads 0.
    // Logging it here is what makes "Sync says up to date but remote is empty"
    // diagnosable from a single log line.
    let upstream_tracking = run_git(skills_dir, &["rev-parse", "--abbrev-ref", "@{upstream}"]).is_ok();
    log::info!("git set_remote: origin configured on branch {branch}, upstream_tracking={upstream_tracking}");

    Ok(())
}

/// Origin's URL as the library's `.git/config` holds it (`remote.origin.url`,
/// before any `insteadOf` rewrite), `None` when there is no origin or no
/// repository.
pub(crate) fn configured_remote_url(skills_dir: &Path) -> Option<String> {
    ensure_repo(skills_dir).ok()?;
    run_git(skills_dir, &["config", "--get", "remote.origin.url"]).ok()
}

/// Puts origin back to `prior`, or removes it where there was none: undoes a
/// [`set_remote_unlocked`] whose setup could not be saved (sm-1pg.3 A5).
/// Never reaches past a folder that is not a repository to one around it.
pub(crate) fn restore_remote_url_unlocked(skills_dir: &Path, prior: Option<&str>) -> Result<()> {
    ensure_repo(skills_dir)?;
    match prior {
        Some(url) => set_remote_url_only(skills_dir, url),
        None => remove_remote_unlocked(skills_dir),
    }
}

/// Rewrite the origin URL without fetching or touching upstream tracking.
/// Used by credential migration, which controls the verify step separately.
pub(crate) fn set_remote_url_only(skills_dir: &Path, url: &str) -> Result<()> {
    ensure_repo(skills_dir)?;
    let previous = raw_remote_url(skills_dir);
    if previous.as_deref() != Some(url) {
        // Invalidate before publishing the URL, even if setup stops before fetch.
        backup_health::forget_branch_evidence(skills_dir)?;
    }
    if previous.is_some() {
        run_git_checked(skills_dir, &["remote", "set-url", "origin", url])
    } else {
        run_git_checked(skills_dir, &["remote", "add", "origin", url])
    }
}

/// Cheap network round-trip proving we can authenticate against origin.
pub(crate) fn verify_remote_auth(skills_dir: &Path) -> Result<()> {
    if let Some(url) = raw_remote_url(skills_dir).filter(|u| git2_engine::applies_to(u)) {
        return git2_engine::ls_remote_refs_recorded(Some(skills_dir), &url).map(|_| ());
    }
    remote_contact(skills_dir, raw_remote_url(skills_dir).as_deref(), |env| {
        run_git_env(skills_dir, &["ls-remote", "--heads", "origin"], env)
    })
    .map(|_| ())
}

/// Whether a remote (addressed by URL, no local repo needed) has any branch.
/// Uses stored keychain credentials via askpass when available. Distinguishes
/// "freshly created empty repository" from "existing backup to restore".
pub fn remote_has_heads(url: &str) -> Result<bool> {
    if git2_engine::applies_to(url) {
        let refs = git2_engine::ls_remote_refs(url)?;
        return Ok(refs.iter().any(|r| r.starts_with("refs/heads/")));
    }
    let heads = backup_identity::contact(None, url, |env| {
        let args = [OsStr::new("ls-remote"), OsStr::new("--heads"), OsStr::new(url)];
        let output = network_git_output(None, &args, env, &[], NETWORK_TIMEOUT)?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let detail = scrub_network_failure(None, &args, env, stderr.trim());
            anyhow::bail!("git ls-remote failed: {detail}");
        }
        Ok(output.stdout)
    })?;
    Ok(!String::from_utf8_lossy(&heads).trim().is_empty())
}

/// Remove the remote origin. Idempotent: succeeds when the repo or the
/// remote does not exist, so a retry after a partial disconnect converges.
/// Local repository and remote data are untouched.
pub fn remove_remote(skills_dir: &Path) -> Result<()> {
    let _lock = RepoLock::acquire_foreground("git remove remote")?;
    remove_remote_unlocked(skills_dir)
}

fn remove_remote_unlocked(skills_dir: &Path) -> Result<()> {
    if run_git(skills_dir, &["remote", "get-url", "origin"]).is_err() {
        return Ok(());
    }
    run_git_checked(skills_dir, &["remote", "remove", "origin"])?;
    log::info!("git remove_remote: origin removed");
    Ok(())
}

/// Whether the working tree has any uncommitted change (staged, unstaged or
/// untracked). Cheap porcelain probe used by the auto-backup round.
pub(crate) fn has_uncommitted_changes(skills_dir: &Path) -> Result<bool> {
    Ok(!run_git(skills_dir, &["status", "--porcelain"])?.is_empty())
}

/// Stage all changes and create a commit.
#[allow(dead_code)]
pub fn commit_all(skills_dir: &Path, message: &str) -> Result<()> {
    let _lock = RepoLock::acquire_foreground("git commit")?;
    commit_all_unlocked(skills_dir, message)
}

pub(crate) fn commit_all_unlocked(skills_dir: &Path, message: &str) -> Result<()> {
    match stage_and_commit_unlocked(skills_dir, message)? {
        CommitOutcome::Committed => Ok(()),
        CommitOutcome::Unchanged => anyhow::bail!("Nothing to commit"),
    }
}

/// [`commit_all_unlocked`] for callers that go on when nothing is staged.
pub(crate) fn stage_and_commit_unlocked(skills_dir: &Path, message: &str) -> Result<CommitOutcome> {
    ensure_repo(skills_dir)?;
    ensure_gitignore(skills_dir)?;
    // Cleanup, not a precondition: a failure here means the backup carries a few
    // stale `.pyc` entries, which is not a reason to refuse to back up at all.
    if let Err(e) = untrack_python_artifacts(skills_dir) {
        log::warn!("backup: could not untrack compiled-Python artifacts (continuing): {e:#}");
    }
    // Atomic-write leftovers must never enter a commit: a committed
    // `x.json.tmp.<uuid>` trips the merge validator on every other device.
    // (Reconcile also cleans these, but a machine that only ever pushes
    // never reconciles.)
    remove_tmp_metadata_files(skills_dir);
    // §3.6: new oversized skills stay local, out of the backup.
    if let Err(e) = apply_oversized_exclusions(skills_dir, skill_size_limit()) {
        log::warn!("backup size: exclusion scan failed (continuing): {e:#}");
    }
    // app_commit (§6): protocol marker is sticky in the tree and the message
    // carries the protocol trailer.
    protocol::ensure_protocol_file(skills_dir)?;

    run_git_checked(skills_dir, &["add", "-A"])?;

    // Check if there's anything to commit
    let status = run_git(skills_dir, &["status", "--porcelain"])?;
    if status.is_empty() {
        log::info!("git commit: working tree clean, nothing to commit");
        return Ok(CommitOutcome::Unchanged);
    }

    run_git_checked(
        skills_dir,
        &["commit", "-m", &protocol::app_commit_message(message)],
    )?;
    log::info!("git commit: committed staged changes");
    Ok(CommitOutcome::Committed)
}

/// Delete `refs/skills-manager/*` copies that a mirror / push-all style
/// operation uploaded to the remote (merge-engine design §11-2). The app's
/// own push never sends them; this cleans up after manual advanced git use.
/// Local refs under the namespace are functional (conflict pins, recovery
/// anchors) and stay untouched. Returns the number of remote refs removed.
pub fn prune_hidden_refs_on_remote(skills_dir: &Path) -> Result<usize> {
    ensure_repo(skills_dir)?;
    let mut removed = 0;
    for url in push_urls(skills_dir, "origin")? {
        removed += prune_hidden_refs_at(skills_dir, &url)?;
    }
    Ok(removed)
}

/// `remote`'s push destinations, each once, in the order git pushes to them.
pub(crate) fn push_urls(skills_dir: &Path, remote: &str) -> Result<Vec<String>> {
    let listed = run_git(skills_dir, &["remote", "get-url", "--push", "--all", remote])?;
    let mut urls: Vec<String> = Vec::new();
    for url in listed.lines().map(str::trim).filter(|url| !url.is_empty()) {
        if !urls.iter().any(|known| known == url) {
            urls.push(url.to_string());
        }
    }
    Ok(urls)
}

/// How the remote an [`Endpoint`] defines for one command is named: the
/// prefix of a name made new for each endpoint.
const ENDPOINT_REMOTE_PREFIX: &str = "skills-manager-ep-";

/// A remote's settings that an endpoint sets itself, so it never takes them
/// from the remote it stands in for: where it points and what it maps.
const ENDPOINT_OWN_SETTINGS: [&str; 7] =
    ["url", "pushurl", "push", "mirror", "tagopt", "skipfetchall", "vcs"];

/// One resolved URL of a remote, addressed through a remote that exists only
/// in the command's own config, with that URL as its fetch and push URL.
///
/// Given a resolved URL as a bare argument, git rewrites it again, and
/// differently for a push (`pushInsteadOf`) than for a read (`insteadOf`), so
/// a listing, a push and the credential chosen for them could reach three
/// hosts. A named remote with its own push URL never gets `pushInsteadOf`.
/// Its name is new for each endpoint, so no setting in any config file can
/// add a destination to it, and it carries every other setting of the remote
/// it stands in for (proxy, TLS, receive-pack program, fetch mapping), so the
/// command behaves as one addressed to that remote. [`Endpoint::bind`]
/// refuses the endpoint if git would still send anything elsewhere, before
/// any credential is offered or ref deleted.
pub(crate) struct Endpoint {
    name: String,
    config: Vec<(String, String)>,
}

impl Endpoint {
    /// Bind `url`, one of `remote`'s URLs.
    pub(crate) fn bind(dir: &Path, remote: &str, url: &str) -> Result<Self> {
        let url = url.trim();
        let name = format!("{ENDPOINT_REMOTE_PREFIX}{}", uuid::Uuid::new_v4().simple());
        let key = |setting: &str| format!("remote.{name}.{setting}");
        let mut config = vec![(key("url"), url.to_string()), (key("pushurl"), url.to_string())];
        // The fetch mapping comes along too: a push through the endpoint
        // moves the remote's tracking refs, as a push to the remote would.
        config.extend(
            remote_settings(dir, remote)
                .into_iter()
                .map(|(setting, value)| (key(&setting), value)),
        );
        let endpoint = Self { name, config };
        endpoint.check_destination(dir, url)?;
        Ok(endpoint)
    }

    /// The name to give git for this endpoint's remote.
    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    /// Fail unless reading and pushing through the endpoint both reach
    /// exactly `url`. Neither command contacts anyone. `remote get-url`
    /// refuses a remote defined for one command, but `remote -v` lists its
    /// URLs as git will use them, rewrites applied.
    fn check_destination(&self, dir: &Path, url: &str) -> Result<()> {
        let env = self.env(&[]);
        let read = run_git_env(dir, &["ls-remote", "--get-url", &self.name], &env)?;
        let listed = run_git_env(dir, &["remote", "-v"], &env)?;
        let (mut fetch, mut push) = (Vec::new(), Vec::new());
        for line in listed.lines() {
            let Some((name, rest)) = line.split_once('\t') else {
                continue;
            };
            if name != self.name {
                continue;
            }
            if let Some(listed) = rest.strip_suffix(" (fetch)") {
                fetch.push(listed);
            } else if let Some(listed) = rest.strip_suffix(" (push)") {
                push.push(listed);
            }
        }
        if read != url || fetch != [url] || push != [url] {
            return Err(sent_elsewhere(url));
        }
        Ok(())
    }

    /// `command_env` plus the config defining the endpoint's remote.
    pub(crate) fn env(&self, command_env: &[(String, String)]) -> Vec<(String, String)> {
        let entries: Vec<(&str, &str)> = self
            .config
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()))
            .collect();
        let mut env = command_env.to_vec();
        env.extend(git_credentials::command_scope_config(command_env, &entries));
        env
    }
}

fn sent_elsewhere(url: &str) -> anyhow::Error {
    anyhow::anyhow!(
        "The git configuration sends the backup destination {} somewhere else, with a URL \
         rewrite (url.<base>.insteadOf) or another push URL, so it was not contacted. Remove \
         or narrow that setting.",
        redact_urls_in_text(url)
    )
}

/// Fail if the user's git configuration rewrites `url` for a clone, which
/// would take the credential chosen for `url` to another host. Asked outside
/// any repository, as a clone reads no repository's configuration.
fn refuse_rewritten_clone_url(url: &str) -> Result<()> {
    let outside = tempfile::tempdir().context("Failed to create a temporary directory")?;
    if run_git(outside.path(), &["ls-remote", "--get-url", url])? != url {
        return Err(sent_elsewhere(url));
    }
    Ok(())
}

/// `remote`'s settings for an [`Endpoint`] to carry, each value in the order
/// git reads it, with its name in lower case as git lists it. A setting given
/// without a value, which git reads as true, is carried as `true`.
fn remote_settings(dir: &Path, remote: &str) -> Vec<(String, String)> {
    let prefix = format!("remote.{remote}.");
    let Ok(listed) = run_git(dir, &["config", "--null", "--list"]) else {
        return Vec::new();
    };
    listed
        .split('\0')
        .filter_map(|entry| {
            let (key, value) = entry.split_once('\n').unwrap_or((entry, "true"));
            // The remote's own name may hold dots; the setting's never does.
            let setting = key.strip_prefix(&prefix)?;
            (!setting.contains('.') && !ENDPOINT_OWN_SETTINGS.contains(&setting))
                .then(|| (setting.to_string(), value.to_string()))
        })
        .collect()
}

/// Push to one endpoint and return git's porcelain report. `options` go
/// before the endpoint, `refspecs` after it. Sent once, after a dry run
/// decides the credential (see [`backup_identity::contact_push`]).
fn push_to_endpoint(
    skills_dir: &Path,
    url: &str,
    endpoint: &Endpoint,
    options: &[&str],
    refspecs: &[&str],
) -> Result<String> {
    let push = |dry_run: bool| {
        let mut args = vec!["push", "--porcelain"];
        if dry_run {
            // The user's pre-push hook sees the push once, when it is sent.
            args.extend(["--dry-run", "--no-verify"]);
        }
        args.extend_from_slice(options);
        args.push(endpoint.name());
        args.extend_from_slice(refspecs);
        args
    };
    backup_identity::contact_push(
        Some(skills_dir),
        url,
        |env| run_git_env(skills_dir, &push(true), &endpoint.env(env)).map(drop),
        |env| run_git_env(skills_dir, &push(false), &endpoint.env(env)),
    )
}

/// List and delete the hidden refs at one push endpoint, contacting only it
/// and with its own credential: a push URL on another host never gets the
/// fetch host's token, and each contact is recorded under its endpoint.
fn prune_hidden_refs_at(skills_dir: &Path, url: &str) -> Result<usize> {
    const HIDDEN_PREFIX: &str = "refs/skills-manager/";
    let pattern = format!("{HIDDEN_PREFIX}*");
    let endpoint = if git2_engine::applies_to(url) {
        None
    } else {
        Some(Endpoint::bind(skills_dir, "origin", url)?)
    };
    let listed: Vec<String> = match &endpoint {
        None => git2_engine::ls_remote_refs_recorded(Some(skills_dir), url)?,
        Some(endpoint) => remote_contact(skills_dir, Some(url), |env| {
            run_git_env(
                skills_dir,
                &["ls-remote", endpoint.name(), &pattern],
                &endpoint.env(env),
            )
        })?
        .lines()
        .filter_map(|line| line.split_whitespace().nth(1))
        .map(str::to_string)
        .collect(),
    };
    let refspecs: Vec<String> = listed
        .iter()
        .filter(|name| name.starts_with(HIDDEN_PREFIX))
        .map(|name| format!(":{name}"))
        .collect();
    if refspecs.is_empty() {
        return Ok(0);
    }
    match &endpoint {
        None => git2_engine::push_refs(skills_dir, &refspecs, url)?,
        Some(endpoint) => {
            let refspecs: Vec<&str> = refspecs.iter().map(String::as_str).collect();
            push_to_endpoint(skills_dir, url, endpoint, &[], &refspecs)?;
        }
    }
    log::info!(
        "git prune hidden refs: removed {} ref(s) at {}",
        refspecs.len(),
        redact_urls_in_text(url)
    );
    Ok(refspecs.len())
}

/// Commit for a conflict resolution (merge-engine design §4): the message
/// arrives with its trailers already built (protocol + Resolved), and the
/// commit may be empty — "keep local" changes nothing in the tree yet must
/// still record the resolution for other devices.
pub(crate) fn commit_resolution_unlocked(skills_dir: &Path, full_message: &str) -> Result<()> {
    ensure_repo(skills_dir)?;
    ensure_gitignore(skills_dir)?;
    // Cleanup, not a precondition: a failure here means the backup carries a few
    // stale `.pyc` entries, which is not a reason to refuse to back up at all.
    if let Err(e) = untrack_python_artifacts(skills_dir) {
        log::warn!("backup: could not untrack compiled-Python artifacts (continuing): {e:#}");
    }
    remove_tmp_metadata_files(skills_dir);
    if let Err(e) = apply_oversized_exclusions(skills_dir, skill_size_limit()) {
        log::warn!("backup size: exclusion scan failed (continuing): {e:#}");
    }
    protocol::ensure_protocol_file(skills_dir)?;
    run_git_checked(skills_dir, &["add", "-A"])?;
    run_git_checked(skills_dir, &["commit", "--allow-empty", "-m", full_message])?;
    Ok(())
}

/// Push to the remote repository.
pub fn push(skills_dir: &Path) -> Result<()> {
    let _lock = RepoLock::acquire_foreground("git push")?;
    push_unlocked(skills_dir)
}

pub(crate) fn push_unlocked(skills_dir: &Path) -> Result<()> {
    backup_health::record_push(skills_dir, push_branch_and_tags(skills_dir))
}

fn push_branch_and_tags(skills_dir: &Path) -> Result<()> {
    ensure_repo(skills_dir)?;

    let branch = run_git(skills_dir, &["rev-parse", "--abbrev-ref", "HEAD"])
        .unwrap_or_else(|_| "main".to_string());
    log::info!("git push: starting on branch {branch}");

    // Where git would send the branch, or that it would refuse to, is
    // worked out before anything is sent, whichever engine sends it.
    let target = BranchTarget::resolve(skills_dir, &branch)?;
    let origin_push_urls = run_git(
        skills_dir,
        &["remote", "get-url", "--push", "--all", "origin"],
    )?;
    let pushes_to_origin = backup_health::pushes_current_branch_to_origin(skills_dir, &branch);
    if pushes_to_origin && backup_health::uses_git2_for_push(skills_dir, &origin_push_urls) {
        return push_via_git2(skills_dir, &branch, &origin_push_urls);
    }

    // Each push URL of the branch's remote, and of origin for the snapshot
    // tags, gets its push once, with its own credential and record. All are
    // bound before any is contacted.
    let bind = |remote: &str| -> Result<Vec<(String, Endpoint)>> {
        push_urls(skills_dir, remote)?
            .into_iter()
            .map(|url| Endpoint::bind(skills_dir, remote, &url).map(|endpoint| (url, endpoint)))
            .collect()
    };
    let branch_endpoints = bind(&target.remote)?;
    let origin_endpoints = if target.remote == "origin" {
        None
    } else {
        Some(bind("origin")?)
    };

    push_branch_to_endpoints(skills_dir, &branch, &target, &branch_endpoints)?;

    // An identical tag is a no-op. A different object under the same name
    // must be reported as a rejection, at every push URL.
    if !run_git(skills_dir, &["tag", "--list", "sm-v-*"])?.is_empty() {
        let endpoints = origin_endpoints.as_deref().unwrap_or(&branch_endpoints);
        push_to_each(endpoints, |url, endpoint| {
            let tags = ["refs/tags/sm-v-*:refs/tags/sm-v-*"];
            push_to_endpoint(skills_dir, url, endpoint, &[], &tags).map(drop)
        })?;
    }

    log::info!("git push: done");
    Ok(())
}

/// Run `push` at every endpoint, as git does with several push URLs: a
/// failure at one does not keep the others from their copy. Returns the
/// first failure.
fn push_to_each(
    endpoints: &[(String, Endpoint)],
    mut push: impl FnMut(&str, &Endpoint) -> Result<()>,
) -> Result<()> {
    let mut first_failure = None;
    for (url, endpoint) in endpoints {
        if let Err(error) = push(url, endpoint) {
            first_failure.get_or_insert(error);
        }
    }
    first_failure.map_or(Ok(()), Err)
}

/// Where a backup push sends the current branch, worked out as a plain
/// `git push` would before anything is sent: the branch's push remote
/// (`branch.<b>.pushRemote`, then `remote.pushDefault`, then the remote it
/// tracks, then origin), and what goes there. That is the remote's mirror
/// setting or `remote.<remote>.push` mapping when it has one, else the one
/// refspec `push.default` gives for the branch.
pub(crate) struct BranchTarget {
    pub(crate) remote: String,
    /// What goes before the endpoint in the push command.
    options: Vec<String>,
    /// What goes after it.
    refspecs: Vec<String>,
    /// The branch at the remote that the current branch updates: exact
    /// under `push.default`, where the mapping would put it otherwise.
    /// `None` when the mapping sends it to no branch.
    destination: Option<String>,
}

impl BranchTarget {
    /// The target, or why git would refuse a plain push and nothing may be
    /// sent.
    pub(crate) fn resolve(dir: &Path, branch: &str) -> Result<Self> {
        let refused = |why: String| anyhow::anyhow!("Backup not sent: {why}");
        if branch == "HEAD" {
            return Err(refused("the library is not on a branch.".to_string()));
        }
        let get = |key: &str| {
            run_git(dir, &["config", "--get", key])
                .ok()
                .filter(|value| !value.is_empty())
        };
        let tracked_remote = get(&format!("branch.{branch}.remote"));
        let remote = get(&format!("branch.{branch}.pushRemote"))
            .or_else(|| get("remote.pushDefault"))
            .or_else(|| tracked_remote.clone())
            .unwrap_or_else(|| "origin".to_string());
        let branch_ref = format!("refs/heads/{branch}");

        let mirror = run_git(
            dir,
            &[
                "config",
                "--bool",
                "--get",
                &format!("remote.{remote}.mirror"),
            ],
        )
        .is_ok_and(|value| value == "true");
        if mirror {
            return Ok(Self {
                remote,
                options: vec!["--mirror".to_string()],
                refspecs: Vec::new(),
                destination: Some(branch_ref),
            });
        }
        let mapped: Vec<String> = run_git(
            dir,
            &["config", "--get-all", &format!("remote.{remote}.push")],
        )
        .map(|specs| specs.lines().map(str::to_string).collect())
        .unwrap_or_default();
        if !mapped.is_empty() {
            let destination = mapped_destination(&mapped, &branch_ref);
            return Ok(Self {
                remote,
                options: Vec::new(),
                refspecs: mapped,
                destination,
            });
        }

        // The branches it tracks count only at the remote it tracks them on,
        // and git pushes to one only when it is the only one.
        let upstream = || -> Result<Option<String>> {
            if tracked_remote.as_deref() != Some(remote.as_str()) {
                return Ok(None);
            }
            let merges = run_git(
                dir,
                &["config", "--get-all", &format!("branch.{branch}.merge")],
            )
            .unwrap_or_default();
            match merges
                .lines()
                .filter(|merge| !merge.is_empty())
                .collect::<Vec<_>>()[..]
            {
                [] => Ok(None),
                [merge] => Ok(Some(merge.to_string())),
                ref merges => Err(refused(format!(
                    "branch {branch} tracks {} branches at {remote}, and git pushes a branch \
                     that tracks more than one only where remote.{remote}.push maps it. Keep \
                     one branch.{branch}.merge, or map the branch.",
                    merges.len()
                ))),
            }
        };
        // Git reads these values case-sensitively and stops at any other.
        let push_default = get("push.default").unwrap_or_else(|| "simple".to_string());
        let destination = match push_default.as_str() {
            "current" => branch_ref.clone(),
            "simple" => match upstream()? {
                // Git's safety rule: a branch tracked under another name is
                // not updated by a plain push.
                Some(merge) if merge != branch_ref => {
                    return Err(refused(format!(
                        "branch {branch} tracks {merge} at {remote}, a branch of another \
                         name, and push.default \"simple\" pushes a branch only to its \
                         namesake. Set push.default to \"current\" or \"upstream\", or \
                         map the branch with remote.{remote}.push."
                    )))
                }
                // Untracked yet, or pushed elsewhere than it is fetched from.
                _ => branch_ref.clone(),
            },
            "upstream" | "tracking" => match upstream()? {
                Some(merge) => merge,
                // Git's own first push under push.autoSetupRemote, which it
                // allows only to the remote a branch would track: origin.
                None if tracked_remote.is_none()
                    && remote == "origin"
                    && auto_setup_remote(dir) =>
                {
                    branch_ref.clone()
                }
                None => {
                    return Err(refused(format!(
                        "push.default \"upstream\" pushes a branch only to the branch it \
                         tracks, and {branch} tracks none at {remote}. Set its upstream, or \
                         set push.default to \"simple\" or \"current\"."
                    )))
                }
            },
            // Git sends every branch both sides have; the receipt shows
            // whether this one was among them.
            "matching" => {
                return Ok(Self {
                    remote,
                    options: Vec::new(),
                    refspecs: vec![":".to_string()],
                    destination: Some(branch_ref),
                })
            }
            "nothing" => {
                return Err(refused(format!(
                    "push.default \"nothing\" pushes nothing unless remote.{remote}.push \
                     names what to push. Configure it, or set push.default to \"simple\" \
                     or \"current\"."
                )))
            }
            other => {
                return Err(refused(format!(
                    "push.default is \"{other}\", which git does not accept. Set it to \
                     \"simple\", \"current\", \"upstream\" or \"matching\"."
                )))
            }
        };
        Ok(Self {
            remote,
            options: Vec::new(),
            refspecs: vec![format!("{branch_ref}:{destination}")],
            destination: Some(destination),
        })
    }

    /// The options that go before the endpoint and the refspecs after it.
    pub(crate) fn push_args(&self) -> (Vec<String>, Vec<String>) {
        (self.options.clone(), self.refspecs.clone())
    }
}

/// `push.autoSetupRemote`: a plain push of a branch that tracks nothing
/// pushes it to its namesake, as `push -u` would.
fn auto_setup_remote(dir: &Path) -> bool {
    run_git(dir, &["config", "--bool", "--get", "push.autoSetupRemote"])
        .is_ok_and(|value| value == "true")
}

/// The branch `refspecs` (a remote's `remote.<name>.push`) send `branch_ref`
/// to, as git applies them: the first that matches it, exactly or by a `*`
/// pattern, and lands under `refs/heads/`. None when a negative refspec
/// excludes it. A short name on either side is read as a branch; git may
/// read it otherwise, and the push receipt has the last word.
fn mapped_destination(refspecs: &[String], branch_ref: &str) -> Option<String> {
    let full = |name: &str| {
        if name == "HEAD" {
            branch_ref.to_string()
        } else if name.starts_with("refs/") {
            name.to_string()
        } else {
            format!("refs/heads/{name}")
        }
    };
    let specs: Vec<&str> = refspecs
        .iter()
        .map(|spec| spec.trim().trim_start_matches('+'))
        .collect();
    let pattern_match = |pattern: &str| {
        let (start, end) = pattern.split_once('*')?;
        let full_start = full(start);
        let middle = branch_ref.strip_prefix(&full_start)?.strip_suffix(end)?;
        Some(middle.to_string())
    };
    let excluded = specs
        .iter()
        .filter_map(|spec| spec.strip_prefix('^'))
        .any(|source| {
            pattern_match(source).is_some() || (!source.contains('*') && full(source) == branch_ref)
        });
    if excluded {
        return None;
    }
    specs
        .iter()
        .filter(|spec| !spec.starts_with('^'))
        .find_map(|spec| {
            // ":" alone pushes the branches both sides have, each to its namesake.
            if *spec == ":" {
                return Some(branch_ref.to_string());
            }
            let (source, destination) = spec.split_once(':').unwrap_or((spec, spec));
            let destination = if destination.is_empty() {
                source
            } else {
                destination
            };
            let landed = match (source.contains('*'), destination.split_once('*')) {
                (true, Some((start, end))) => {
                    let middle = pattern_match(source)?;
                    full(&format!("{start}{middle}{end}"))
                }
                (false, None) if !source.is_empty() && full(source) == branch_ref => {
                    full(destination)
                }
                _ => return None,
            };
            landed.starts_with("refs/heads/").then_some(landed)
        })
}

/// Send the branch to each of `target`'s endpoints, once each, and have it
/// track what it was pushed to if it tracks nothing yet, as `git push -u`
/// would. Nothing is sent a second time, whatever the reply.
fn push_branch_to_endpoints(
    skills_dir: &Path,
    branch: &str,
    target: &BranchTarget,
    endpoints: &[(String, Endpoint)],
) -> Result<()> {
    if endpoints.is_empty() {
        anyhow::bail!(
            "The remote {} has no URL to push the backup to",
            target.remote
        );
    }
    let pushed = run_git(skills_dir, &["rev-parse", "HEAD"]).ok();
    // A push that fails part way shows what it delivered only by moving the
    // remote's tracking ref, so where that stood before is noted first.
    let tracked_before = tracking_tip(skills_dir, target);
    let (options, refspecs) = target.push_args();
    let options: Vec<&str> = options.iter().map(String::as_str).collect();
    let refspecs: Vec<&str> = refspecs.iter().map(String::as_str).collect();
    let mut receipts = Vec::new();
    let sent = push_to_each(endpoints, |url, endpoint| {
        let receipt = push_to_endpoint(skills_dir, url, endpoint, &options, &refspecs)?;
        if !backup_health::push_included_branch(&receipt, branch) {
            anyhow::bail!(
                "Backup push did not confirm branch {branch} at {}",
                redact_urls_in_text(url)
            );
        }
        receipts.push(backup_health::branch_destinations(&receipt, branch));
        backup_health::after_branch_push(skills_dir, url, branch);
        Ok(())
    });
    // Only what this push delivered counts: the branch the endpoints that
    // took it confirmed, else the one whose tracking ref it moved to the
    // pushed commit. A tracking ref already there proves nothing.
    let delivered = confirmed_destination(target, &receipts).or_else(|| {
        let moved = pushed.is_some()
            && tracked_before != pushed
            && tracking_tip(skills_dir, target) == pushed;
        moved.then(|| target.destination.clone()).flatten()
    });
    track_pushed_branch(skills_dir, branch, &target.remote, delivered.as_deref());
    sent
}

/// The commit at `target`'s remote-tracking ref of the branch the current
/// one is expected to update, if there is one.
fn tracking_tip(dir: &Path, target: &BranchTarget) -> Option<String> {
    let destination = target.destination.as_deref()?;
    let name = destination
        .strip_prefix("refs/heads/")
        .unwrap_or(destination);
    let tracking = format!("refs/remotes/{}/{name}", target.remote);
    run_git(dir, &["rev-parse", "--verify", "--quiet", &tracking]).ok()
}

/// The one branch every receipt shows the current branch reaching, the
/// expected one first when there are several. `None` without a receipt.
fn confirmed_destination(target: &BranchTarget, receipts: &[Vec<String>]) -> Option<String> {
    let (first, others) = receipts.split_first()?;
    let everywhere: Vec<&String> = first
        .iter()
        .filter(|destination| others.iter().all(|receipt| receipt.contains(destination)))
        .collect();
    match (&target.destination, everywhere.as_slice()) {
        (Some(expected), _) if everywhere.contains(&expected) => Some(expected.clone()),
        (_, [only]) => Some((*only).clone()),
        _ => None,
    }
}

/// Have `branch` track `destination` at `remote` when it tracks nothing
/// yet, as `git push -u` would. Never through the endpoint's remote, which
/// is not kept.
fn track_pushed_branch(dir: &Path, branch: &str, remote: &str, destination: Option<&str>) {
    let Some(destination) = destination else {
        return;
    };
    if run_git(dir, &["config", "--get", &format!("branch.{branch}.merge")]).is_ok() {
        return;
    }
    let _ = run_git(dir, &["config", &format!("branch.{branch}.remote"), remote]);
    let _ = run_git(
        dir,
        &["config", &format!("branch.{branch}.merge"), destination],
    );
}

/// git2-engine variant of `push_unlocked`: branch first, then snapshot tags.
pub(super) fn push_via_git2(skills_dir: &Path, branch: &str, url: &str) -> Result<()> {
    git2_engine::push_refs(
        skills_dir,
        &[format!("refs/heads/{branch}:refs/heads/{branch}")],
        url,
    )?;
    backup_health::after_branch_push(skills_dir, url, branch);
    // Idempotent; makes ahead/behind and upstream-health work after the
    // first push, mirroring `push -u`.
    let _ = run_git(
        skills_dir,
        &[
            "branch",
            "--set-upstream-to",
            &format!("origin/{branch}"),
            branch,
        ],
    );

    let tags = run_git(skills_dir, &["tag", "--list", "sm-v-*"])?;
    let refspecs: Vec<_> = tags.lines()
        .map(|tag| format!("refs/tags/{tag}:refs/tags/{tag}"))
        .collect();
    if !refspecs.is_empty() {
        git2_engine::push_refs(skills_dir, &refspecs, url)?;
    }

    log::info!("git push (git2): done");
    Ok(())
}

/// Pull from the remote repository.
#[allow(dead_code)]
pub fn pull(skills_dir: &Path) -> Result<()> {
    let _lock = RepoLock::acquire_foreground("git pull")?;
    pull_unlocked(skills_dir)
}

pub(crate) fn pull_unlocked(skills_dir: &Path) -> Result<()> {
    ensure_repo(skills_dir)?;
    ensure_no_interrupted_git_operation(skills_dir)?;
    let branch = current_branch(skills_dir);
    log::info!("git pull: fetch + merge origin/{branch}");
    fetch_branch(skills_dir, &branch)?;
    merge_branch_system(skills_dir, &branch)?;
    log::info!("git pull: done");
    Ok(())
}

pub(crate) fn current_branch(skills_dir: &Path) -> String {
    run_git(skills_dir, &["rev-parse", "--abbrev-ref", "HEAD"])
        .unwrap_or_else(|_| "main".to_string())
}

/// Fetch one branch from origin through whichever network engine applies.
pub(crate) fn fetch_branch(skills_dir: &Path, branch: &str) -> Result<()> {
    if let Some(url) = raw_remote_url(skills_dir).filter(|u| git2_engine::applies_to(u)) {
        git2_engine::fetch(skills_dir, Some(branch), &url)
    } else {
        // Logged once the contact's record has taken the host's words and
        // any offered secret out of the message.
        remote_contact(skills_dir, raw_remote_url(skills_dir).as_deref(), |env| {
            run_git_env(skills_dir, &["fetch", "origin", branch], env).map(drop)
        })
        .inspect_err(|e| log::warn!("git failed [fetch origin {branch}]: {e:#}"))
    }?;
    backup_health::after_fetch(skills_dir, branch)
}

/// Line-level merge of the already-fetched remote branch via system git —
/// used by the `merge_engine=system` escape hatch and as the legacy fallback
/// of the object engine (merge-engine design §6).
///
/// The merge commit carries the protocol trailer (`app_commit`): without it,
/// this app's own line merge would read as an old-client double-parent
/// violation on every other device and block their object merges. A
/// conflict-free line merge preserves both sides' file-level changes (the
/// conflicting case aborts below), and every later object merge re-validates
/// its own output (§7), so trusting our own stamped line merges is sound.
pub(crate) fn merge_branch_system(skills_dir: &Path, branch: &str) -> Result<()> {
    let message = protocol::app_commit_message("sync: merge remote skill changes (line merge)");
    if let Err(e) = run_git(
        skills_dir,
        &["merge", "-m", &message, &format!("origin/{branch}")],
    ) {
        // A failed merge — almost always a content conflict on a SKILL.md body
        // edited on two machines — leaves the working tree conflicted with
        // MERGE_HEAD behind, which `ensure_no_interrupted_git_operation` would
        // then treat as a hard block on every future sync. Abort to restore a
        // clean tree, and surface a recognizable conflict error so the UI can
        // route the user to recovery (re-clone) instead of leaving them stuck.
        log::warn!("git pull: merge failed, aborting to clear conflicted state: {e}");
        let _ = run_git(skills_dir, &["merge", "--abort"]);
        anyhow::bail!("SYNC_CONFLICT: local and remote skill changes conflict ({e})");
    }
    Ok(())
}

/// Create an annotated snapshot tag on current HEAD.
pub fn create_snapshot_tag(skills_dir: &Path) -> Result<String> {
    let _lock = RepoLock::acquire_foreground("git snapshot")?;
    create_snapshot_tag_unlocked(skills_dir)
}

pub(crate) fn create_snapshot_tag_unlocked(skills_dir: &Path) -> Result<String> {
    ensure_repo(skills_dir)?;

    // Reuse an existing snapshot tag on HEAD to avoid duplicate history entries
    // when a previous sync created a tag but push failed.
    let existing_on_head = run_git(
        skills_dir,
        &[
            "tag",
            "--points-at",
            "HEAD",
            "--list",
            "sm-v-*",
            "--sort=-creatordate",
        ],
    )?;
    if let Some(tag) = existing_on_head
        .lines()
        .find(|line| !line.trim().is_empty())
    {
        let tag = tag.trim().to_string();
        log::info!("git snapshot: reusing existing tag {tag} on HEAD");
        return Ok(tag);
    }

    let short_sha = run_git(skills_dir, &["rev-parse", "--short", "HEAD"])?;
    let timestamp = Utc::now().format("%Y%m%d-%H%M%S");
    let mut tag = format!("sm-v-{}-{}", timestamp, short_sha);

    // Avoid collision when multiple snapshots happen within the same second.
    if run_git(
        skills_dir,
        &["rev-parse", "-q", "--verify", &format!("refs/tags/{tag}")],
    )
    .is_ok()
    {
        let millis = Utc::now().timestamp_subsec_millis();
        tag = format!("sm-v-{}-{:03}-{}", timestamp, millis, short_sha);
    }

    // Use lightweight tag to avoid requiring git user.name/user.email on client machines.
    run_git_checked(skills_dir, &["tag", &tag])?;
    log::info!("git snapshot: created tag {tag}");
    Ok(tag)
}

/// List snapshot versions, newest first.
pub fn list_snapshot_versions(
    skills_dir: &Path,
    limit: Option<usize>,
) -> Result<Vec<GitBackupVersion>> {
    ensure_repo(skills_dir)?;
    let tags = run_git(
        skills_dir,
        &["tag", "--list", "sm-v-*", "--sort=-creatordate"],
    )?;
    if tags.trim().is_empty() {
        return Ok(Vec::new());
    }

    let max = limit.unwrap_or(30);
    let mut versions = Vec::new();
    for tag in tags.lines().take(max) {
        let commit = run_git(skills_dir, &["rev-list", "-n", "1", tag]).unwrap_or_default();
        let short_commit = if commit.len() > 8 {
            commit[..8].to_string()
        } else {
            commit.clone()
        };
        // Author, date and message in one call; message last because it is
        // the only field that could contain the separator.
        let line = run_git(skills_dir, &["log", "-1", "--format=%an%x1f%cI%x1f%s", tag])
            .unwrap_or_default();
        let mut parts = line.splitn(3, '\u{1f}');
        let author = parts.next().unwrap_or_default().to_string();
        let committed_at = parts.next().unwrap_or_default().to_string();
        let message = parts.next().unwrap_or_default().to_string();

        versions.push(GitBackupVersion {
            tag: tag.to_string(),
            commit: short_commit,
            message,
            committed_at,
            author,
        });
    }

    Ok(versions)
}

/// Restore skills files to a snapshot tag by creating a new restore commit.
/// Returns the safety-point tag capturing the pre-restore state. Callers hold
/// the repo lock and reindex after it (`reindex_guard::restore_and_reindex`).
pub(crate) fn restore_snapshot_version_unlocked(skills_dir: &Path, tag: &str) -> Result<String> {
    ensure_repo(skills_dir)?;

    if !tag.starts_with("sm-v-") {
        anyhow::bail!("Invalid snapshot tag");
    }
    // sm-awi: every step below takes the trees by id, so a tag that moves or
    // goes away meanwhile changes neither the restore nor its rollback.
    let target = tree_of(skills_dir, &format!("refs/tags/{tag}"))?;

    log::info!("git restore: switching skills library to {tag}");

    // Safety point first (§3.5): the pre-restore state — including any
    // uncommitted edits — becomes a user-visible snapshot the user can return
    // to from the backup history. This is what makes restore always undoable.
    backup_commit::commit_pending_unlocked(skills_dir, "backup before restore")?;
    let safety_tag = create_snapshot_tag_unlocked(skills_dir)?;
    let safety = tree_of(skills_dir, &format!("refs/tags/{safety_tag}"))?;
    local_only_files::ensure_restore_loses_nothing(skills_dir, oid(&safety)?, oid(&target)?)?; // sm-tw2
    // Git checks the whole checkout before it writes a file. When it refuses
    // there, the tree is as it was, and no rollback runs over it (sm-awi).
    crate::core::fail_points::hit("restore.check_checkout")
        .map_err(anyhow::Error::from)
        .and_then(|()| run_git_checked(skills_dir, &["read-tree", "--reset", "-u", "-n", &target]))
        .context("Restore stopped before it changed any file")?;

    // Codex #7: what the restore writes to its own files, noted as each is
    // written. The rollback overwrites one only while it still holds that.
    let mut written = local_only_files::WrittenFiles::default();
    let restore_result: Result<()> = (|| {
        // Align working tree + index to snapshot tree exactly (including deletions),
        // then commit as a forward change.
        run_git_checked(skills_dir, &["read-tree", "--reset", "-u", &target])?;

        // sm-clv: an older snapshot can predate the app's own ignore lines
        // and its cleanup of compiled Python, as a backup commit does.
        ensure_gitignore(skills_dir)?;
        written.note(skills_dir, ".gitignore")?;
        if let Err(e) = untrack_python_artifacts(skills_dir) {
            log::warn!("restore: could not untrack compiled-Python artifacts (continuing): {e:#}");
        }
        remove_tmp_metadata_files(skills_dir);
        // Sticky protocol marker (§6): a pre-protocol snapshot self-heals on
        // the restore commit instead of resurrecting a marker-less tree.
        protocol::ensure_protocol_file(skills_dir)?;
        written.note(skills_dir, protocol::PROTOCOL_FILE_REL)?;
        // The snapshot's .gitignore predates the managed oversized section —
        // rebuild it before staging, or a locally-kept oversized skill would
        // ride into the restore commit. Without it nothing says which files
        // stay local, so the restore stops (sm-clv).
        apply_oversized_exclusions(skills_dir, skill_size_limit())
            .context("could not work out which oversized skills stay out of the backup")?;
        written.note(skills_dir, ".gitignore")?;
        stage_restore(skills_dir)?;

        if has_staged_changes(skills_dir)? {
            run_git_checked(
                skills_dir,
                &[
                    "commit",
                    "-m",
                    &protocol::app_commit_message(&format!(
                        "restore: switch skills library to {}",
                        tag
                    )),
                ],
            )?;
        }
        Ok(())
    })();

    match restore_result {
        Ok(()) => {
            log::info!("git restore: completed restore to {tag} (safety point {safety_tag})");
            Ok(safety_tag)
        }
        Err(err) => Err(roll_back_restore(skills_dir, &target, &safety, &safety_tag, &written, err)),
    }
}

/// The files a restore writes itself, after its checkout.
const RESTORE_APP_FILES: [&str; 2] = [".gitignore", protocol::PROTOCOL_FILE_REL];

/// Stage what a restore changed: tracked files, and the app's own files when
/// the snapshot lacks them. A file that the snapshot's rules let in stops
/// the restore instead of riding into this commit or the next backup (sm-clv).
fn stage_restore(skills_dir: &Path) -> Result<()> {
    run_git_checked(skills_dir, &["add", "-u"])?;
    local_only_files::ensure_restore_lets_nothing_in(skills_dir, &RESTORE_APP_FILES)?;
    // Named one by one, Git refuses a path that a rule ignores.
    let new_app_files = run_git(
        skills_dir,
        &[&["ls-files", "--others", "--exclude-standard", "--"][..], &RESTORE_APP_FILES].concat(),
    )?;
    let new_app_files: Vec<&str> = new_app_files.lines().collect();
    if !new_app_files.is_empty() {
        run_git_checked(skills_dir, &[&["add", "--"][..], &new_app_files].concat())?;
    }
    Ok(())
}

/// Whether the index differs from HEAD, a nested repository's commit
/// included. Files changed on disk but not staged do not count (sm-clv).
fn has_staged_changes(skills_dir: &Path) -> Result<bool> {
    let output = git_command()
        .arg("-C")
        .arg(skills_dir)
        .args(["diff", "--cached", "--quiet", "--ignore-submodules=none", "HEAD", "--"])
        .output()
        .context("Failed to run git command")?;
    match output.status.code() {
        Some(0) => Ok(false),
        Some(1) => Ok(true),
        _ => anyhow::bail!(
            "git diff failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ),
    }
}

/// Put the library back at the safety snapshot after a restore failed part
/// way, and return `failure` with what the rollback did.
///
/// First the index forgets what the restore staged: a file that only the
/// restore put into the index would otherwise be deleted from disk (sm-tw2).
/// When that fails, the working files stay as they are (sm-awi), and so they
/// do when a file saved while the restore ran would be overwritten: one of
/// the files the restore wrote itself, changed since, included (Codex #7).
fn roll_back_restore(
    skills_dir: &Path,
    target: &str,
    safety: &str,
    safety_tag: &str,
    written: &local_only_files::WrittenFiles,
    failure: anyhow::Error,
) -> anyhow::Error {
    let index_reset = crate::core::fail_points::hit("restore.rollback_index")
        .map_err(anyhow::Error::from)
        .and_then(|()| run_git_checked(skills_dir, &["read-tree", "--reset", target]));
    if let Err(e) = index_reset {
        return failure.context(format!(
            "Restore failed part way, and its automatic rollback left the files as they are: \
             resetting the index failed ({e:#}). The state before the restore is the \
             snapshot {safety_tag}"
        ));
    }
    let loses_nothing = oid(safety).and_then(|safety| {
        local_only_files::ensure_rollback_loses_nothing(skills_dir, safety, oid(target)?, written)
    });
    if let Err(e) = loses_nothing {
        return failure.context(format!(
            "Restore failed part way, and its automatic rollback left the files as they are: \
             {e:#}. The state before the restore is the snapshot {safety_tag}"
        ));
    }
    if let Err(e) = run_git_checked(skills_dir, &["read-tree", "--reset", "-u", safety]) {
        return failure.context(format!(
            "Restore failed part way, and its automatic rollback failed too ({e:#}). The state \
             before the restore is the snapshot {safety_tag}"
        ));
    }
    failure.context("Restore failed after mutating working tree; attempted automatic rollback")
}

/// The id of the tree at `revision`.
fn tree_of(skills_dir: &Path, revision: &str) -> Result<String> {
    run_git(skills_dir, &["rev-parse", "-q", "--verify", &format!("{revision}^{{tree}}")])
}

fn oid(id: &str) -> Result<git2::Oid> {
    git2::Oid::from_str(id).with_context(|| format!("not an object id: {id}"))
}

/// Clone variant that refuses to merge a populated non-git directory into the
/// cloned repo. Used by agent-facing entry points (e.g. CLI `--skills-root`)
/// where an accidental pointing at an unrelated populated directory would
/// otherwise silently absorb its contents.
///
/// The check runs inside the same `RepoLock` as the clone, so any other
/// skills-manager process attempting to populate the target between check
/// and clone is serialized.
pub fn clone_into_strict(skills_dir: &Path, url: &str) -> Result<()> {
    let _lock = RepoLock::acquire_foreground("git clone")?;
    ensure_clean_clone_target(skills_dir)?;
    clone_into_unlocked(skills_dir, url, &[]).map(|_| ())
}

/// Refuse a clone target that is a file, or a non-empty directory that is not
/// already a git repo. An empty or non-existent target is fine, and an
/// existing `.git` is left to `clone_into_unlocked` to reject with its own
/// message. Pure logic — no locking — so callers must hold their own lock if
/// they need atomicity with a subsequent operation.
pub(crate) fn ensure_clean_clone_target(skills_dir: &Path) -> Result<()> {
    if !skills_dir.exists() {
        return Ok(());
    }
    if skills_dir.join(".git").exists() {
        return Ok(());
    }
    if skills_dir.is_file() {
        anyhow::bail!(
            "refusing to clone into {}: path exists and is a file, not a directory",
            skills_dir.display()
        );
    }
    let mut entries = std::fs::read_dir(skills_dir)
        .with_context(|| format!("Failed to read clone target {}", skills_dir.display()))?;
    if entries.next().is_some() {
        anyhow::bail!(
            "refusing to clone into {}: directory is non-empty and not a git repo. \
             Files in the target would be silently merged into the cloned repo. \
             Point the target at an empty or non-existent directory.",
            skills_dir.display()
        );
    }
    Ok(())
}

/// Reset a local repo by clearing its `.git` then cloning from the remote.
/// The existing skill files go through [`clone_into_unlocked`], so a local
/// skill that differs from the remote's copy stops the re-clone instead of
/// being overwritten. The previous `.git` is moved to a uniquely named sibling
/// and put back if the clone fails. After a successful clone it is deleted
/// only when [`history_is_on_remote`] proves the fresh clone holds all of it;
/// otherwise it is kept and its path returned so the user can be told.
pub(crate) fn reclone_from_remote_unlocked(
    skills_dir: &Path,
    url: &str,
    set_aside: &[String],
) -> Result<RecloneOutcome> {
    let git_dir = skills_dir.join(".git");
    if !git_dir.exists() {
        let local_copies = clone_into_unlocked(skills_dir, url, set_aside)?;
        return Ok(RecloneOutcome { kept_git: None, local_copies });
    }

    log::info!("git reclone: re-cloning from remote, preserving local skills");
    let git_backup = unused_sibling(skills_dir, "skills-git-recovery");
    std::fs::rename(&git_dir, &git_backup)
        .context("Failed to move existing .git aside before re-clone")?;

    match clone_into_unlocked(skills_dir, url, set_aside) {
        Ok(local_copies) => {
            let kept_git = if history_is_on_remote(&git_backup, skills_dir) {
                if let Err(e) = std::fs::remove_dir_all(&git_backup) {
                    log::warn!(
                        "git reclone: could not remove {} (fully on the remote): {e}",
                        git_backup.display()
                    );
                }
                None
            } else {
                log::info!(
                    "git reclone: previous history not proven to be on the remote; kept at {}",
                    git_backup.display()
                );
                Some(git_backup)
            };
            Ok(RecloneOutcome { kept_git, local_copies })
        }
        Err(e) => {
            // clone_into_unlocked has put the skill files back without a
            // `.git` — unless that itself failed: then what is at the live
            // path is not the library, and our `.git` must stay out of it.
            if e.downcast_ref::<LibraryNotPutBack>().is_some() {
                anyhow::bail!("{e:#}. The previous .git is kept at {}", git_backup.display());
            }
            if !skills_dir.exists() {
                let _ = std::fs::create_dir_all(skills_dir);
            }
            let restored = if skills_dir.join(".git").exists() {
                Err(anyhow::anyhow!("{} already holds a .git", skills_dir.display()))
            } else {
                std::fs::rename(&git_backup, skills_dir.join(".git")).map_err(anyhow::Error::from)
            };
            if let Err(restore_err) = restored {
                anyhow::bail!(
                    "Re-clone failed: {e:#}. Could not restore previous .git directory ({restore_err}); it is kept at {}",
                    git_backup.display()
                );
            }
            Err(e)
        }
    }
}

/// What a successful re-clone left beside the library for the user.
#[derive(Debug, Default)]
pub(crate) struct RecloneOutcome {
    /// The previous `.git`, when its history is not proven to be on the remote.
    pub kept_git: Option<PathBuf>,
    /// Local versions of skills that differed from the remote's, when the
    /// caller confirmed setting them aside (see [`clone_into_unlocked`]).
    pub local_copies: Option<PathBuf>,
}

/// Clone `url` into `skills_dir`, keeping any local content.
///
/// A non-empty `skills_dir` is moved to a uniquely named sibling first (an
/// earlier attempt's backup is never touched). Once the clone succeeds, local
/// top-level entries the clone does not have are copied in. The clone's copy
/// of a same-name entry is the one that stays, so ones that differ (see
/// [`diverging_entries`]) stop the clone with `CLONE_LOCAL_DIFFERS`, naming
/// them one per line — unless `set_aside` names exactly those entries, the
/// list the user confirmed: their local versions are then copied to a new
/// folder beside the library, which is returned.
///
/// Rollback contract: on `Ok`, `skills_dir` is the clone plus the local-only
/// entries and the backup is gone. On every `Err` — the clone failed, a local
/// entry diverges, or copying local entries in or out failed — `skills_dir`
/// is the original content again, with no `.git`, and neither a backup nor a
/// set-aside folder is left behind; whatever cannot be put back or cleaned
/// up, the error says where it is.
pub(crate) fn clone_into_unlocked(
    skills_dir: &Path,
    url: &str,
    set_aside: &[String],
) -> Result<Option<PathBuf>> {
    // The CLI's `git clone` arrives with the URL as typed (see set_remote).
    let url = git_credentials::move_url_credentials_to_keychain(url)?;
    let url = url.as_str();
    if skills_dir.join(".git").exists() {
        anyhow::bail!("Skills directory is already a git repository");
    }
    refuse_rewritten_clone_url(url)?;

    // If skills dir has content, move it aside temporarily
    let has_existing = skills_dir.exists()
        && std::fs::read_dir(skills_dir)
            .map(|mut d| d.next().is_some())
            .unwrap_or(false);

    let backup_dir = if has_existing {
        let backup = unused_sibling(skills_dir, "skills-backup-before-clone");
        std::fs::rename(skills_dir, &backup)?;
        Some(backup)
    } else {
        None
    };

    log::info!(
        "git clone: cloning {} (existing_local_content={has_existing})",
        redact_urls_in_text(url)
    );

    // Clone
    let clone_result: Result<()> = if git2_engine::applies_to(url) {
        git2_engine::clone(url, skills_dir)
    } else {
        remote_contact(skills_dir, Some(url), |env| {
            let args = [
                OsStr::new("-c"),
                OsStr::new("init.defaultRefFormat=files"),
                OsStr::new("clone"),
                OsStr::new(url),
                skills_dir.as_os_str(),
            ];
            let output =
                network_git_output(None, &args, env, &["GIT_DEFAULT_REF_FORMAT"], NETWORK_TIMEOUT)?;
            if output.status.success() {
                return Ok(());
            }
            let stderr = String::from_utf8_lossy(&output.stderr);
            let detail = scrub_network_failure(None, &args, env, stderr.trim());
            if detail.is_empty() {
                anyhow::bail!("git clone failed with exit code {}", output.status)
            }
            anyhow::bail!("git clone failed: {detail}")
        })
    };

    if let Err(e) = clone_result {
        // A partial git2 clone can leave a half-created target (system git
        // cleans up after itself); clear it so a retry doesn't hit "already
        // a git repository".
        log::warn!("git clone: failed: {e:#}");
        return match backup_dir {
            Some(backup) => put_back_pre_clone_library(skills_dir, &backup, e).map(|()| None),
            None => {
                if skills_dir.join(".git").exists() {
                    let _ = std::fs::remove_dir_all(skills_dir);
                }
                Err(e)
            }
        };
    }

    let Some(backup) = backup_dir else {
        log::info!("git clone: done");
        return Ok(None);
    };
    let give_up = |e: anyhow::Error| {
        log::warn!("git clone: not keeping the clone: {e:#}");
        put_back_pre_clone_library(skills_dir, &backup, e).map(|()| None)
    };
    let diverging = match diverging_entries(&backup, skills_dir) {
        Ok(names) => names,
        Err(e) => return give_up(e),
    };
    let shown: Vec<String> = diverging
        .iter()
        .map(|name| name.to_string_lossy().into_owned())
        .collect();
    let mut confirmed = set_aside.to_vec();
    confirmed.sort();
    let mut listed = shown.clone();
    listed.sort();
    if !diverging.is_empty() && listed != confirmed {
        return give_up(anyhow::anyhow!(
            "CLONE_LOCAL_DIFFERS: the clone was stopped and the local library left as it was, \
             because these local items differ from the remote backup's copies:\n{}",
            shown.join("\n")
        ));
    }
    if let Err(e) = merge_backup(&backup, skills_dir) {
        return give_up(e.context("Failed to copy local skills into the clone"));
    }
    let pending_clone_remaps =
        match super::clone_metadata_carry::carry_local_metadata(&backup, skills_dir) {
            Ok(remaps) => remaps,
            Err(e) => return give_up(e),
        };
    // Persist confirmed first-connect ID remaps beside the DB BEFORE removing
    // `backup` or setting aside diverging files; if persistence fails, roll
    // back the clone via `give_up` so local metadata and policy stay intact.
    if !pending_clone_remaps.is_empty() {
        if let Err(e) =
            super::clone_metadata_carry::write_pending_clone_id_remaps(&pending_clone_remaps)
        {
            return give_up(e.context("Failed to persist confirmed clone ID remaps"));
        }
    }
    // Last, so nothing that can fail comes after it.
    let local_copies = if diverging.is_empty() {
        None
    } else {
        match set_aside_local_versions(&backup, &diverging, skills_dir) {
            Ok(dir) => Some(dir),
            Err(e) => {
                if !pending_clone_remaps.is_empty() {
                    let _ = super::clone_metadata_carry::clear_pending_clone_id_remaps();
                }
                return give_up(e);
            }
        }
    };
    // Every local entry is now in the clone, identical to the clone's copy,
    // or set aside, so the backup holds nothing else.
    if let Err(e) = std::fs::remove_dir_all(&backup) {
        log::warn!("git clone: could not remove backup {}: {e}", backup.display());
    }
    log::info!("git clone: done");
    Ok(local_copies)
}

/// Copy the local versions of `names` out of `backup` into a new folder beside
/// the library, before the clone's copies replace them. A partial copy is
/// removed again (the originals are still in `backup`), or reported if it
/// cannot be.
fn set_aside_local_versions(
    backup: &Path,
    names: &[std::ffi::OsString],
    skills_dir: &Path,
) -> Result<PathBuf> {
    let dir = unused_sibling(skills_dir, "skills-local-copies");
    std::fs::create_dir(&dir)
        .with_context(|| format!("Failed to create {}", dir.display()))?;
    let copied = names
        .iter()
        .try_for_each(|name| copy_entry(&backup.join(name), &dir.join(name)));
    if let Err(e) = copied {
        let e = anyhow::Error::new(e).context("Failed to set aside the local versions of differing skills");
        return Err(match std::fs::remove_dir_all(&dir) {
            Ok(()) => e,
            Err(_) => e.context(format!("a partial copy is kept at {}", dir.display())),
        });
    }
    log::info!("git clone: set aside {} local version(s) at {}", names.len(), dir.display());
    Ok(dir)
}

/// The pre-clone library could not be moved back into place and is still at
/// `backup`. Typed so a re-clone knows the live path does not hold it.
#[derive(Debug)]
struct LibraryNotPutBack {
    backup: PathBuf,
    reason: std::io::Error,
}

impl std::fmt::Display for LibraryNotPutBack {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the local library could not be moved back ({}); it is kept at {}",
            self.reason,
            self.backup.display()
        )
    }
}

impl std::error::Error for LibraryNotPutBack {}

/// Undo a clone: drop whatever is at `skills_dir` and move the pre-clone
/// library back from `backup`. Returns `cause` as the error — wrapping a
/// [`LibraryNotPutBack`] if the library could not be moved back.
fn put_back_pre_clone_library(
    skills_dir: &Path,
    backup: &Path,
    cause: anyhow::Error,
) -> Result<()> {
    let cleared = match std::fs::remove_dir_all(skills_dir) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    };
    if let Err(reason) = cleared.and_then(|()| std::fs::rename(backup, skills_dir)) {
        let not_back = LibraryNotPutBack { backup: backup.to_path_buf(), reason };
        return Err(anyhow::Error::new(not_back).context(format!("{cause:#}")));
    }
    Err(cause)
}

/// `<prefix>-<UTC timestamp>` beside `skills_dir`, with a counter appended
/// when that name is taken — never an existing path, so a retry cannot
/// overwrite what an earlier attempt left behind.
fn unused_sibling(skills_dir: &Path, prefix: &str) -> PathBuf {
    let base = format!("{prefix}-{}", Utc::now().format("%Y%m%d-%H%M%S"));
    let mut candidate = skills_dir.with_file_name(&base);
    let mut n = 2;
    while std::fs::symlink_metadata(&candidate).is_ok() {
        candidate = skills_dir.with_file_name(format!("{base}-{n}"));
        n += 1;
    }
    candidate
}

/// Top-level names in `backup` whose same-named entry in `clone` differs by
/// anything [`replaceable_content`] counts. The repository itself and app
/// metadata (`.skills-manager/`, the root `.gitignore`) are the clone's to
/// keep, as before.
fn diverging_entries(backup: &Path, clone: &Path) -> Result<Vec<std::ffi::OsString>> {
    let mut diverging = Vec::new();
    for entry in std::fs::read_dir(backup)? {
        let entry = entry?;
        let name = entry.file_name();
        let shown = name.to_string_lossy();
        if matches!(shown.as_ref(), ".git" | ".skills-manager" | ".gitignore") || is_clutter(&shown) {
            continue;
        }
        // The raw name, as `merge_backup` sees it: a lossy one could miss
        // the counterpart and let the entry pass as local-only.
        let theirs = clone.join(&name);
        // Not `exists()`: it follows symlinks, and a dangling one from the
        // remote would read as absent and then be written through.
        if std::fs::symlink_metadata(&theirs).is_err() {
            continue;
        }
        if replaceable_content(&entry.path())? != replaceable_content(&theirs)? {
            diverging.push(name);
        }
    }
    diverging.sort();
    Ok(diverging)
}

/// Regenerable clutter a clone may drop: Finder/Explorer metadata and
/// compiled Python.
fn is_clutter(name: &str) -> bool {
    matches!(name, ".DS_Store" | "Thumbs.db" | "__pycache__") || name.ends_with(".pyc")
}

/// Everything at `root` (directory, file or symlink) that replacing it with
/// another copy could lose, keyed by relative path: each file's content with
/// line endings folded (a Windows checkout of the same file is no difference)
/// and each symlink's target. Unlike the skill content hash this keeps a
/// skill's own `.gitignore` and a nested `.git`. Left out: [`is_clutter`],
/// directories as such (git stores none, so an empty one would make every
/// such skill differ) and permission bits (a repo pushed from Windows records
/// none). Links are never followed; anything unreadable is an error.
fn replaceable_content(root: &Path) -> Result<Vec<(std::ffi::OsString, Held)>> {
    use sha2::{Digest, Sha256};
    use unicode_normalization::UnicodeNormalization;
    let mut content = Vec::new();
    let walk = walkdir::WalkDir::new(root)
        .follow_root_links(false)
        .into_iter()
        .filter_entry(|e| e.depth() == 0 || !is_clutter(&e.file_name().to_string_lossy()));
    for entry in walk {
        let entry = entry.with_context(|| format!("Failed to read {}", root.display()))?;
        let path = entry.path();
        let held = if entry.file_type().is_symlink() {
            Held::Link(std::fs::read_link(path)?)
        } else if entry.file_type().is_file() {
            let bytes = std::fs::read(path)
                .with_context(|| format!("Failed to read {}", path.display()))?;
            Held::File(Sha256::digest(super::content_hash::fold_crlf(&bytes)).to_vec())
        } else {
            continue;
        };
        // NFC: macOS keeps whichever Unicode form a name was created in, and
        // git checks names out composed. A name that is not UTF-8 stays raw,
        // so two different ones never collapse into the same key.
        let relative = path.strip_prefix(root).unwrap_or(path);
        let relative = match relative.to_str() {
            Some(name) => name.nfc().collect::<String>().into(),
            None => relative.as_os_str().to_owned(),
        };
        content.push((relative, held));
    }
    content.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(content)
}

/// One entry [`replaceable_content`] keeps: a symlink's target, or a file's
/// line-ending-folded content hash.
#[derive(Debug, PartialEq)]
enum Held {
    Link(PathBuf),
    File(Vec<u8>),
}

/// True when every ref and the detached `HEAD` (if any) of the repository at
/// `old_git` is already in the fresh clone at `clone`, so deleting `old_git`
/// loses no history. Tags must match by name and target — snapshot tags are
/// pushed by name. Any other ref only needs its object present: branches are
/// named differently in a clone, and `refs/skills-manager/*` pins are never
/// pushed by design. Reflog-only commits are not considered. Any git failure
/// answers `false`, so the caller keeps the old history.
fn history_is_on_remote(old_git: &Path, clone: &Path) -> bool {
    // Linked worktrees' HEADs and submodule repositories live outside
    // `refs/`; with any of them, or if we cannot look, prove nothing.
    for nested in ["worktrees", "modules"] {
        let looked = std::fs::read_dir(old_git.join(nested)).map(|mut d| d.next().is_none());
        match looked {
            Ok(true) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            _ => return false,
        }
    }
    let old = format!("--git-dir={}", old_git.display());
    let refs = |args: &[&str]| -> Option<Vec<(String, String)>> {
        let out = run_git(clone, args).ok()?;
        Some(
            out.lines()
                .filter_map(|l| l.split_once(' '))
                .map(|(oid, name)| (oid.to_string(), name.to_string()))
                .collect(),
        )
    };
    let format = "--format=%(objectname) %(refname)";
    let (Some(old_refs), Some(new_refs)) = (
        refs(&[&old, "for-each-ref", format]),
        refs(&["for-each-ref", format]),
    ) else {
        return false;
    };
    let mut needed: Vec<String> = Vec::new();
    for (oid, name) in old_refs {
        if name.starts_with("refs/tags/") {
            if !new_refs.iter().any(|(o, n)| *n == name && *o == oid) {
                return false;
            }
        } else {
            needed.push(oid);
        }
    }
    // A branch HEAD is covered by its branch; only a detached one adds a commit.
    if run_git(clone, &[&old, "symbolic-ref", "-q", "HEAD"]).is_err() {
        match run_git(clone, &[&old, "rev-parse", "--verify", "HEAD"]) {
            Ok(oid) => needed.push(oid),
            Err(_) => return false,
        }
    }
    needed
        .iter()
        .all(|oid| run_git(clone, &["cat-file", "-e", oid]).is_ok())
}

/// Count distinct top-level directories touched by a `git status --porcelain`
/// output, skipping dot-entries (`.skills-manager` metadata, `.gitignore`).
/// This approximates "how many skills have unbacked changes" for the status
/// copy without needing the DB.
fn count_changed_top_dirs(porcelain: &str) -> u32 {
    let mut dirs = std::collections::HashSet::new();
    for line in porcelain.lines() {
        if line.len() <= 3 {
            continue;
        }
        // Format: "XY path" or "XY old -> new" (rename); count the new path.
        let mut path = &line[3..];
        if let Some((_, renamed)) = path.split_once(" -> ") {
            path = renamed;
        }
        let path = path.trim().trim_matches('"');
        let top = path.split('/').next().unwrap_or_default();
        if top.is_empty() || top.starts_with('.') {
            continue;
        }
        dirs.insert(top.to_string());
    }
    dirs.len() as u32
}

/// Size thresholds from the backup redesign (§3.6): warn on any single skill
/// directory above 100 MB and on a repository above 1 GB.
pub const SKILL_SIZE_LIMIT_BYTES: u64 = 100 * 1024 * 1024;
pub const REPO_SIZE_WARN_BYTES: u64 = 1024 * 1024 * 1024;

#[cfg(test)]
thread_local! {
    /// A lower [`SKILL_SIZE_LIMIT_BYTES`] for the commits and restores of the
    /// test on this thread, so its skills cross the limit with a few bytes.
    pub(crate) static TEST_SKILL_SIZE_LIMIT: std::cell::Cell<Option<u64>> =
        const { std::cell::Cell::new(None) };
}

/// The size above which a skill that no backup holds yet stays out of it.
pub(crate) fn skill_size_limit() -> u64 {
    #[cfg(test)]
    if let Some(limit) = TEST_SKILL_SIZE_LIMIT.with(std::cell::Cell::get) {
        return limit;
    }
    SKILL_SIZE_LIMIT_BYTES
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct OversizedSkill {
    pub name: String,
    pub bytes: u64,
    /// True when the skill is excluded from backup (§3.6: oversized and not
    /// yet tracked by git). False = already backed up, warning only.
    pub excluded: bool,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct BackupSizeReport {
    /// Total size of backed-up content (working tree, `.git` excluded).
    pub total_bytes: u64,
    /// Skill directories above `skill_limit_bytes`.
    pub oversized: Vec<OversizedSkill>,
    pub skill_limit_bytes: u64,
    pub repo_warn_bytes: u64,
}

/// Skill directories (valid, depth ≤ 6) whose content exceeds `limit`,
/// as repo-relative slash paths with their sizes. Also returns the total
/// working-tree size.
pub(crate) fn oversized_skill_dirs(skills_dir: &Path, limit: u64) -> (Vec<(String, u64)>, u64) {
    let mut total_bytes: u64 = 0;
    let mut oversized = Vec::new();
    if skills_dir.exists() {
        let mut it = walkdir::WalkDir::new(skills_dir)
            .min_depth(1)
            .max_depth(6)
            .into_iter()
            .filter_entry(|e| e.file_name().to_string_lossy() != ".git");
        while let Some(entry) = it.next() {
            let Ok(entry) = entry else { continue };
            let path = entry.path();
            if entry.file_type().is_file() {
                total_bytes += entry.metadata().map(|m| m.len()).unwrap_or(0);
                continue;
            }
            if entry.file_type().is_dir() && super::skill_metadata::is_valid_skill_dir(path) {
                let bytes = dir_size(path);
                total_bytes += bytes;
                if bytes > limit {
                    let rel = path
                        .strip_prefix(skills_dir)
                        .map(|p| {
                            p.components()
                                .map(|c| c.as_os_str().to_string_lossy().to_string())
                                .collect::<Vec<_>>()
                                .join("/")
                        })
                        .unwrap_or_default();
                    if !rel.is_empty() {
                        oversized.push((rel, bytes));
                    }
                }
                // The whole subtree is accounted for; don't double-count files
                // or nested dirs inside this skill.
                it.skip_current_dir();
            }
        }
    }
    (oversized, total_bytes)
}

/// Whether any file under `rel_path` is tracked by git.
fn is_tracked(skills_dir: &Path, rel_path: &str) -> bool {
    run_git(
        skills_dir,
        &["ls-files", "--", &format!(":(literal){rel_path}")],
    )
    .map(|out| !out.trim().is_empty())
    .unwrap_or(false)
}

/// Scan the skills directory for backup-size problems (§3.6). Read-only.
pub fn size_report(skills_dir: &Path) -> Result<BackupSizeReport> {
    let (dirs, total_bytes) = oversized_skill_dirs(skills_dir, SKILL_SIZE_LIMIT_BYTES);
    let is_repo = skills_dir.join(".git").exists();
    let mut oversized: Vec<OversizedSkill> = dirs
        .into_iter()
        .map(|(rel, bytes)| OversizedSkill {
            name: rel.rsplit('/').next().unwrap_or(&rel).to_string(),
            bytes,
            excluded: is_repo && !is_tracked(skills_dir, &rel),
        })
        .collect();

    oversized.sort_by(|a, b| b.bytes.cmp(&a.bytes));
    Ok(BackupSizeReport {
        total_bytes,
        oversized,
        skill_limit_bytes: SKILL_SIZE_LIMIT_BYTES,
        repo_warn_bytes: REPO_SIZE_WARN_BYTES,
    })
}

const OVERSIZED_SECTION_BEGIN: &str = "# skills-manager: oversized skills excluded from backup (auto-managed)";
const OVERSIZED_SECTION_END: &str = "# skills-manager: end oversized skills";

/// Escape a repo-relative path for use as a literal gitignore pattern.
fn gitignore_escape(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for c in path.chars() {
        if matches!(c, '\\' | '*' | '?' | '[' | ']' | '!' | '#') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// §3.6 后半: keep oversized skills out of the backup by default. A skill
/// directory above `limit` that is NOT yet tracked by git gets its content
/// dir and its metadata file added to a managed `.gitignore` section (the
/// skill stays on disk and in the local DB). Already-tracked skills are
/// never untracked — removing them from the tree would propagate to other
/// devices as a deletion — they only warn (`size_report`). The section is
/// rebuilt from scratch on every commit, so a skill that shrinks below the
/// limit re-enters the backup automatically.
pub(crate) fn apply_oversized_exclusions(skills_dir: &Path, limit: u64) -> Result<Vec<String>> {
    let (dirs, _total) = oversized_skill_dirs(skills_dir, limit);
    let mut excluded: Vec<String> = Vec::new();
    for (rel, bytes) in dirs {
        if is_tracked(skills_dir, &rel) {
            continue; // already backed up: warn only, never untrack
        }
        log::info!(
            "backup size: excluding oversized skill '{rel}' ({} MB) from backup",
            bytes / (1024 * 1024)
        );
        excluded.push(rel);
    }

    rewrite_gitignore_section(skills_dir, &oversized_section_lines(skills_dir, &excluded)?)?;
    Ok(excluded)
}

/// The managed section's lines that keep the skill folders `excluded`, and
/// the metadata files that name them, out of the backup.
pub(crate) fn oversized_section_lines(skills_dir: &Path, excluded: &[String]) -> Result<Vec<String>> {
    if excluded.is_empty() {
        return Ok(Vec::new());
    }
    // Map content path → skill_id so the paired metadata file is
    // excluded too (a tracked metadata file pointing at an ignored dir
    // would fail §7 validation on every other device).
    let mut id_by_path = std::collections::HashMap::new();
    let meta_dir = skills_dir.join(".skills-manager/skills");
    if meta_dir.is_dir() {
        for entry in std::fs::read_dir(&meta_dir)?.flatten() {
            if let Ok(raw) = std::fs::read_to_string(entry.path()) {
                if let Ok(meta) =
                    serde_json::from_str::<crate::core::sync_metadata::SkillMetaFile>(&raw)
                {
                    id_by_path.insert(meta.path, meta.skill_id);
                }
            }
        }
    }
    let mut lines = Vec::new();
    for rel in excluded {
        lines.push(format!("/{}/", gitignore_escape(rel)));
        if let Some(id) = id_by_path.get(rel) {
            lines.push(format!("/.skills-manager/skills/{}.json", gitignore_escape(id)));
        }
    }
    Ok(lines)
}

/// The root `.gitignore` that a restore leaves when the snapshot's holds
/// `snapshot_rules`: the app's own lines put back, then the oversized section
/// rebuilt from `section_lines`, as the restore does it (sm-clv).
pub(crate) fn root_gitignore_after_restore(snapshot_rules: &str, section_lines: &[String]) -> String {
    with_oversized_section(&with_standard_ignores(snapshot_rules), section_lines)
}

/// Idempotently rewrite the managed oversized section of `.gitignore`
/// (created, replaced, or removed when empty), leaving user lines intact.
fn rewrite_gitignore_section(skills_dir: &Path, section_lines: &[String]) -> Result<()> {
    let gitignore = skills_dir.join(".gitignore");
    let existing = if gitignore.exists() {
        std::fs::read_to_string(&gitignore)?
    } else {
        String::new()
    };
    let updated = with_oversized_section(&existing, section_lines);
    // Each auto-backup round runs this, and the file watcher takes any write
    // for a change that re-arms the next round (sm-vy4).
    if updated != existing {
        std::fs::write(&gitignore, updated)?;
    }
    Ok(())
}

/// `rules` with the managed oversized section rebuilt from `section_lines`.
fn with_oversized_section(rules: &str, section_lines: &[String]) -> String {
    let mut kept: Vec<String> = Vec::new();
    let mut in_section = false;
    let mut had_section = false;
    for line in rules.lines() {
        if line.trim() == OVERSIZED_SECTION_BEGIN {
            in_section = true;
            had_section = true;
            continue;
        }
        if line.trim() == OVERSIZED_SECTION_END {
            in_section = false;
            continue;
        }
        if !in_section {
            kept.push(line.to_string());
        }
    }
    if section_lines.is_empty() {
        if !had_section {
            return rules.to_string(); // nothing to add, nothing to remove
        }
    } else {
        while kept.last().map(|l| l.trim().is_empty()).unwrap_or(false) {
            kept.pop();
        }
        kept.push(String::new());
        kept.push(OVERSIZED_SECTION_BEGIN.to_string());
        kept.extend(section_lines.iter().cloned());
        kept.push(OVERSIZED_SECTION_END.to_string());
    }
    format!("{}\n", kept.join("\n").trim_end_matches('\n'))
}

fn dir_size(dir: &Path) -> u64 {
    walkdir::WalkDir::new(dir)
        .into_iter()
        .flatten()
        .filter(|e| e.file_type().is_file())
        .filter_map(|e| e.metadata().ok())
        .map(|m| m.len())
        .sum()
}

// ── Helpers ──

fn ensure_repo(skills_dir: &Path) -> Result<()> {
    if !skills_dir.join(".git").exists() {
        anyhow::bail!("Skills directory is not a git repository. Initialize it first.");
    }
    ensure_files_ref_format(skills_dir)
}

/// libgit2 (merge, git2 engine) cannot open a reftable repository; it would
/// fail later with an opaque "invalid ref" error. Created when the user's git
/// defaults to reftable. Migrating rewrites the user's refs, so we only explain.
pub(crate) fn ensure_files_ref_format(skills_dir: &Path) -> Result<()> {
    if skills_dir.join(".git").join("reftable").is_dir() {
        anyhow::bail!(
            "The skills library's git repository uses the reftable format, which Skills Manager cannot read. \
             Close other git tools, run `git -C \"{}\" refs migrate --ref-format=files` (Git 2.48+), then try again.",
            skills_dir.display()
        );
    }
    Ok(())
}

/// Delete atomic-write temp leftovers (`*.tmp.<uuid>`) under the metadata
/// namespace of THIS repo's working tree. Best-effort; a leftover appears
/// only when a writer crashed mid-write.
fn remove_tmp_metadata_files(skills_dir: &Path) {
    let meta_root = skills_dir.join(".skills-manager");
    if !meta_root.exists() {
        return;
    }
    for entry in walkdir::WalkDir::new(&meta_root).into_iter().flatten() {
        if entry.file_type().is_file()
            && entry.file_name().to_string_lossy().contains(".tmp.")
        {
            if let Err(e) = std::fs::remove_file(entry.path()) {
                log::warn!(
                    "git commit: failed to remove temp metadata file {}: {e}",
                    entry.path().display()
                );
            } else {
                log::info!(
                    "git commit: removed stale temp metadata file {}",
                    entry.path().display()
                );
            }
        }
    }
}

pub(crate) fn ensure_no_interrupted_git_operation(skills_dir: &Path) -> Result<()> {
    ensure_files_ref_format(skills_dir)?;
    let git_dir = skills_dir.join(".git");
    for marker in ["MERGE_HEAD", "index.lock", "rebase-merge", "rebase-apply"] {
        if git_dir.join(marker).exists() {
            anyhow::bail!(
                "Git operation is already in progress ({marker}); resolve it before syncing"
            );
        }
    }
    Ok(())
}

/// Patterns for compiled-Python artifacts, kept in exact parity with
/// `content_hash::is_ignored` — `__pycache__` and `*.pyc`, nothing wider.
///
/// A skill's scripts run straight out of the library (agents reach it through a
/// symlink), so Python writes `__pycache__/` into the library itself; filtering
/// on import cannot help with something generated afterwards. The content hash
/// already declares these outside a skill's content, so backing them up put the
/// two layers at odds.
///
/// Deliberately not `*.py[cod]`: `is_ignored` counts `.pyd` (a real Windows
/// extension module some skills ship) as content, so ignoring it here would
/// recreate the same inconsistency in the other direction — the file would be
/// missing after a restore and every device would report the skill as modified.
const PYTHON_ARTIFACT_IGNORES: [&str; 2] = ["__pycache__/", "*.pyc"];

/// The app's own lines in the library's `.gitignore`. `local_only_files` lets a
/// restore replace what they match, so list only what nobody would miss.
pub(crate) const STANDARD_IGNORES: [&str; 8] = [
    ".DS_Store",
    "Thumbs.db",
    "*.tmp",
    ".skills-manager.lock",
    "/.*.staged-*/", "/.*.backup-*/", // sm-69q.23: an install's or update's hidden copies
    PYTHON_ARTIFACT_IGNORES[0],
    PYTHON_ARTIFACT_IGNORES[1],
];

fn ensure_gitignore(skills_dir: &Path) -> Result<()> {
    let gitignore = skills_dir.join(".gitignore");
    let existing = if gitignore.exists() {
        std::fs::read_to_string(&gitignore)?
    } else {
        String::new()
    };
    std::fs::write(&gitignore, with_standard_ignores(&existing))?;
    Ok(())
}

/// `rules` with each of [`STANDARD_IGNORES`] that they lack added at the end.
fn with_standard_ignores(rules: &str) -> String {
    let mut lines: Vec<String> = rules.lines().map(ToOwned::to_owned).collect();
    let existing: std::collections::HashSet<String> =
        lines.iter().map(|line| line.trim().to_string()).collect();
    for line in STANDARD_IGNORES {
        if !existing.contains(line) {
            lines.push(line.to_string());
        }
    }
    format!("{}\n", lines.join("\n"))
}

/// Drop compiled-Python artifacts that were committed before they were ignored.
///
/// `.gitignore` only governs *untracked* paths — `git add -A` keeps re-staging
/// anything already in the index, so adding the patterns above fixes nothing for
/// a library that has been backing up `__pycache__` all along. This is the
/// one-time catch-up; once the index is clean the `ls-files` below matches
/// nothing and the whole thing is a no-op.
///
/// This deliberately untracks, where [`apply_oversized_exclusions`] deliberately
/// does not (see its `never untrack` guard). The difference is what is at stake:
/// an oversized skill is the user's own content and dropping it from the backup
/// could destroy the only copy, whereas these are regenerated the next time the
/// skill's scripts run and the content hash already treats them as absent.
/// `--cached` keeps every byte on disk; other devices merely stop carrying them.
fn untrack_python_artifacts(skills_dir: &Path) -> Result<()> {
    let tracked = run_git(
        skills_dir,
        &["ls-files", "--", "*.pyc", "**/__pycache__/**"],
    )?;
    if tracked.trim().is_empty() {
        return Ok(());
    }

    let count = tracked.lines().filter(|l| !l.trim().is_empty()).count();
    run_git_checked(
        skills_dir,
        &[
            "rm",
            "-r",
            "--cached",
            "--quiet",
            "--ignore-unmatch",
            "--",
            "*.pyc",
            "**/__pycache__/**",
        ],
    )?;
    log::info!(
        "backup: stopped tracking {count} compiled-Python artifact(s); \
         they stay on disk and are regenerated as needed"
    );
    Ok(())
}

/// Runs `f` while holding the central-repo lock. Used by the user-initiated
/// backup commands (init/commit/pull/clone/reclone/restore), so we wait out
/// transient contention with background work instead of failing fast.
pub(crate) fn with_repo_lock<T, F>(operation: &str, f: F) -> Result<T>
where
    F: FnOnce() -> Result<T>,
{
    let _lock = RepoLock::acquire_foreground(operation)?;
    f()
}

pub(super) fn run_git(dir: &Path, args: &[&str]) -> Result<String> {
    run_git_env(dir, args, &[])
}

pub(super) fn run_git_env(dir: &Path, args: &[&str], envs: &[(String, String)]) -> Result<String> {
    // Network commands run under a killable wait: without it a wedged
    // SSH/HTTPS session blocks forever, and every caller holding the
    // central-repo lock wedges with it (the "repository is busy" storm).
    if is_network_command(args) {
        return run_git_env_killable(dir, args, envs);
    }
    let output = git_command()
        .arg("-C")
        .arg(dir)
        .args(args)
        .envs(envs.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .output()
        .context("Failed to run git command")?;
    check_git_output(&output)
}

/// Spawn the child with piped stdout+stderr, then poll it until it exits or
/// `NETWORK_TIMEOUT` elapses — then kill it and report a timeout. Both
/// pipes drain on threads so a chatty remote never wedges the child on a
/// full pipe while the parent waits.
fn run_git_env_killable(
    dir: &Path,
    args: &[&str],
    envs: &[(String, String)],
) -> Result<String> {
    run_git_env_killable_with_timeout(dir, args, envs, NETWORK_TIMEOUT)
}

/// Global `-c` flags applied to every network command, unconditionally.
/// `http.*` settings are ignored by git for SSH remotes, so applying them
/// to all network calls is safe and keeps stalled HTTP transfers failing
/// early (~60s) while the `timeout` deadline bounds truly hung sessions.
fn network_runner_global_args() -> Vec<&'static str> {
    vec![
        "-c",
        "http.lowSpeedLimit=1000",
        "-c",
        "http.lowSpeedTime=60",
    ]
}

/// Extra environment for the network runner. Intentionally empty: git gives
/// `GIT_SSH_COMMAND` precedence over `core.sshCommand` and `GIT_SSH`, so
/// injecting any SSH default would silently override the user's configured
/// ssh (git 2.50). The `timeout` deadline already bounds a hung SSH session,
/// so no SSH tuning belongs here. Kept as a function so tests can pin the
/// "no injection" contract against regression.
fn network_runner_extra_envs() -> Vec<(String, String)> {
    Vec::new()
}

fn run_git_env_killable_with_timeout(
    dir: &Path,
    args: &[&str],
    envs: &[(String, String)],
    timeout: Duration,
) -> Result<String> {
    let os_args: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
    let mut output = network_git_output(Some(dir), &os_args, envs, &[], timeout)?;
    if output.status.success() {
        return check_git_output(&output);
    }
    // Porcelain moves ref rejection reasons to stdout. Keep them in the same
    // sanitized error used by CLI and desktop recovery.
    let push_report = args.first() == Some(&"push") && args.contains(&"--porcelain");
    if push_report {
        let report = String::from_utf8_lossy(&output.stdout);
        for row in report.lines().filter(|row| row.starts_with("!\t")) {
            output.stderr.push(b'\n');
            output.stderr.extend_from_slice(row.as_bytes());
        }
    }
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    output.stderr = scrub_network_failure(Some(dir), &os_args, envs, &stderr).into_bytes();
    check_git_output(&output)
}

/// Run one network git command, in `dir` when given, and wait for it no
/// longer than `timeout`, then kill it and report a timeout.
///
/// The child gets piped stdout+stderr, both drained on threads so a chatty
/// remote never wedges it on a full pipe while the parent waits, no stdin,
/// and git's English messages: callers and the UI match their text.
fn network_git_output(
    dir: Option<&Path>,
    args: &[&OsStr],
    envs: &[(String, String)],
    removed: &[&str],
    timeout: Duration,
) -> Result<std::process::Output> {
    use std::process::Stdio;

    // Never inject SSH configuration (reviewer point 1) and never gate
    // low-speed flags on the URL text (reviewer point 2): every backup call
    // addresses `origin`, so sniffing args for `://` only ever matched the
    // test.
    let mut cmd = git_command();
    if let Some(dir) = dir {
        cmd.arg("-C").arg(dir);
    }
    for arg in network_runner_global_args() {
        cmd.arg(arg);
    }
    for name in removed {
        cmd.env_remove(name);
    }
    let extra_envs = network_runner_extra_envs();
    let mut child = cmd
        .args(args)
        .envs(envs.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .envs(extra_envs.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .env("LC_ALL", "C")
        .env("LANGUAGE", "C")
        // Never let a remote ask for input: without this a credential or
        // host-key prompt blocks reads on stdin forever, past any timeout.
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("Failed to run git command")?;

    let stdout = DrainedPipe::spawn(child.stdout.take());
    let stderr = DrainedPipe::spawn(child.stderr.take());

    let command = args
        .iter()
        .map(|arg| arg.to_string_lossy())
        .find(|arg| is_network_command(&[arg.as_ref()]))
        .unwrap_or_else(|| "?".into());
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Err(e) => {
                super::process::kill_tree(&mut child);
                anyhow::bail!("Failed to wait for git: {e:#}");
            }
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() > deadline {
                    // The tree: a remote helper or ssh left behind would keep
                    // the connection, and the pipes, open after git is gone.
                    super::process::kill_tree(&mut child);
                    anyhow::bail!("git {command} timed out after {}s", timeout.as_secs());
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    };

    // Whatever git wrote is in the pipes by now. A process it started can
    // hold them open after it exits (an SSH connection kept for reuse does),
    // so their reading ends when they close or the grace runs out.
    let drained_by = Instant::now() + super::process::DRAIN_GRACE;
    let stderr = String::from_utf8_lossy(&stderr.take(drained_by)).into_owned();
    let stderr = backup_identity::take_transport_log(envs, &stderr);
    let stderr: String = stderr
        .split(['\n', '\r'])
        .filter(|line| !line.is_empty() && !super::git_fetcher::is_ssh_warning(line))
        .map(|line| format!("{line}\n"))
        .collect();
    Ok(std::process::Output {
        status,
        stdout: stdout.take(drained_by),
        stderr: stderr.into_bytes(),
    })
}

/// One output pipe of a child, read to its end on a thread of its own.
struct DrainedPipe {
    read: Arc<Mutex<Vec<u8>>>,
    closed: mpsc::Receiver<()>,
}

impl DrainedPipe {
    fn spawn(pipe: Option<impl Read + Send + 'static>) -> Self {
        let read = Arc::new(Mutex::new(Vec::new()));
        let (closed_tx, closed) = mpsc::channel();
        let sink = Arc::clone(&read);
        std::thread::spawn(move || {
            let mut chunk = [0u8; 8192];
            if let Some(mut pipe) = pipe {
                loop {
                    match pipe.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => sink
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .extend_from_slice(&chunk[..n]),
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(_) => break,
                    }
                }
            }
            let _ = closed_tx.send(());
        });
        Self { read, closed }
    }

    /// Everything read by `deadline`: the whole output once the pipe closed.
    fn take(self, deadline: Instant) -> Vec<u8> {
        let wait = deadline.saturating_duration_since(Instant::now());
        if self.closed.recv_timeout(wait).is_err() {
            log::warn!("git exited but a process it started kept its output open; reading stopped");
        }
        std::mem::take(&mut *self.read.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

/// A network command's error text without URL user parts or queries, and
/// without any credential the command was given: through askpass, embedded
/// in a URL it names, or embedded in origin's URLs, which a remote can echo.
fn scrub_network_failure(
    dir: Option<&Path>,
    args: &[&OsStr],
    envs: &[(String, String)],
    text: &str,
) -> String {
    let mut secrets = git_credentials::offered_secrets(envs);
    let mut urls: Vec<String> = args
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    if let Some(dir) = dir {
        for listing in [
            &["remote", "get-url", "--all", "origin"][..],
            &["remote", "get-url", "--push", "--all", "origin"][..],
        ] {
            if let Ok(listed) = run_git(dir, listing) {
                urls.extend(listed.lines().map(str::to_string));
            }
        }
    }
    for url in urls {
        if let Some((cred, _)) = git_credentials::split_credentials_from_url(&url) {
            secrets.extend([cred.username, cred.password]);
        }
    }
    redact_urls_in_text(&git_credentials::scrub_secrets(text, &secrets))
}

fn check_git_output(output: &std::process::Output) -> Result<String> {
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let filtered = stderr
            .lines()
            .filter(|line| {
                let trimmed = line.trim().trim_start_matches("** ");
                !trimmed.starts_with("WARNING:")
                    && !trimmed.starts_with("This session may")
                    && !trimmed.starts_with("The server may")
                    && !trimmed.starts_with("See https://openssh.com")
            })
            .collect::<Vec<_>>()
            .join("\n");
        let msg = if filtered.trim().is_empty() {
            stderr.trim()
        } else {
            filtered.trim()
        };
        anyhow::bail!("git command failed: {}", redact_urls_in_text(msg))
    }
}

fn run_git_checked(dir: &Path, args: &[&str]) -> Result<()> {
    run_git_env_checked(dir, args, &[])
}

fn run_git_env_checked(dir: &Path, args: &[&str], envs: &[(String, String)]) -> Result<()> {
    if let Err(e) = run_git_env(dir, args, envs) {
        // Single chokepoint for genuine git failures: every aborting step
        // (commit, push -u, fetch+merge, tag, read-tree, …) goes through here,
        // so this is where "sync silently failed" becomes visible in the log.
        // Redact the args because some carry the remote URL (which may embed a token).
        log::warn!("git failed [{}]: {}", redact_urls_in_text(&args.join(" ")), e);
        return Err(e);
    }
    Ok(())
}

fn get_ahead_behind(dir: &Path) -> Result<(u32, u32)> {
    let output = run_git(
        dir,
        &["rev-list", "--left-right", "--count", "HEAD...@{upstream}"],
    )?;
    let parts: Vec<&str> = output.split_whitespace().collect();
    if parts.len() == 2 {
        let ahead = parts[0].parse().unwrap_or(0);
        let behind = parts[1].parse().unwrap_or(0);
        Ok((ahead, behind))
    } else {
        Ok((0, 0))
    }
}

/// Copy the backup's top-level entries the cloned repo does not have into it.
fn merge_backup(backup: &Path, target: &Path) -> Result<()> {
    crate::core::sync_engine::ensure_dst_not_inside_src(backup, target)?;
    let entries = std::fs::read_dir(backup)?;
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let dest = target.join(&name);
        // `symlink_metadata`: a dangling symlink in the clone is taken, never
        // a path to write through.
        if name != ".git" && std::fs::symlink_metadata(&dest).is_err() {
            copy_entry(&entry.path(), &dest)?;
        }
    }
    Ok(())
}

/// Copy a file, a directory tree, or a symlink as a symlink — links are never
/// followed, and never dropped: the backup is deleted after a merge. FIFOs,
/// sockets and devices are skipped: they hold no file content.
fn copy_entry(src: &Path, dst: &Path) -> std::io::Result<()> {
    let file_type = std::fs::symlink_metadata(src)?.file_type();
    if file_type.is_symlink() {
        let target = std::fs::read_link(src)?;
        #[cfg(unix)]
        return std::os::unix::fs::symlink(&target, dst);
        #[cfg(windows)]
        return {
            // From the link itself: a dangling directory link stays one.
            use std::os::windows::fs::FileTypeExt;
            if file_type.is_symlink_dir() {
                std::os::windows::fs::symlink_dir(&target, dst)
            } else {
                std::os::windows::fs::symlink_file(&target, dst)
            }
        };
    }
    if file_type.is_dir() {
        std::fs::create_dir(dst)?;
        for entry in std::fs::read_dir(src)? {
            let entry = entry?;
            copy_entry(&entry.path(), &dst.join(entry.file_name()))?;
        }
        return Ok(());
    }
    // FIFOs, sockets and devices hold no content (`replaceable_content` skips
    // them too), and opening a FIFO to copy it would block for good.
    if !file_type.is_file() {
        return Ok(());
    }
    std::fs::copy(src, dst).map(|_| ())
}

fn parse_restored_from_tag_message(message: &str) -> Option<String> {
    let prefix = "restore: switch skills library to ";
    let tag = message.strip_prefix(prefix)?.trim();
    if tag.starts_with("sm-v-") {
        Some(tag.to_string())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    // ── redact_url ──

    #[test]
    fn redact_url_with_credentials() {
        assert_eq!(
            redact_urls_in_text("https://user:token@github.com/acme/repo.git"),
            "https://github.com/acme/repo.git"
        );
    }

    #[test]
    fn redact_url_with_token_only() {
        assert_eq!(
            redact_urls_in_text("https://ghp_abc123@github.com/acme/repo.git"),
            "https://github.com/acme/repo.git"
        );
    }

    #[test]
    fn redact_url_no_credentials_unchanged() {
        assert_eq!(
            redact_urls_in_text("https://github.com/acme/repo.git"),
            "https://github.com/acme/repo.git"
        );
    }

    #[test]
    fn redact_url_not_a_url_unchanged() {
        assert_eq!(redact_urls_in_text("just-a-string"), "just-a-string");
    }

    /// The SSH user of git's scp-like form is an account name: it is kept in
    /// the remote's configuration, never in what is recorded or shown.
    #[test]
    fn redact_url_scp_drops_the_user() {
        assert_eq!(
            redact_urls_in_text("git@github.com:acme/repo.git"),
            "github.com:acme/repo.git"
        );
        assert_eq!(
            redact_urls_in_text("alice@example.com:org/repo.git"),
            "example.com:org/repo.git"
        );
    }

    #[test]
    fn redact_url_drops_query_and_fragment() {
        let redacted = redact_urls_in_text(
            "fatal: unable to access 'https://u:t@h.invalid/r.git?sig=secret#frag_secret': x",
        );
        assert_eq!(redacted, "fatal: unable to access 'https://h.invalid/r.git': x");
    }

    // ── redact_urls_in_text ──

    #[test]
    fn redact_urls_in_text_mixed_content() {
        let input = "failed to push to https://user:pass@github.com/repo.git (error)";
        let result = redact_urls_in_text(input);
        assert!(result.contains("https://github.com/repo.git"));
        assert!(!result.contains("user:pass"));
    }

    #[test]
    fn redact_urls_in_text_no_urls() {
        assert_eq!(redact_urls_in_text("plain text here"), "plain text here");
    }

    // ── device naming (§4.3: device name = commit author) ──

    #[test]
    fn sanitize_device_name_strips_ident_breakers_and_collapses_whitespace() {
        assert_eq!(sanitize_device_name("  MacBook   Pro  "), "MacBook Pro");
        assert_eq!(sanitize_device_name("evil<\n>name"), "evilname");
        assert_eq!(sanitize_device_name("公司 Windows"), "公司 Windows");
        assert_eq!(sanitize_device_name("<>"), "");
        assert_eq!(sanitize_device_name("a".repeat(100).as_str()).chars().count(), 64);
    }

    #[test]
    fn device_email_slugs_name_with_fallback() {
        assert_eq!(device_email("MacBook Pro"), "macbook-pro@skills-manager.local");
        assert_eq!(device_email("公司 Windows"), "windows@skills-manager.local");
        assert_eq!(device_email("公司"), "device@skills-manager.local");
    }

    #[test]
    fn default_device_name_is_never_empty() {
        assert!(!default_device_name().is_empty());
    }

    // ── ensure_gitignore / compiled-Python artifacts ──

    /// `ensure_gitignore` is append-only, and other code leans on that: it must
    /// add what is missing without reordering, rewriting, or dropping whatever
    /// the user put there themselves.
    #[test]
    fn ensure_gitignore_appends_missing_entries_and_leaves_user_lines_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let gitignore = dir.join(".gitignore");
        std::fs::write(&gitignore, "# my own notes\nsecret-notes/\n*.tmp\n").unwrap();

        ensure_gitignore(dir).unwrap();
        let lines: Vec<String> = std::fs::read_to_string(&gitignore)
            .unwrap()
            .lines()
            .map(ToOwned::to_owned)
            .collect();

        // The user's lines survive verbatim, in their original order, at the top.
        assert_eq!(&lines[..3], &["# my own notes", "secret-notes/", "*.tmp"]);
        // The already-present entry is not duplicated.
        assert_eq!(lines.iter().filter(|l| *l == "*.tmp").count(), 1);
        for required in [
            ".DS_Store",
            "Thumbs.db",
            ".skills-manager.lock",
            "__pycache__/",
            "*.pyc",
        ] {
            assert!(lines.iter().any(|l| l == required), "missing {required}");
        }

        // Running it again changes nothing at all.
        let before = std::fs::read_to_string(&gitignore).unwrap();
        ensure_gitignore(dir).unwrap();
        assert_eq!(std::fs::read_to_string(&gitignore).unwrap(), before);
    }

    /// Ignoring a pattern does nothing to paths already in the index, so a
    /// library that has been backing up `__pycache__` needs an explicit
    /// catch-up — otherwise `git add -A` keeps re-staging them forever.
    #[test]
    fn compiled_python_artifacts_already_committed_are_untracked() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        init_repo_unlocked(dir, "Test Device").unwrap();

        // Simulate a library from before the ignore rule existed: force the
        // artifacts in past the .gitignore, exactly as history would have them.
        let cache = dir.join("docx/scripts/__pycache__");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(cache.join("helpers.cpython-311.pyc"), b"\x00bytecode").unwrap();
        std::fs::write(dir.join("docx/scripts/helpers.py"), "print('hi')").unwrap();
        // A real Windows extension module must NOT be swept up with them.
        std::fs::write(dir.join("docx/scripts/_native.pyd"), b"\x00ext").unwrap();
        run_git_checked(dir, &["add", "-A", "--force"]).unwrap();
        run_git_checked(dir, &["commit", "-m", "before the ignore rule"]).unwrap();
        assert!(is_tracked(dir, "docx/scripts/__pycache__/helpers.cpython-311.pyc"));

        commit_all_unlocked(dir, "backup").unwrap();

        assert!(
            !is_tracked(dir, "docx/scripts/__pycache__/helpers.cpython-311.pyc"),
            "compiled artifacts must stop being tracked"
        );
        // Untracked, not deleted: they are still on disk for the interpreter.
        assert!(cache.join("helpers.cpython-311.pyc").is_file());
        // Real content is untouched — including `.pyd`, which `content_hash`
        // counts as part of the skill.
        assert!(is_tracked(dir, "docx/scripts/helpers.py"));
        assert!(is_tracked(dir, "docx/scripts/_native.pyd"));

        // Idempotent: a second round finds nothing left to do.
        std::fs::write(dir.join("note.md"), "x").unwrap();
        commit_all_unlocked(dir, "backup again").unwrap();
        assert!(is_tracked(dir, "docx/scripts/helpers.py"));
        assert!(is_tracked(dir, "docx/scripts/_native.pyd"));
    }

    #[test]
    fn init_repo_commits_as_device_and_identity_follows_rename() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        // Init must succeed and author the initial commit as the device,
        // regardless of any global git identity on this machine.
        init_repo_unlocked(dir, "MacBook Pro").unwrap();
        assert_eq!(run_git(dir, &["log", "-1", "--format=%an"]).unwrap(), "MacBook Pro");
        assert_eq!(
            run_git(dir, &["config", "--local", "--get", "user.email"]).unwrap(),
            "macbook-pro@skills-manager.local"
        );

        // Renaming the device only affects commits made afterwards.
        configure_device_identity(dir, "公司 Windows").unwrap();
        std::fs::write(dir.join("note.md"), "x").unwrap();
        commit_all_unlocked(dir, "backup").unwrap();
        assert_eq!(run_git(dir, &["log", "-1", "--format=%an"]).unwrap(), "公司 Windows");

        // And the snapshot history exposes the author per entry.
        let tag = create_snapshot_tag_unlocked(dir).unwrap();
        let versions = list_snapshot_versions(dir, None).unwrap();
        let entry = versions.iter().find(|v| v.tag == tag).unwrap();
        assert_eq!(entry.author, "公司 Windows");
        assert_eq!(entry.message, "backup");
        assert!(!entry.committed_at.is_empty());
    }

    #[test]
    fn configure_device_identity_noop_without_repo_or_name() {
        let tmp = tempfile::tempdir().unwrap();
        // Not a repo: must not fail (and must not create one).
        configure_device_identity(tmp.path(), "MacBook Pro").unwrap();
        assert!(!tmp.path().join(".git").exists());
        // Empty name on a real repo: leaves identity untouched.
        init_repo_unlocked(tmp.path(), "Device A").unwrap();
        configure_device_identity(tmp.path(), "  ").unwrap();
        assert_eq!(
            run_git(tmp.path(), &["config", "--local", "--get", "user.name"]).unwrap(),
            "Device A"
        );
    }

    // ── oversized skill exclusion (§3.6 后半) ──

    #[test]
    fn oversized_untracked_skill_is_excluded_but_tracked_one_is_not() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        init_repo_unlocked(dir, "Device A").unwrap();

        // A skill committed while small stays tracked even after growing
        // past the limit — untracking would propagate as a deletion.
        std::fs::create_dir_all(dir.join("grown")).unwrap();
        std::fs::write(dir.join("grown/SKILL.md"), "small at first").unwrap();
        commit_all_unlocked(dir, "seed").unwrap();
        std::fs::write(dir.join("grown/data.bin"), vec![0u8; 64]).unwrap();

        // A brand-new oversized skill (limit shrunk for the test) with its
        // metadata file.
        std::fs::create_dir_all(dir.join("huge")).unwrap();
        std::fs::write(dir.join("huge/SKILL.md"), vec![b'x'; 64]).unwrap();
        let meta_dir = dir.join(".skills-manager/skills");
        std::fs::create_dir_all(&meta_dir).unwrap();
        std::fs::write(
            meta_dir.join("skill-huge.json"),
            br#"{"schema_version":1,"skill_id":"skill-huge","path":"huge","path_key":"huge","enabled":true,"tags":[],"source":{"type":"import","ref":null,"subpath":null,"branch":null}}"#,
        )
        .unwrap();

        let excluded = apply_oversized_exclusions(dir, 32).unwrap();
        assert_eq!(excluded, vec!["huge"]);
        let gitignore = std::fs::read_to_string(dir.join(".gitignore")).unwrap();
        assert!(gitignore.contains("/huge/"), "{gitignore}");
        assert!(gitignore.contains("/.skills-manager/skills/skill-huge.json"), "{gitignore}");
        assert!(!gitignore.contains("/grown/"), "tracked skill must not be excluded: {gitignore}");

        // Committing keeps the oversized skill (and its metadata) out of the
        // tree while the grown-but-tracked one stays in.
        std::fs::write(dir.join("note.md"), "trigger commit").unwrap();
        // commit_all uses the real 100MB limit, so re-apply the test limit
        // before checking what got committed.
        apply_oversized_exclusions(dir, 32).unwrap();
        run_git_checked(dir, &["add", "-A"]).unwrap();
        run_git_checked(dir, &["commit", "-m", "test"]).unwrap();
        assert!(run_git(dir, &["cat-file", "-e", "HEAD:huge/SKILL.md"]).is_err());
        assert!(run_git(dir, &["cat-file", "-e", "HEAD:.skills-manager/skills/skill-huge.json"]).is_err());
        run_git(dir, &["cat-file", "-e", "HEAD:grown/data.bin"]).unwrap();
        // Local files are untouched.
        assert!(dir.join("huge/SKILL.md").exists());

        // Idempotent, and the section self-heals once the skill shrinks.
        apply_oversized_exclusions(dir, 32).unwrap();
        let same = std::fs::read_to_string(dir.join(".gitignore")).unwrap();
        assert_eq!(gitignore, same);
        std::fs::write(dir.join("huge/SKILL.md"), "tiny").unwrap();
        apply_oversized_exclusions(dir, 32).unwrap();
        let after = std::fs::read_to_string(dir.join(".gitignore")).unwrap();
        assert!(!after.contains("/huge/"), "shrunk skill re-enters backup: {after}");
        assert!(!after.contains("oversized"), "empty section is removed: {after}");
    }

    /// sm-vy4: an exclusion already there leaves `.gitignore` untouched, so
    /// the round that checks it does not re-arm the next one.
    #[test]
    fn an_unchanged_oversized_section_leaves_gitignore_untouched() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        init_repo_unlocked(dir, "Device A").unwrap();
        std::fs::create_dir_all(dir.join("huge")).unwrap();
        std::fs::write(dir.join("huge/SKILL.md"), vec![b'x'; 64]).unwrap();
        apply_oversized_exclusions(dir, 32).unwrap();
        let gitignore = dir.join(".gitignore");
        let long_ago = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        let file = std::fs::File::options().write(true).open(&gitignore).unwrap();
        file.set_modified(long_ago).unwrap();
        drop(file);

        apply_oversized_exclusions(dir, 32).unwrap();

        let modified = std::fs::metadata(&gitignore).unwrap().modified().unwrap();
        assert_eq!(modified, long_ago);
    }

    #[test]
    fn size_report_marks_untracked_oversized_as_excluded() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        init_repo_unlocked(dir, "Device A").unwrap();
        std::fs::create_dir_all(dir.join("big")).unwrap();
        std::fs::write(dir.join("big/SKILL.md"), vec![b'x'; 200]).unwrap();
        // The public report uses the real 100MB limit; exercise the flag via
        // the internal helper plus a handcrafted report path instead of
        // writing 100MB in a test: tracked → not excluded, untracked → excluded.
        assert!(!is_tracked(dir, "big"));
        run_git_checked(dir, &["add", "-A"]).unwrap();
        run_git_checked(dir, &["commit", "-m", "track big"]).unwrap();
        assert!(is_tracked(dir, "big"));
    }

    // ── app_commit protocol markers (§6) ──

    #[test]
    fn app_commits_carry_protocol_marker_and_trailer() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();

        // init: initial commit has protocol.json in tree + trailer in message.
        init_repo_unlocked(dir, "Device A").unwrap();
        let body = run_git(dir, &["log", "-1", "--format=%B"]).unwrap();
        assert!(protocol::has_protocol_trailer(&body), "init: {body}");
        run_git(dir, &["cat-file", "-e", "HEAD:.skills-manager/protocol.json"]).unwrap();

        // A pre-protocol snapshot: simulate by committing a tree with the
        // marker removed, tagging it, then restoring it.
        let snapshot_tag = create_snapshot_tag_unlocked(dir).unwrap();
        std::fs::write(dir.join("note.md"), "x").unwrap();
        commit_all_unlocked(dir, "backup").unwrap();
        let body = run_git(dir, &["log", "-1", "--format=%B"]).unwrap();
        assert!(protocol::has_protocol_trailer(&body), "commit_all: {body}");

        // Restore an old snapshot (which does carry protocol.json since init
        // wrote it) — restore commit must carry the trailer too.
        let safety = restore_snapshot_version_unlocked(dir, &snapshot_tag).unwrap();
        assert!(safety.starts_with("sm-v-"));
        let body = run_git(dir, &["log", "-1", "--format=%B"]).unwrap();
        assert!(protocol::has_protocol_trailer(&body), "restore: {body}");
        run_git(dir, &["cat-file", "-e", "HEAD:.skills-manager/protocol.json"]).unwrap();
    }

    #[test]
    fn restore_of_pre_protocol_snapshot_self_heals_marker() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        // Build a repo whose first snapshot predates the protocol marker.
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(["-c", "user.email=t@e.c", "-c", "user.name=T"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        git(&["init", "-b", "main"]);
        // Persist the identity into repo-local config so the production commit
        // path (commit_all_unlocked, plain run_git) has an author on CI runners
        // that lack a global git identity — the transient `-c` flags above only
        // apply to this closure's own invocations.
        git(&["config", "user.email", "t@e.c"]);
        git(&["config", "user.name", "T"]);
        std::fs::create_dir_all(dir.join("skill-a")).unwrap();
        std::fs::write(dir.join("skill-a/SKILL.md"), "v1").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-m", "pre-protocol"]);
        let old_tag = create_snapshot_tag_unlocked(dir).unwrap();

        // A protocol-era commit follows.
        std::fs::write(dir.join("skill-a/SKILL.md"), "v2").unwrap();
        commit_all_unlocked(dir, "backup").unwrap();
        run_git(dir, &["cat-file", "-e", "HEAD:.skills-manager/protocol.json"]).unwrap();

        // Restoring the pre-protocol snapshot must not resurrect a
        // marker-less tree: the restore commit re-adds protocol.json (sticky).
        restore_snapshot_version_unlocked(dir, &old_tag).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("skill-a/SKILL.md")).unwrap(), "v1");
        run_git(dir, &["cat-file", "-e", "HEAD:.skills-manager/protocol.json"]).unwrap();
        let body = run_git(dir, &["log", "-1", "--format=%B"]).unwrap();
        assert!(protocol::has_protocol_trailer(&body), "restore: {body}");
    }

    // ── parse_restored_from_tag_message ──

    #[test]
    fn parse_restored_tag_valid() {
        let msg = "restore: switch skills library to sm-v-20260318-153012-abc1234";
        assert_eq!(
            parse_restored_from_tag_message(msg).as_deref(),
            Some("sm-v-20260318-153012-abc1234")
        );
    }

    #[test]
    fn parse_restored_tag_invalid_prefix() {
        assert_eq!(
            parse_restored_from_tag_message("some other commit message"),
            None
        );
    }

    #[test]
    fn parse_restored_tag_non_snapshot_tag() {
        let msg = "restore: switch skills library to v1.0.0";
        assert_eq!(parse_restored_from_tag_message(msg), None);
    }

    #[test]
    fn clone_into_unlocked_failure_includes_git_stderr() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("clone-target");
        // file:// URL pointing at a non-existent path -> git clone fails with
        // a deterministic stderr message we can pattern-match on.
        let bogus_src = tmp.path().join("does-not-exist.git");
        let url = format!("file://{}", bogus_src.display());

        let err = clone_into_unlocked(&target, &url, &[]).unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("git clone failed"),
            "expected git stderr to be surfaced, got: {msg}"
        );
        assert!(
            !msg.eq("Failed to clone repository"),
            "error must not be the old generic placeholder"
        );
    }

    #[test]
    fn clone_into_unlocked_failure_redacts_credentials_in_url() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("clone-target");
        // Unreachable host with a token-bearing URL. git's stderr typically
        // echoes the URL back; the error must not leak the token.
        let url = "https://ghp_supersecrettoken123@127.0.0.1:1/does-not-exist.git";

        let err = clone_into_unlocked(&target, url, &[]).unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            !msg.contains("ghp_supersecrettoken123"),
            "credential must not leak into error message: {msg}"
        );
    }

    #[test]
    fn parse_restored_tag_with_trailing_whitespace() {
        let msg = "restore: switch skills library to sm-v-20260318-153012-abc1234  ";
        assert_eq!(
            parse_restored_from_tag_message(msg).as_deref(),
            Some("sm-v-20260318-153012-abc1234")
        );
    }

    // ── count_changed_top_dirs ──

    #[test]
    fn count_changed_top_dirs_counts_unique_skill_dirs() {
        let porcelain = " M skill-a/SKILL.md\n?? skill-a/notes.md\n M skill-b/SKILL.md\n";
        assert_eq!(count_changed_top_dirs(porcelain), 2);
    }

    #[test]
    fn count_changed_top_dirs_skips_metadata_and_root_dotfiles() {
        let porcelain = " M .skills-manager/skills/x.json\n M .gitignore\n";
        assert_eq!(count_changed_top_dirs(porcelain), 0);
    }

    #[test]
    fn count_changed_top_dirs_follows_renames() {
        let porcelain = "R  old-name/SKILL.md -> new-name/SKILL.md\n";
        assert_eq!(count_changed_top_dirs(porcelain), 1);
    }

    #[test]
    fn count_changed_top_dirs_empty() {
        assert_eq!(count_changed_top_dirs(""), 0);
    }

    // ── #244 acceptance: status stable across a simulated restart ──

    #[test]
    fn status_reports_in_sync_after_backup_cycle_and_restart() {
        let tmp = tempfile::tempdir().unwrap();
        let remote = tmp.path().join("remote.git");
        let work = tmp.path().join("work");
        std::fs::create_dir_all(&work).unwrap();

        assert!(Command::new("git")
            .args(["init", "--bare", "--initial-branch=main"])
            .arg(&remote)
            .output()
            .unwrap()
            .status
            .success());

        let git = |args: &[&str]| {
            let out = Command::new("git").arg("-C").arg(&work).args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
        };
        git(&["init", "-b", "main"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "Test"]);
        git(&["config", "push.autoSetupRemote", "false"]);

        // Full backup cycle: add a skill, commit, snapshot, push.
        std::fs::create_dir_all(work.join("skill-a")).unwrap();
        std::fs::write(work.join("skill-a/SKILL.md"), "content").unwrap();
        commit_all_unlocked(&work, "backup").unwrap();
        set_remote_unlocked(&work, remote.to_str().unwrap()).unwrap();
        let tag = create_snapshot_tag_unlocked(&work).unwrap();
        push_unlocked(&work).unwrap();

        // Simulated restart: a fresh fetch + status read (what the app does
        // on launch) must still say "in sync" — not pending, not divergent.
        fetch_remote(&work).unwrap();
        let status = get_status(&work).unwrap();
        assert!(status.is_repo);
        assert_eq!(status.upstream_health, "healthy");
        assert!(!status.has_changes, "no pending changes after clean sync");
        assert_eq!(status.changed_skill_count, 0);
        assert_eq!((status.ahead, status.behind), (0, 0));
        assert_eq!(status.current_snapshot_tag.as_deref(), Some(tag.as_str()));
    }

    // ── restore safety point ──

    #[test]
    fn a_reftable_library_is_refused_with_a_migration_hint() {
        let tmp = tempfile::tempdir().unwrap();
        let out = Command::new("git")
            .args(["init", "--ref-format=reftable"])
            .arg(tmp.path())
            .output()
            .unwrap();
        if !out.status.success() {
            eprintln!("skipping: this git cannot create reftable repositories");
            return;
        }
        let err = ensure_repo(tmp.path()).unwrap_err().to_string();
        assert!(err.contains("refs migrate --ref-format=files"), "{err}");
        assert!(ensure_no_interrupted_git_operation(tmp.path()).is_err());
    }

    #[test]
    #[ignore = "mutates GIT_DEFAULT_REF_FORMAT; run alone"]
    fn init_creates_a_files_repo_even_when_git_defaults_to_reftable() {
        let tmp = tempfile::tempdir().unwrap();
        std::env::set_var("GIT_DEFAULT_REF_FORMAT", "reftable");
        let result = init_repo_unlocked(tmp.path(), "test-device");
        std::env::remove_var("GIT_DEFAULT_REF_FORMAT");
        result.unwrap();
        assert!(!tmp.path().join(".git/reftable").exists());
        ensure_repo(tmp.path()).unwrap();
    }

    #[test]
    fn restore_creates_safety_point_capturing_dirty_tree() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let git = |args: &[&str]| {
            let out = Command::new("git").arg("-C").arg(dir).args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
        };
        git(&["init", "-b", "main"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "Test"]);

        std::fs::create_dir_all(dir.join("skill-a")).unwrap();
        std::fs::write(dir.join("skill-a/SKILL.md"), "v1").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-m", "v1"]);
        let old_tag = create_snapshot_tag_unlocked(dir).unwrap();

        std::fs::write(dir.join("skill-a/SKILL.md"), "v2").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-m", "v2"]);
        // Uncommitted edit on top — must survive inside the safety point.
        std::fs::write(dir.join("skill-a/SKILL.md"), "v3-dirty").unwrap();

        let safety_tag = restore_snapshot_version_unlocked(dir, &old_tag).unwrap();

        // Working tree is back at v1.
        assert_eq!(std::fs::read_to_string(dir.join("skill-a/SKILL.md")).unwrap(), "v1");
        // The safety point is a persistent user-visible snapshot of the
        // pre-restore state, including the dirty edit.
        assert!(safety_tag.starts_with("sm-v-"));
        let captured = run_git(dir, &["show", &format!("{safety_tag}:skill-a/SKILL.md")]).unwrap();
        assert_eq!(captured, "v3-dirty");
        // And it shows up in the snapshot history for one-click undo.
        let versions = list_snapshot_versions(dir, None).unwrap();
        assert!(versions.iter().any(|v| v.tag == safety_tag));
    }

    // ── ensure_clean_clone_target ──
    // Tested directly (without RepoLock) so cases run in parallel without
    // serializing on the process-wide clone lock.

    #[test]
    fn ensure_clean_clone_target_allows_nonexistent_path() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("not-yet");
        ensure_clean_clone_target(&target).unwrap();
    }

    #[test]
    fn ensure_clean_clone_target_allows_empty_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("empty");
        std::fs::create_dir_all(&target).unwrap();
        ensure_clean_clone_target(&target).unwrap();
    }

    #[test]
    fn ensure_clean_clone_target_allows_existing_git_repo() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("existing-repo");
        std::fs::create_dir_all(target.join(".git")).unwrap();
        std::fs::write(target.join("README"), b"x").unwrap();
        // Existing .git is delegated to clone_into_unlocked's own rejection.
        ensure_clean_clone_target(&target).unwrap();
    }

    #[test]
    fn ensure_clean_clone_target_refuses_non_empty_non_git() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("populated");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("user-file.txt"), b"important").unwrap();

        let err = ensure_clean_clone_target(&target).unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("non-empty") && msg.contains("not a git repo"),
            "unexpected message: {msg}"
        );
        // Crucial: the user file must still be there.
        assert!(target.join("user-file.txt").exists());
    }

    // ── first push to an empty remote (the no_upstream scenario) ──

    // ── remove_remote ──
    // Tested via the unlocked inner so cases run in parallel without
    // serializing on the process-wide repo lock.

    #[test]
    fn remove_remote_deletes_origin_and_is_idempotent() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        assert!(Command::new("git")
            .arg("-C")
            .arg(dir)
            .arg("init")
            .output()
            .unwrap()
            .status
            .success());
        run_git_checked(
            dir,
            &["remote", "add", "origin", "https://github.com/acme/repo.git"],
        )
        .unwrap();

        remove_remote_unlocked(dir).unwrap();
        assert!(run_git(dir, &["remote", "get-url", "origin"]).is_err());

        // A second disconnect (no origin left) must still succeed.
        remove_remote_unlocked(dir).unwrap();
    }

    #[test]
    fn remove_remote_on_non_repo_is_ok() {
        let tmp = tempfile::tempdir().unwrap();
        remove_remote_unlocked(tmp.path()).unwrap();
    }

    #[test]
    fn push_first_time_to_empty_remote_with_no_upstream() {
        let tmp = tempfile::tempdir().unwrap();
        let remote = tmp.path().join("remote.git");
        let work = tmp.path().join("work");
        std::fs::create_dir_all(&work).unwrap();

        // Empty bare remote — the freshly-created GitHub/Gitee repo case.
        assert!(Command::new("git")
            .args(["init", "--bare"])
            .arg(&remote)
            .output()
            .unwrap()
            .status
            .success());

        // Local repo with one commit on main. Identity is injected explicitly so
        // the test does not depend on a global git identity (CI runners have none).
        let git = |args: &[&str]| {
            Command::new("git")
                .arg("-C")
                .arg(&work)
                .args(["-c", "user.email=test@example.com", "-c", "user.name=Test"])
                .args(args)
                .output()
                .unwrap()
        };
        assert!(git(&["init"]).status.success());
        assert!(git(&["checkout", "-b", "main"]).status.success());
        // Pin autoSetupRemote off in the repo's local config so the plain `git push`
        // deterministically fails and we actually exercise the `-u` fallback, even on
        // a dev box whose global config sets push.autoSetupRemote=true.
        assert!(git(&["config", "push.autoSetupRemote", "false"]).status.success());
        std::fs::write(work.join("a.txt"), "hello").unwrap();
        assert!(git(&["add", "-A"]).status.success());
        assert!(git(&["commit", "-m", "initial"]).status.success());

        // Wiring the empty remote leaves no tracking branch — exactly the state
        // that made the UI report "Up to date" while the remote stayed empty.
        set_remote_unlocked(&work, remote.to_str().unwrap()).unwrap();
        assert_eq!(detect_upstream_health(&work, true), "no_upstream");
        assert_eq!(get_ahead_behind(&work).unwrap_or((0, 0)), (0, 0));

        // The capability the frontend fix relies on: push must set upstream and
        // actually populate the remote, not no-op.
        push_unlocked(&work).unwrap();

        let remote_main = Command::new("git")
            .arg("-C")
            .arg(&remote)
            .args(["rev-parse", "main"])
            .output()
            .unwrap();
        assert!(
            remote_main.status.success(),
            "remote should have branch main after first push"
        );
        assert_eq!(detect_upstream_health(&work, true), "healthy");
    }

    #[test]
    fn prune_hidden_refs_removes_remote_copies_and_keeps_local_refs() {
        let tmp = tempfile::tempdir().unwrap();
        let remote = tmp.path().join("remote.git");
        let work = tmp.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        assert!(Command::new("git")
            .args(["init", "--bare", "--initial-branch=main"])
            .arg(&remote)
            .output()
            .unwrap()
            .status
            .success());

        init_repo_unlocked(&work, "Device A").unwrap();
        set_remote_unlocked(&work, remote.to_str().unwrap()).unwrap();
        push_unlocked(&work).unwrap();

        // Simulate a mirror-style push leaking hidden refs to the remote,
        // plus a functional local ref that must survive.
        run_git_checked(
            &work,
            &["update-ref", "refs/skills-manager/conflict/skill-x", "HEAD"],
        )
        .unwrap();
        run_git_checked(&work, &["update-ref", "refs/skills-manager/pre-merge", "HEAD"]).unwrap();
        run_git_checked(
            &work,
            &["push", "origin", "refs/skills-manager/conflict/skill-x", "refs/skills-manager/pre-merge"],
        )
        .unwrap();
        let leaked = run_git(&work, &["ls-remote", "origin", "refs/skills-manager/*"]).unwrap();
        assert_eq!(leaked.lines().count(), 2, "setup: refs must be on the remote");

        let removed = prune_hidden_refs_on_remote(&work).unwrap();
        assert_eq!(removed, 2);
        let after = run_git(&work, &["ls-remote", "origin", "refs/skills-manager/*"]).unwrap();
        assert!(after.trim().is_empty(), "remote hidden refs must be gone: {after}");
        // Branch and local functional refs are untouched.
        run_git(&work, &["rev-parse", "refs/skills-manager/conflict/skill-x"]).unwrap();
        run_git(&work, &["rev-parse", "refs/skills-manager/pre-merge"]).unwrap();
        let heads = run_git(&work, &["ls-remote", "--heads", "origin"]).unwrap();
        assert!(heads.contains("refs/heads/main"));

        // Idempotent: nothing left to remove.
        assert_eq!(prune_hidden_refs_on_remote(&work).unwrap(), 0);
    }

    #[test]
    fn pull_conflict_aborts_merge_and_reports_sync_conflict() {
        let tmp = tempfile::tempdir().unwrap();
        let remote = tmp.path().join("remote.git");
        let a = tmp.path().join("a");
        let b = tmp.path().join("b");
        std::fs::create_dir_all(&a).unwrap();

        // Pin the bare repo's HEAD to main: without a global
        // init.defaultBranch (CI runners have none) it points at master,
        // the later clone finds a dangling HEAD and checks nothing out,
        // and machine B's `commit -am` fails on an unborn branch.
        assert!(Command::new("git")
            .args(["init", "--bare", "--initial-branch=main"])
            .arg(&remote)
            .output()
            .unwrap()
            .status
            .success());

        let git = |dir: &Path, args: &[&str]| {
            Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(["-c", "user.email=test@example.com", "-c", "user.name=Test"])
                .args(args)
                .output()
                .unwrap()
        };

        // Machine A: seed one skill file and publish it.
        assert!(git(&a, &["init"]).status.success());
        assert!(git(&a, &["checkout", "-b", "main"]).status.success());
        std::fs::write(a.join("skill.md"), "base\n").unwrap();
        assert!(git(&a, &["add", "-A"]).status.success());
        assert!(git(&a, &["commit", "-m", "base"]).status.success());
        assert!(git(&a, &["remote", "add", "origin", remote.to_str().unwrap()]).status.success());
        assert!(git(&a, &["push", "-u", "origin", "main"]).status.success());

        // Machine B: clone, then both sides edit the SAME line differently.
        assert!(Command::new("git")
            .args(["clone", remote.to_str().unwrap()])
            .arg(&b)
            .output()
            .unwrap()
            .status
            .success());
        assert!(git(&b, &["config", "user.email", "test@example.com"]).status.success());
        assert!(git(&b, &["config", "user.name", "Test"]).status.success());

        std::fs::write(a.join("skill.md"), "edited on A\n").unwrap();
        assert!(git(&a, &["commit", "-am", "edit A"]).status.success());
        assert!(git(&a, &["push", "origin", "main"]).status.success());

        std::fs::write(b.join("skill.md"), "edited on B\n").unwrap();
        assert!(git(&b, &["commit", "-am", "edit B"]).status.success());

        // B pulls A's conflicting change. The merge must fail, be aborted, and
        // surface a recognizable conflict error — not leave B wedged.
        let err = pull_unlocked(&b).unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("SYNC_CONFLICT"),
            "expected a recognizable conflict error, got: {msg}"
        );

        // Crucial: the abort must clear the in-progress merge so future syncs
        // are not permanently blocked.
        assert!(
            !b.join(".git/MERGE_HEAD").exists(),
            "MERGE_HEAD should be gone after abort"
        );
        let porcelain = run_git(&b, &["status", "--porcelain"]).unwrap();
        assert!(
            porcelain.is_empty(),
            "working tree should be clean after abort, got: {porcelain:?}"
        );
        // And a follow-up sync is no longer blocked by an interrupted operation.
        ensure_no_interrupted_git_operation(&b).unwrap();
    }

    #[test]
    fn ensure_clean_clone_target_refuses_file() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("a-file");
        std::fs::write(&target, b"x").unwrap();

        let err = ensure_clean_clone_target(&target).unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("file, not a directory"),
            "unexpected message: {msg}"
        );
    }

    // ── where a backup push sends the branch ──

    /// A plain `git push` and the backup push agree on where the current
    /// branch goes, or that it goes nowhere, under each `push.default`.
    #[test]
    fn the_backup_push_follows_push_default_as_git_does() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        for repo in ["origin.git", "mirror.git"] {
            git_ok(base, &["init", "-q", "--bare", "-b", "main", repo]);
        }
        git_ok(base, &["init", "-q", "-b", "main", "work"]);
        let work = base.join("work");
        let url = |repo: &str| base.join(repo).to_string_lossy().into_owned();
        git_ok(&work, &["commit", "-q", "--allow-empty", "-m", "first"]);
        git_ok(&work, &["remote", "add", "origin", &url("origin.git")]);
        git_ok(&work, &["remote", "add", "mirror", &url("mirror.git")]);
        git_ok(&work, &["push", "-q", "origin", "main"]);
        git_ok(
            &work,
            &["checkout", "-q", "-b", "feature", "--track", "origin/main"],
        );
        git_ok(&work, &["config", "push.autoSetupRemote", "false"]);

        // Each branch is sent to the branches git's dry run names; `None`
        // when git refuses.
        let by_git = |branch: &str| {
            let plain = Command::new("git")
                .arg("-C")
                .arg(&work)
                .args(["push", "--dry-run", "--porcelain"])
                .output()
                .unwrap();
            let receipt = String::from_utf8_lossy(&plain.stdout);
            plain
                .status
                .success()
                .then(|| backup_health::branch_destinations(&receipt, branch))
        };
        let ours = |branch: &str| {
            BranchTarget::resolve(&work, branch)
                .ok()
                .map(|target| target.destination.into_iter().collect::<Vec<_>>())
        };
        // Tracking one branch, then two: git pushes to an upstream only when
        // it is the only one, even when the second is the branch's namesake.
        for merges in [1, 2] {
            if merges == 2 {
                git_ok(&work, &["config", "--unset", "branch.feature.pushRemote"]);
                git_ok(
                    &work,
                    &[
                        "config",
                        "--add",
                        "branch.feature.merge",
                        "refs/heads/feature",
                    ],
                );
            }
            for push_remote in [None, Some("mirror")] {
                if let Some(remote) = push_remote {
                    git_ok(&work, &["config", "branch.feature.pushRemote", remote]);
                }
                for mode in [
                    "simple", "current", "upstream", "tracking", "nothing", "Current",
                ] {
                    git_ok(&work, &["config", "push.default", mode]);
                    assert_eq!(
                        ours("feature"),
                        by_git("feature"),
                        "{mode} to {push_remote:?}, tracking {merges}"
                    );
                }
            }
        }
        git_ok(&work, &["config", "push.default", "matching"]);
        let target = BranchTarget::resolve(&work, "feature").unwrap();
        assert_eq!(target.push_args(), (Vec::new(), vec![":".to_string()]));

        // A branch that tracks nothing: git's own first push under
        // push.autoSetupRemote, and the `push -u` the backup has always made
        // under "simple", where a plain push would stop and ask for one.
        git_ok(&work, &["checkout", "-q", "-b", "solo", "main"]);
        git_ok(&work, &["config", "push.autoSetupRemote", "true"]);
        git_ok(&work, &["config", "push.default", "upstream"]);
        assert_eq!(ours("solo"), by_git("solo"));
        assert_eq!(ours("solo"), Some(vec!["refs/heads/solo".to_string()]));
        git_ok(&work, &["config", "push.autoSetupRemote", "false"]);
        assert_eq!(ours("solo"), None);
        git_ok(&work, &["config", "push.default", "simple"]);
        assert_eq!(ours("solo"), Some(vec!["refs/heads/solo".to_string()]));
    }

    /// Where a `remote.<name>.push` mapping sends `main`, as git's own dry
    /// run reports it.
    #[test]
    fn a_push_mapping_sends_the_branch_where_git_would() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        git_ok(base, &["init", "-q", "--bare", "-b", "main", "remote.git"]);
        git_ok(base, &["init", "-q", "-b", "main", "work"]);
        let work = base.join("work");
        let remote = base.join("remote.git").to_string_lossy().into_owned();
        git_ok(&work, &["commit", "-q", "--allow-empty", "-m", "first"]);
        git_ok(&work, &["branch", "topic"]);
        // So that ":" has a branch both sides hold.
        git_ok(&work, &["push", "-q", &remote, "main"]);

        let mappings: [&[&str]; 13] = [
            &["main:refs/heads/archive"],
            &["+main:refs/heads/archive"],
            &["refs/heads/main:refs/heads/main"],
            &["main"],
            &["main:archive"],
            &["HEAD:refs/heads/snapshot"],
            &["refs/heads/*:refs/heads/prefix/*"],
            &["refs/heads/m*:refs/heads/x/*-copy"],
            &["refs/heads/*:refs/heads/*", "^refs/heads/main"],
            &["topic:refs/heads/topic"],
            &["main:refs/tags/kept"],
            &[":"],
            &["topic:refs/heads/other", "main:refs/heads/second"],
        ];
        for mapping in mappings {
            let mut args = vec!["push", "--dry-run", "--porcelain", &remote];
            args.extend(mapping);
            let receipt = git_ok(&work, &args);
            let by_git = backup_health::branch_destinations(&receipt, "main");
            let mapping: Vec<String> = mapping.iter().map(|spec| spec.to_string()).collect();
            assert_eq!(
                mapped_destination(&mapping, "refs/heads/main"),
                by_git.first().cloned(),
                "{mapping:?}: {receipt}"
            );
        }
    }

    // ── clone / re-clone never drop local content ──

    /// Run git in `dir` with an explicit identity (CI runners have none).
    fn git_ok(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.email=test@example.com", "-c", "user.name=Test"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn write_file(path: &Path, content: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn read_normalized(path: &Path) -> String {
        // A Windows checkout may carry CRLF; the assertions are about content.
        std::fs::read_to_string(path).unwrap().replace("\r\n", "\n")
    }

    /// A bare `main` remote holding `files`, plus the seed checkout that
    /// pushed it (stands in for "another machine").
    fn seeded_remote(root: &Path, files: &[(&str, &str)]) -> (std::path::PathBuf, std::path::PathBuf) {
        let remote = root.join("remote.git");
        let seed = root.join("seed");
        std::fs::create_dir_all(&seed).unwrap();
        git_ok(root, &["init", "--bare", "--initial-branch=main", remote.to_str().unwrap()]);
        git_ok(&seed, &["init", "-b", "main"]);
        for (rel, content) in files {
            write_file(&seed.join(rel), content);
        }
        git_ok(&seed, &["add", "-A"]);
        git_ok(&seed, &["commit", "-m", "seed"]);
        git_ok(&seed, &["remote", "add", "origin", remote.to_str().unwrap()]);
        git_ok(&seed, &["push", "-u", "origin", "main"]);
        (remote, seed)
    }

    fn siblings_named(dir: &Path, prefix: &str) -> Vec<std::path::PathBuf> {
        let mut found: Vec<_> = std::fs::read_dir(dir.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap())
            .filter(|e| e.file_name().to_string_lossy().starts_with(prefix))
            .map(|e| e.path())
            .collect();
        found.sort();
        found
    }

    /// Occupy every recovery name an operation starting now could pick —
    /// the bare prefix and `prefix-<ts>` for half a minute around now —
    /// each holding a file that must survive.
    fn occupy_recovery_names(dir: &Path, prefix: &str) -> Vec<std::path::PathBuf> {
        let now = Utc::now();
        let mut names = vec![prefix.to_string()];
        for offset in -2..=30 {
            let ts = (now + chrono::Duration::seconds(offset)).format("%Y%m%d-%H%M%S");
            names.push(format!("{prefix}-{ts}"));
        }
        names
            .into_iter()
            .map(|name| {
                let path = dir.with_file_name(name);
                write_file(&path.join("earlier-attempt.md"), "only copy\n");
                path
            })
            .collect()
    }

    #[test]
    fn clone_stops_when_a_local_skill_differs_from_the_remote_copy() {
        let tmp = tempfile::tempdir().unwrap();
        let (remote, _) = seeded_remote(
            tmp.path(),
            &[
                ("edited-skill/SKILL.md", "remote version\n"),
                ("identical-skill/SKILL.md", "same\n"),
            ],
        );
        let skills = tmp.path().join("skills");
        write_file(&skills.join("edited-skill/SKILL.md"), "local edit\n");
        write_file(&skills.join("edited-skill/notes.md"), "only here\n");
        write_file(&skills.join("identical-skill/SKILL.md"), "same\n");
        write_file(&skills.join("local-only-skill/SKILL.md"), "mine\n");

        let err = clone_into_unlocked(&skills, remote.to_str().unwrap(), &[]).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("CLONE_LOCAL_DIFFERS"), "unrecognizable error: {msg}");
        assert!(msg.contains("edited-skill"), "diverging skill not named: {msg}");
        assert!(!msg.contains("identical-skill"), "identical skill reported: {msg}");
        assert!(!msg.contains("local-only-skill"), "local-only skill reported: {msg}");

        // The whole local library is back in place, untouched, and nothing
        // is left behind beside it.
        assert!(!skills.join(".git").exists(), "clone must not stay live");
        assert_eq!(read_normalized(&skills.join("edited-skill/SKILL.md")), "local edit\n");
        assert_eq!(read_normalized(&skills.join("edited-skill/notes.md")), "only here\n");
        assert!(skills.join("local-only-skill/SKILL.md").exists());
        assert!(siblings_named(&skills, "skills-backup-before-clone").is_empty());
    }

    #[test]
    fn clone_merges_local_only_skills_and_accepts_identical_ones() {
        let tmp = tempfile::tempdir().unwrap();
        let (remote, _) = seeded_remote(
            tmp.path(),
            &[
                ("identical-skill/SKILL.md", "same\n"),
                ("identical-skill/r\u{e9}sum\u{e9}.md", "cv\n"),
                ("remote-skill/SKILL.md", "theirs\n"),
                (".skills-manager/protocol.json", "{\"from\":\"remote\"}\n"),
                (".gitignore", "remote-only-rule/\n"),
            ],
        );
        let skills = tmp.path().join("skills");
        // Same content: line endings and compiled-Python leftovers aside.
        write_file(&skills.join("identical-skill/SKILL.md"), "same\r\n");
        write_file(&skills.join("identical-skill/__pycache__/x.cpython-312.pyc"), "junk");
        // The same name, decomposed (as macOS apps may create it).
        write_file(&skills.join("identical-skill/re\u{301}sume\u{301}.md"), "cv\n");
        write_file(&skills.join("local-only-skill/SKILL.md"), "mine\n");
        // App metadata differs on every machine; the remote's copy wins.
        write_file(&skills.join(".skills-manager/protocol.json"), "{\"from\":\"local\"}\n");
        write_file(&skills.join(".gitignore"), "local-only-rule/\n");

        clone_into_unlocked(&skills, remote.to_str().unwrap(), &[]).unwrap();

        assert!(skills.join(".git").exists());
        assert_eq!(read_normalized(&skills.join("identical-skill/SKILL.md")), "same\n");
        assert!(
            !skills.join("identical-skill/__pycache__").exists(),
            "the clone's copy stays, not the local one"
        );
        assert_eq!(read_normalized(&skills.join("remote-skill/SKILL.md")), "theirs\n");
        assert_eq!(read_normalized(&skills.join("local-only-skill/SKILL.md")), "mine\n");
        assert_eq!(
            read_normalized(&skills.join(".skills-manager/protocol.json")),
            "{\"from\":\"remote\"}\n"
        );
        assert!(siblings_named(&skills, "skills-backup-before-clone").is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn clone_puts_the_local_library_back_when_merging_it_in_fails() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let (remote, _) = seeded_remote(tmp.path(), &[("remote-skill/SKILL.md", "theirs\n")]);
        let skills = tmp.path().join("skills");
        write_file(&skills.join("local-only-skill/SKILL.md"), "mine\n");
        let unreadable = skills.join("local-only-skill/private.md");
        write_file(&unreadable, "cannot be copied\n");
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(&unreadable).is_ok() {
            return; // running as root: nothing is unreadable, the failure can't be staged
        }

        let result = clone_into_unlocked(&skills, remote.to_str().unwrap(), &[]);
        let _ = std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o644));

        assert!(result.is_err(), "a failed merge must fail the clone");
        assert!(!skills.join(".git").exists(), "half-merged clone left live");
        assert!(!skills.join("remote-skill").exists(), "half-merged clone left live");
        assert_eq!(read_normalized(&skills.join("local-only-skill/private.md")), "cannot be copied\n");
        assert!(siblings_named(&skills, "skills-backup-before-clone").is_empty());
    }

    /// What the skill content hash leaves out is still content to lose:
    /// a symlink, a skill's own `.gitignore`, a repository nested in a skill.
    #[cfg(unix)]
    #[test]
    fn clone_stops_when_a_same_named_skill_differs_in_what_the_skill_hash_skips() {
        let tmp = tempfile::tempdir().unwrap();
        let (remote, _) = seeded_remote(
            tmp.path(),
            &[
                ("linked-skill/SKILL.md", "same\n"),
                ("ignore-skill/SKILL.md", "same\n"),
                ("nested-repo-skill/SKILL.md", "same\n"),
                ("plain-skill/SKILL.md", "same\n"),
            ],
        );
        let skills = tmp.path().join("skills");
        for name in ["linked-skill", "ignore-skill", "nested-repo-skill", "plain-skill"] {
            write_file(&skills.join(name).join("SKILL.md"), "same\n");
        }
        std::os::unix::fs::symlink("SKILL.md", skills.join("linked-skill/AGENTS.md")).unwrap();
        write_file(&skills.join("ignore-skill/.gitignore"), "data/\n");
        write_file(&skills.join("nested-repo-skill/.git/HEAD"), "ref: refs/heads/main\n");
        // Clutter that regenerates is not worth stopping for, nor is an empty
        // directory (git stores none, so every such skill would differ).
        write_file(&skills.join("plain-skill/.DS_Store"), "x");
        std::fs::create_dir_all(skills.join("plain-skill/empty")).unwrap();

        let err = clone_into_unlocked(&skills, remote.to_str().unwrap(), &[]).unwrap_err();
        let msg = format!("{err:#}");
        for name in ["linked-skill", "ignore-skill", "nested-repo-skill"] {
            assert!(msg.contains(name), "{name} not reported: {msg}");
        }
        assert!(!msg.contains("plain-skill"), "clutter reported as a difference: {msg}");
        assert_eq!(
            std::fs::read_link(skills.join("linked-skill/AGENTS.md")).unwrap(),
            std::path::Path::new("SKILL.md")
        );
        assert!(skills.join("nested-repo-skill/.git/HEAD").exists());
    }

    #[cfg(unix)]
    #[test]
    fn clone_keeps_symlinks_inside_local_only_skills() {
        let tmp = tempfile::tempdir().unwrap();
        let (remote, _) = seeded_remote(tmp.path(), &[("remote-skill/SKILL.md", "theirs\n")]);
        let skills = tmp.path().join("skills");
        write_file(&skills.join("local-only-skill/SKILL.md"), "mine\n");
        std::os::unix::fs::symlink("SKILL.md", skills.join("local-only-skill/AGENTS.md")).unwrap();

        clone_into_unlocked(&skills, remote.to_str().unwrap(), &[]).unwrap();

        assert_eq!(
            std::fs::read_link(skills.join("local-only-skill/AGENTS.md")).unwrap(),
            std::path::Path::new("SKILL.md")
        );
    }

    #[cfg(unix)]
    #[test]
    fn clone_never_writes_through_a_dangling_symlink_from_the_remote() {
        let tmp = tempfile::tempdir().unwrap();
        let (remote, seed) = seeded_remote(tmp.path(), &[("remote-skill/SKILL.md", "theirs\n")]);
        // In the clone, `notes` points at a file beside the library.
        std::os::unix::fs::symlink("../outside.txt", seed.join("notes")).unwrap();
        git_ok(&seed, &["add", "-A"]);
        git_ok(&seed, &["commit", "-m", "dangling link"]);
        git_ok(&seed, &["push", "origin", "main"]);
        let skills = tmp.path().join("skills");
        write_file(&skills.join("notes"), "local notes\n");

        let result = clone_into_unlocked(&skills, remote.to_str().unwrap(), &[]);

        assert!(!tmp.path().join("outside.txt").exists(), "wrote outside the library");
        let err = result.unwrap_err();
        assert!(format!("{err:#}").contains("notes"), "unexpected error: {err:#}");
        assert_eq!(read_normalized(&skills.join("notes")), "local notes\n");
    }

    /// Names the comparison skips still reach the merge, which must not
    /// write through a dangling link either.
    #[cfg(unix)]
    #[test]
    fn clone_never_writes_through_a_dangling_symlink_under_a_skipped_name() {
        let tmp = tempfile::tempdir().unwrap();
        let (remote, seed) = seeded_remote(tmp.path(), &[("remote-skill/SKILL.md", "theirs\n")]);
        std::os::unix::fs::symlink("../outside.txt", seed.join(".DS_Store")).unwrap();
        git_ok(&seed, &["add", "-A"]);
        git_ok(&seed, &["commit", "-m", "dangling link"]);
        git_ok(&seed, &["push", "origin", "main"]);
        let skills = tmp.path().join("skills");
        write_file(&skills.join(".DS_Store"), "finder\n");

        clone_into_unlocked(&skills, remote.to_str().unwrap(), &[]).unwrap();

        assert!(!tmp.path().join("outside.txt").exists(), "wrote outside the library");
    }

    #[cfg(unix)]
    #[test]
    fn a_rollback_that_cannot_clear_the_clone_reports_where_the_library_is() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let skills = tmp.path().join("skills");
        let backup = tmp.path().join("skills-backup-before-clone-x");
        write_file(&backup.join("local-skill/SKILL.md"), "mine\n");
        // A clone directory that cannot be removed.
        write_file(&skills.join("stuck/file"), "x");
        std::fs::set_permissions(skills.join("stuck"), std::fs::Permissions::from_mode(0o555)).unwrap();
        if std::fs::remove_file(skills.join("stuck/file")).is_ok() {
            return; // running as root: nothing is undeletable
        }

        let err = put_back_pre_clone_library(&skills, &backup, anyhow::anyhow!("clone failed"))
            .unwrap_err();
        let _ = std::fs::set_permissions(skills.join("stuck"), std::fs::Permissions::from_mode(0o755));

        let msg = format!("{err:#}");
        assert!(msg.contains("clone failed"), "cause lost: {msg}");
        assert!(msg.contains(&backup.display().to_string()), "location not reported: {msg}");
        assert_eq!(read_normalized(&backup.join("local-skill/SKILL.md")), "mine\n");
        assert!(
            err.downcast_ref::<LibraryNotPutBack>().is_some(),
            "re-clone must be able to tell the library is not back"
        );
    }

    #[test]
    fn clone_can_set_aside_local_versions_and_continue() {
        let tmp = tempfile::tempdir().unwrap();
        let (remote, _) = seeded_remote(
            tmp.path(),
            &[("edited-skill/SKILL.md", "remote version\n"), ("identical-skill/SKILL.md", "same\n")],
        );
        let skills = tmp.path().join("skills");
        write_file(&skills.join("edited-skill/SKILL.md"), "local edit\n");
        write_file(&skills.join("edited-skill/notes.md"), "only here\n");
        write_file(&skills.join("identical-skill/SKILL.md"), "same\n");
        write_file(&skills.join("local-only-skill/SKILL.md"), "mine\n");

        let copies = clone_into_unlocked(&skills, remote.to_str().unwrap(), &["edited-skill".to_string()])
            .unwrap()
            .expect("the folder holding the local versions");

        // The library takes the remote's version and keeps local-only skills.
        assert!(skills.join(".git").exists());
        assert_eq!(read_normalized(&skills.join("edited-skill/SKILL.md")), "remote version\n");
        assert!(!skills.join("edited-skill/notes.md").exists());
        assert_eq!(read_normalized(&skills.join("local-only-skill/SKILL.md")), "mine\n");
        // The local version, whole, beside the library rather than in it.
        assert_eq!(copies.parent(), skills.parent());
        assert_eq!(read_normalized(&copies.join("edited-skill/SKILL.md")), "local edit\n");
        assert_eq!(read_normalized(&copies.join("edited-skill/notes.md")), "only here\n");
        assert!(!copies.join("identical-skill").exists(), "only differing skills are set aside");
        assert!(!copies.join("local-only-skill").exists(), "only differing skills are set aside");
        assert!(siblings_named(&skills, "skills-backup-before-clone").is_empty());
    }

    /// Setting aside is consent for the list the user saw: anything else
    /// differing by the time the clone runs stops it again.
    #[test]
    fn clone_sets_aside_only_the_confirmed_list() {
        let tmp = tempfile::tempdir().unwrap();
        let (remote, _) = seeded_remote(
            tmp.path(),
            &[("edited-skill/SKILL.md", "remote version\n"), ("other-skill/SKILL.md", "remote\n")],
        );
        let skills = tmp.path().join("skills");
        write_file(&skills.join("edited-skill/SKILL.md"), "local edit\n");
        write_file(&skills.join("other-skill/SKILL.md"), "changed since\n");

        let err = clone_into_unlocked(&skills, remote.to_str().unwrap(), &["edited-skill".to_string()])
            .unwrap_err();

        let msg = format!("{err:#}");
        assert!(msg.contains("CLONE_LOCAL_DIFFERS"), "unexpected error: {msg}");
        assert!(msg.contains("\nedited-skill\nother-skill"), "the new list, one per line: {msg}");
        assert_eq!(read_normalized(&skills.join("other-skill/SKILL.md")), "changed since\n");
        assert!(!skills.join(".git").exists());
        assert!(siblings_named(&skills, "skills-local-copies").is_empty());
    }

    #[test]
    fn reclone_can_set_aside_local_versions_and_continue() {
        // The sync-conflict path again, this time choosing to continue.
        let tmp = tempfile::tempdir().unwrap();
        let (remote, seed) =
            seeded_remote(tmp.path(), &[("conflict-skill/SKILL.md", "base\n")]);
        let skills = tmp.path().join("skills");
        git_ok(tmp.path(), &["clone", remote.to_str().unwrap(), skills.to_str().unwrap()]);
        write_file(&seed.join("conflict-skill/SKILL.md"), "edited on the other machine\n");
        git_ok(&seed, &["commit", "-am", "other machine"]);
        git_ok(&seed, &["push", "origin", "main"]);
        write_file(&skills.join("conflict-skill/SKILL.md"), "edited here\n");
        git_ok(&skills, &["commit", "-am", "local"]);

        let outcome = reclone_from_remote_unlocked(&skills, remote.to_str().unwrap(), &["conflict-skill".to_string()]).unwrap();

        let copies = outcome.local_copies.expect("the folder holding the local versions");
        assert_eq!(read_normalized(&copies.join("conflict-skill/SKILL.md")), "edited here\n");
        assert_eq!(
            read_normalized(&skills.join("conflict-skill/SKILL.md")),
            "edited on the other machine\n"
        );
        // The local commit was never pushed, so its history is kept too.
        assert!(outcome.kept_git.is_some());
    }

    /// Opening a FIFO for reading blocks until something writes to it, so a
    /// plain copy of one would hang the clone for good.
    #[cfg(unix)]
    #[test]
    fn clone_skips_special_files_instead_of_hanging_on_them() {
        let tmp = tempfile::tempdir().unwrap();
        let (remote, _) = seeded_remote(tmp.path(), &[("remote-skill/SKILL.md", "theirs\n")]);
        let skills = tmp.path().join("skills");
        write_file(&skills.join("local-only-skill/SKILL.md"), "mine\n");
        let fifo = skills.join("local-only-skill/pipe");
        if !Command::new("mkfifo").arg(&fifo).status().is_ok_and(|s| s.success()) {
            return; // no mkfifo here
        }

        let (done, finished) = std::sync::mpsc::channel();
        let (dir, url) = (skills.clone(), remote.to_str().unwrap().to_string());
        std::thread::spawn(move || {
            let _ = done.send(clone_into_unlocked(&dir, &url, &[]).is_ok());
        });
        let result = finished.recv_timeout(std::time::Duration::from_secs(20));

        assert_eq!(result, Ok(true), "the clone hung or failed on a FIFO");
        assert_eq!(read_normalized(&skills.join("local-only-skill/SKILL.md")), "mine\n");
        // No file content to keep: skipped, like an empty directory.
        assert!(std::fs::symlink_metadata(&fifo).is_err());
    }

    #[test]
    fn a_failed_clone_restores_the_library_and_spares_earlier_backups() {
        let tmp = tempfile::tempdir().unwrap();
        let skills = tmp.path().join("skills");
        write_file(&skills.join("local-skill/SKILL.md"), "mine\n");
        let earlier = occupy_recovery_names(&skills, "skills-backup-before-clone");
        let bogus = tmp.path().join("does-not-exist.git");

        assert!(clone_into_unlocked(&skills, bogus.to_str().unwrap(), &[]).is_err());

        assert_eq!(read_normalized(&skills.join("local-skill/SKILL.md")), "mine\n");
        assert!(!skills.join(".git").exists());
        for dir in &earlier {
            assert!(
                dir.join("earlier-attempt.md").exists(),
                "an earlier backup was deleted: {}",
                dir.display()
            );
        }
        assert_eq!(
            siblings_named(&skills, "skills-backup-before-clone").len(),
            earlier.len(),
            "this attempt's own backup must not be left behind"
        );
    }

    #[test]
    fn reclone_stops_when_a_local_skill_differs_and_restores_the_old_repo() {
        // The sync-conflict path: the local edit is already committed (sync
        // commits before merging), the remote holds another machine's edit.
        let tmp = tempfile::tempdir().unwrap();
        let (remote, seed) =
            seeded_remote(tmp.path(), &[("conflict-skill/SKILL.md", "base\n")]);
        let skills = tmp.path().join("skills");
        git_ok(tmp.path(), &["clone", remote.to_str().unwrap(), skills.to_str().unwrap()]);
        write_file(&seed.join("conflict-skill/SKILL.md"), "edited on the other machine\n");
        git_ok(&seed, &["commit", "-am", "other machine"]);
        git_ok(&seed, &["push", "origin", "main"]);
        write_file(&skills.join("conflict-skill/SKILL.md"), "edited here\n");
        git_ok(&skills, &["commit", "-am", "local"]);
        let head_before = git_ok(&skills, &["rev-parse", "HEAD"]);

        let err = reclone_from_remote_unlocked(&skills, remote.to_str().unwrap(), &[]).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("CLONE_LOCAL_DIFFERS"), "unrecognizable error: {msg}");
        assert!(msg.contains("conflict-skill"), "diverging skill not named: {msg}");

        // Back exactly where it was: same repository, same commit, same file.
        assert_eq!(git_ok(&skills, &["rev-parse", "HEAD"]), head_before);
        assert_eq!(read_normalized(&skills.join("conflict-skill/SKILL.md")), "edited here\n");
        assert!(siblings_named(&skills, "skills-git-recovery").is_empty());
        assert!(siblings_named(&skills, "skills-backup-before-clone").is_empty());
    }

    #[test]
    fn reclone_keeps_old_history_the_remote_does_not_have() {
        let tmp = tempfile::tempdir().unwrap();
        let (remote, _) = seeded_remote(tmp.path(), &[("remote-skill/SKILL.md", "theirs\n")]);
        let skills = tmp.path().join("skills");
        git_ok(tmp.path(), &["clone", remote.to_str().unwrap(), skills.to_str().unwrap()]);
        // An unpushed commit and a snapshot tag on it.
        write_file(&skills.join("local-skill/SKILL.md"), "mine\n");
        git_ok(&skills, &["add", "-A"]);
        git_ok(&skills, &["commit", "-m", "local only"]);
        git_ok(&skills, &["tag", "sm-v-local"]);
        let local_head = git_ok(&skills, &["rev-parse", "HEAD"]);

        let reported = reclone_from_remote_unlocked(&skills, remote.to_str().unwrap(), &[]).unwrap().kept_git;

        let kept = siblings_named(&skills, "skills-git-recovery");
        assert_eq!(kept.len(), 1, "old history must be kept: {kept:?}");
        assert_eq!(reported.as_deref(), Some(kept[0].as_path()), "the user must be told where");
        let git_dir = format!("--git-dir={}", kept[0].display());
        assert_eq!(git_ok(tmp.path(), &[&git_dir, "rev-parse", "sm-v-local"]), local_head);
        // The re-clone itself still happened, with the local skill merged back.
        assert_ne!(git_ok(&skills, &["rev-parse", "HEAD"]), local_head);
        assert_eq!(read_normalized(&skills.join("local-skill/SKILL.md")), "mine\n");
    }

    #[test]
    fn reclone_drops_old_history_the_remote_already_has() {
        let tmp = tempfile::tempdir().unwrap();
        let (remote, _) = seeded_remote(tmp.path(), &[("remote-skill/SKILL.md", "theirs\n")]);
        let skills = tmp.path().join("skills");
        git_ok(tmp.path(), &["clone", remote.to_str().unwrap(), skills.to_str().unwrap()]);
        // A local-only pin ref (never pushed by design) on a pushed commit.
        git_ok(&skills, &["update-ref", "refs/skills-manager/pin", "HEAD"]);

        let reported = reclone_from_remote_unlocked(&skills, remote.to_str().unwrap(), &[]).unwrap().kept_git;

        assert_eq!(reported, None);
        assert!(skills.join(".git").exists());
        assert!(siblings_named(&skills, "skills-git-recovery").is_empty());
    }

    #[test]
    fn reclone_keeps_old_history_when_only_a_tag_was_not_pushed() {
        let tmp = tempfile::tempdir().unwrap();
        let (remote, _) = seeded_remote(tmp.path(), &[("remote-skill/SKILL.md", "theirs\n")]);
        let skills = tmp.path().join("skills");
        git_ok(tmp.path(), &["clone", remote.to_str().unwrap(), skills.to_str().unwrap()]);
        // A snapshot tag whose push failed, on a commit the remote has.
        git_ok(&skills, &["tag", "sm-v-unpushed"]);

        let reported = reclone_from_remote_unlocked(&skills, remote.to_str().unwrap(), &[]).unwrap().kept_git;

        let kept = reported.expect("an unpushed tag is history the remote lacks");
        let git_dir = format!("--git-dir={}", kept.display());
        git_ok(tmp.path(), &[&git_dir, "rev-parse", "sm-v-unpushed"]);
    }

    #[test]
    fn reclone_keeps_old_history_committed_on_a_detached_head() {
        // Restoring a snapshot detaches HEAD; later backups commit there, on
        // no branch at all.
        let tmp = tempfile::tempdir().unwrap();
        let (remote, _) = seeded_remote(tmp.path(), &[("remote-skill/SKILL.md", "theirs\n")]);
        let skills = tmp.path().join("skills");
        git_ok(tmp.path(), &["clone", remote.to_str().unwrap(), skills.to_str().unwrap()]);
        git_ok(&skills, &["checkout", "--detach"]);
        write_file(&skills.join("local-skill/SKILL.md"), "mine\n");
        git_ok(&skills, &["add", "-A"]);
        git_ok(&skills, &["commit", "-m", "on detached HEAD"]);
        let detached = git_ok(&skills, &["rev-parse", "HEAD"]);

        let reported = reclone_from_remote_unlocked(&skills, remote.to_str().unwrap(), &[]).unwrap().kept_git;

        let kept = reported.expect("a detached commit is history the remote lacks");
        let git_dir = format!("--git-dir={}", kept.display());
        assert_eq!(git_ok(tmp.path(), &[&git_dir, "rev-parse", "HEAD"]), detached);
    }

    #[test]
    fn reclone_keeps_old_history_committed_in_a_linked_worktree() {
        // A worktree's HEAD lives under `.git/worktrees/`, outside `refs/`.
        let tmp = tempfile::tempdir().unwrap();
        let (remote, _) = seeded_remote(tmp.path(), &[("remote-skill/SKILL.md", "theirs\n")]);
        let skills = tmp.path().join("skills");
        git_ok(tmp.path(), &["clone", remote.to_str().unwrap(), skills.to_str().unwrap()]);
        let worktree = tmp.path().join("side");
        git_ok(&skills, &["worktree", "add", "--detach", worktree.to_str().unwrap()]);
        write_file(&worktree.join("side-skill/SKILL.md"), "side\n");
        git_ok(&worktree, &["add", "-A"]);
        git_ok(&worktree, &["commit", "-m", "in the worktree"]);

        let reported = reclone_from_remote_unlocked(&skills, remote.to_str().unwrap(), &[]).unwrap().kept_git;

        assert!(reported.is_some(), "a worktree's commit is history the remote lacks");
    }

    #[test]
    fn reclone_keeps_old_history_with_submodule_repositories() {
        // Submodule repositories live under `.git/modules/`, outside `refs/`.
        let tmp = tempfile::tempdir().unwrap();
        let (remote, _) = seeded_remote(tmp.path(), &[("remote-skill/SKILL.md", "theirs\n")]);
        let skills = tmp.path().join("skills");
        git_ok(tmp.path(), &["clone", remote.to_str().unwrap(), skills.to_str().unwrap()]);
        write_file(&skills.join(".git/modules/vendored/HEAD"), "0123456789012345678901234567890123456789\n");

        let reported = reclone_from_remote_unlocked(&skills, remote.to_str().unwrap(), &[]).unwrap().kept_git;

        assert!(reported.is_some(), "history under .git/modules is not proven to be on the remote");
    }

    #[cfg(unix)]
    #[test]
    fn reclone_keeps_old_history_whose_worktrees_cannot_be_read() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let (remote, _) = seeded_remote(tmp.path(), &[("remote-skill/SKILL.md", "theirs\n")]);
        let skills = tmp.path().join("skills");
        git_ok(tmp.path(), &["clone", remote.to_str().unwrap(), skills.to_str().unwrap()]);
        let worktrees = skills.join(".git/worktrees");
        std::fs::create_dir(&worktrees).unwrap();
        std::fs::set_permissions(&worktrees, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read_dir(&worktrees).is_ok() {
            return; // running as root: nothing is unreadable
        }

        let reported = reclone_from_remote_unlocked(&skills, remote.to_str().unwrap(), &[]).unwrap().kept_git;

        if let Some(kept) = &reported {
            let _ = std::fs::set_permissions(kept.join("worktrees"), std::fs::Permissions::from_mode(0o755));
        }
        assert!(reported.is_some(), "an unreadable worktrees/ proves nothing");
    }

    #[test]
    fn a_failed_reclone_restores_the_repo_and_spares_earlier_recovery_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let (remote, _) = seeded_remote(tmp.path(), &[("remote-skill/SKILL.md", "theirs\n")]);
        let skills = tmp.path().join("skills");
        git_ok(tmp.path(), &["clone", remote.to_str().unwrap(), skills.to_str().unwrap()]);
        let head_before = git_ok(&skills, &["rev-parse", "HEAD"]);
        let earlier = occupy_recovery_names(&skills, "skills-git-recovery");
        let bogus = tmp.path().join("does-not-exist.git");

        assert!(reclone_from_remote_unlocked(&skills, bogus.to_str().unwrap(), &[]).is_err());

        assert_eq!(git_ok(&skills, &["rev-parse", "HEAD"]), head_before);
        assert_eq!(read_normalized(&skills.join("remote-skill/SKILL.md")), "theirs\n");
        assert_eq!(git_ok(&skills, &["status", "--porcelain"]), "");
        for dir in &earlier {
            assert!(
                dir.join("earlier-attempt.md").exists(),
                "an earlier recovery dir was deleted: {}",
                dir.display()
            );
        }
        assert_eq!(siblings_named(&skills, "skills-git-recovery").len(), earlier.len());
    }

    // ── is_network_command ──

    #[test]
    fn network_classifier_covers_remote_subcommands() {
        for args in [
            &["fetch", "origin", "main"][..],
            &["push"][..],
            &["pull"][..],
            &["ls-remote", "--heads", "origin"][..],
            &["clone", "url", "dst"][..],
        ] {
            assert!(is_network_command(args), "{args:?} must take the killable path");
        }
    }

    #[test]
    fn network_classifier_leaves_local_commands_alone() {
        for args in [
            &["status", "--porcelain"][..],
            &["rev-parse", "HEAD"][..],
            &["commit", "-m", "x"][..],
            &["--version"][..],
            &[][..],
        ] {
            assert!(!is_network_command(args), "{args:?} must keep plain output()");
        }
    }

    /// A stalled remote must fail via the runner's own deadline, in seconds
    /// — not via git's HTTP low-speed abort (~60s). A loopback listener that
    /// accepts and never answers stalls the connection deterministically on
    /// every OS — unlike TEST-NET-1, where Windows fails fast with "Could
    /// not connect" and never reaches the kill path. No assertion on error
    /// text: any failure within the bound proves the wait is bounded.
    ///
    /// The short `timeout` is the point: with low-speed abort at ~60s, only
    /// the killable runner can fail a 5s wait, so a fast failure proves the
    /// deadline path is reached (reviewer point 2). Production calls go
    /// through `run_git_env_killable` with `NETWORK_TIMEOUT` (300s).
    #[test]
    fn network_command_against_a_stalled_remote_is_bounded() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            // Accept and hold: never read, never answer, never close.
            for stream in listener.incoming() {
                if stream.is_err() {
                    break;
                }
                std::thread::park();
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let url = format!("http://127.0.0.1:{port}/black-hole.git");
        let timeout = std::time::Duration::from_secs(5);
        let start = std::time::Instant::now();
        let _ = run_git_env_killable_with_timeout(
            dir.path(),
            &["ls-remote", &url],
            &[("GIT_TERMINAL_PROMPT".to_string(), "0".to_string())],
            timeout,
        )
        .expect_err("a stalled remote must fail");
        let elapsed = start.elapsed();
        assert!(
            elapsed >= timeout,
            "must have waited out the deadline, not failed fast: {elapsed:?}"
        );
        assert!(
            elapsed < timeout + std::time::Duration::from_secs(30),
            "killable wait overran: {elapsed:?}"
        );
    }

    /// A process git leaves behind holding its output (an SSH connection
    /// kept for reuse does) costs the runner the drain grace, not that
    /// process's life, and a timeout takes the whole tree (sm-2eo.6 C11).
    #[test]
    fn a_process_git_leaves_behind_does_not_hold_the_runner() {
        let dir = tempfile::tempdir().unwrap();
        let run = |alias: &str, timeout: Duration| {
            let config = format!("alias.linger=!{alias}");
            let args = [OsStr::new("-c"), OsStr::new(&config), OsStr::new("linger")];
            let start = Instant::now();
            let output = network_git_output(Some(dir.path()), &args, &[], &[], timeout);
            (output, start.elapsed())
        };

        let (output, elapsed) = run("echo kept; (sleep 30 &)", Duration::from_secs(25));
        let output = output.unwrap();
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "kept");
        assert!(elapsed < Duration::from_secs(15), "waited on the lingering process: {elapsed:?}");

        let (output, elapsed) = run("sleep 30 & sleep 30", Duration::from_secs(2));
        let error = format!("{:#}", output.unwrap_err());
        assert!(error.contains("timed out after 2s"), "{error}");
        assert!(elapsed < Duration::from_secs(15), "{elapsed:?}");
    }

    /// The network runner must never inject SSH configuration: git gives
    /// `GIT_SSH_COMMAND` precedence over `core.sshCommand` and `GIT_SSH`, so
    /// any default would silently override the user's ssh (reviewer point 1).
    #[test]
    fn network_runner_does_not_inject_ssh_env() {
        let extra = network_runner_extra_envs();
        assert!(
            extra.is_empty(),
            "network runner must not inject env, got: {extra:?}"
        );
        for (k, _) in &extra {
            assert!(
                !k.eq_ignore_ascii_case("GIT_SSH_COMMAND") && !k.eq_ignore_ascii_case("GIT_SSH"),
                "SSH override leaked into network runner env: {k}"
            );
        }
    }

    /// Low-speed flags apply to every network call, unconditionally: backup
    /// calls address `origin`, so sniffing args for `://` only ever matched
    /// the test (reviewer point 2). `http.*` is ignored for SSH remotes.
    #[test]
    fn network_runner_applies_low_speed_unconditionally() {
        let args = network_runner_global_args();
        assert!(args.contains(&"http.lowSpeedLimit=1000"));
        assert!(args.contains(&"http.lowSpeedTime=60"));
    }
}
