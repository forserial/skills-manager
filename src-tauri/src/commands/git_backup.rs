use crate::core::{
    central_repo, error::AppError, git2_engine, git_backup, git_credentials, git_fetcher,
    github_api, merge, skill_metadata, sync_metadata,
};
use crate::core::backup_commit::{self, CommitOutcome};
use anyhow::Context;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tauri::State;
use walkdir::WalkDir;

use crate::core::skill_store::SkillStore;

static FETCH_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

/// Classify a git failure keeping the full anyhow cause chain: the top-level
/// context alone ("object merge aborted…") hides the actual reason (e.g.
/// which validation rule failed), which is what the failure card must show.
fn classify_git_chain(e: anyhow::Error) -> AppError {
    AppError::classify_git_error(crate::core::backup_health::sanitize(&format!("{e:#}")))
}

/// Push the persisted engine choice (`git_backup_engine` = "git2" | "system")
/// and proxy setting into the core layer, which has no store access. Called
/// at the entry of every command that can touch the network, the CLI's too.
pub fn sync_engine_pref(store: &SkillStore) {
    let git2_enabled = store
        .get_setting("git_backup_engine")
        .ok()
        .flatten()
        .map(|v| v.trim() == "git2")
        .unwrap_or(false);
    git2_engine::set_preference(git2_enabled, store.proxy_url());
}

/// Resolve the device name (§4.3 设备命名): the persisted setting, or a
/// hostname-derived default that is persisted on first use so it stays stable
/// across sessions.
fn effective_device_name(store: &SkillStore) -> String {
    let saved = store
        .get_setting("backup_device_name")
        .ok()
        .flatten()
        .map(|v| git_backup::sanitize_device_name(&v))
        .filter(|v| !v.is_empty());
    if let Some(name) = saved {
        return name;
    }
    let name = git_backup::default_device_name();
    if let Err(e) = store.set_setting("backup_device_name", &name) {
        log::warn!("device name: failed to persist default: {e:#}");
    }
    name
}

/// Best-effort: bring the repo's commit identity in line with the device name
/// before an operation that can create commits. Identity trouble must never
/// block a backup — commits then just carry the previous (or global) author.
pub(crate) fn apply_device_identity(store: &SkillStore, skills_dir: &Path) {
    let name = effective_device_name(store);
    if let Err(e) = git_backup::configure_device_identity(skills_dir, &name) {
        log::warn!("device name: failed to configure git identity: {e:#}");
    }
}

/// RAII guard that clears `FETCH_IN_FLIGHT` on drop. Survives future
/// cancellation, panic in the blocking task, and early returns — without
/// it, a dropped command future would strand the flag set forever.
struct FetchInFlightGuard;

impl FetchInFlightGuard {
    fn try_acquire() -> Option<Self> {
        FETCH_IN_FLIGHT
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| FetchInFlightGuard)
    }
}

impl Drop for FetchInFlightGuard {
    fn drop(&mut self) {
        FETCH_IN_FLIGHT.store(false, Ordering::Release);
    }
}

#[tauri::command]
pub async fn git_backup_fetch(store: State<'_, Arc<SkillStore>>) -> Result<(), AppError> {
    sync_engine_pref(&store);
    // Coalesce concurrent fetches: a `git fetch` against the central repo
    // already in flight makes any duplicate request redundant, and stacking
    // them up holds open ssh connections to GitHub.
    let Some(_guard) = FetchInFlightGuard::try_acquire() else {
        return Ok(());
    };
    let skills_dir = central_repo::skills_dir();
    tokio::task::spawn_blocking(move || {
        git_backup::fetch_remote(&skills_dir).map_err(AppError::git)
    })
    .await?
}

#[tauri::command]
pub async fn git_backup_status(
    store: State<'_, Arc<SkillStore>>,
) -> Result<git_backup::GitBackupStatus, AppError> {
    let _ = store; // ensure DB is available
    let skills_dir = central_repo::skills_dir();
    tokio::task::spawn_blocking(move || git_backup::get_status(&skills_dir).map_err(AppError::git))
        .await?
}

#[tauri::command]
pub async fn git_backup_init(store: State<'_, Arc<SkillStore>>) -> Result<(), AppError> {
    let store = store.inner().clone();
    tokio::task::spawn_blocking(move || init_backup_repo(&store).map_err(AppError::git)).await?
}

/// Move credentials embedded in `url` into the OS keychain and return the
/// URL to save, use and show, which carries none. The CLI's setup paths use
/// the same guard (see [`git_credentials::move_url_credentials_to_keychain`]).
fn sanitize_url_to_keychain(url: &str) -> anyhow::Result<String> {
    git_credentials::move_url_credentials_to_keychain(url)
}

/// Run `op` with the URL's credentials moved into the keychain; `op` gets the
/// credential-free URL. What may be moved is the fork's guard's call
/// ([`git_credentials::move_url_credentials_to_keychain`]): a URL whose secret
/// cannot be taken out, or that the keychain will not take, runs nothing. The
/// keychain holds one credential per host, so when `op` fails — a refused
/// target, a wrong token — whatever was there before is put back instead of
/// leaving a working credential replaced (24f74cd).
fn with_url_credentials<T>(
    url: &str,
    op: impl FnOnce(&str) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    with_url_credentials_in(&git_credentials::SystemKeychain, url, op)
}

/// Held by every command that moves a URL's credential into the keychain,
/// from reading the host's credential to putting it back (sm-1pg.3 A5). The
/// keychain holds one credential per host: without it, a failing command
/// could put back what it read before a sibling stored its own, undoing that
/// sibling's success. Lock order: this lock, then the repository lock
/// ([`git_backup::with_repo_lock`]), then `.legacy-adoption.lock`, then
/// SQLite; it is never taken while the repository lock is held.
static CREDENTIAL_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn with_url_credentials_in<T>(
    keychain: &impl git_credentials::Keychain,
    url: &str,
    op: impl FnOnce(&str) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let _credentials = CREDENTIAL_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let url = url.trim();
    let store_in_keychain = |host: &str, cred: &git_credentials::RemoteCredential| {
        keychain.store(host, cred)
    };
    let host = git_credentials::split_credentials_from_url(url)
        .and_then(|(_, clean)| git_credentials::https_host(&clean));
    let Some(host) = host else {
        // Nothing is stored, so nothing needs putting back.
        let clean = git_credentials::move_url_credentials_with(url, store_in_keychain)?;
        return op(&clean);
    };

    let previous = keychain
        .load(&host)
        .context("could not read the system keychain, so nothing was changed")?;
    let clean = git_credentials::move_url_credentials_with(url, store_in_keychain)?;
    let result = op(&clean);
    if result.is_err() {
        let restored = match &previous {
            Some(previous) => keychain.store(&host, previous),
            None => keychain.delete(&host),
        };
        if let Err(e) = restored {
            log::warn!("git credentials: failed to restore the previous credential: {e:#}");
        }
    }
    result
}

// ── Shared with the CLI ──
// The CLI is its own crate and has no Tauri state. These take the steps the
// commands in this file take, so a backup an agent drives through the CLI
// ends up like one made in the app (24f74cd). The CLI's `git clone`,
// `git restore` and `git pull` change the disk and reindex under one lock
// through `reindex_guard` (sm-69q.18).

/// Initialize the backup repo. The library's metadata (tags, presets,
/// sources) is written first, so the first snapshot carries it.
pub fn init_backup_repo(store: &SkillStore) -> anyhow::Result<()> {
    let skills_dir = central_repo::skills_dir();
    git_backup::with_repo_lock("git init", || {
        sync_metadata::write_all_from_db_unlocked(store)?;
        git_backup::init_repo_unlocked(&skills_dir, &effective_device_name(store))
    })
}

fn commit_with_metadata_unlocked(
    store: &SkillStore,
    skills_dir: &Path,
    message: &str,
) -> anyhow::Result<()> {
    apply_device_identity(store, skills_dir);
    sync_metadata::write_all_from_db_unlocked(store)?;
    git_backup::commit_all_unlocked(skills_dir, message)
}

/// Commit the library as the app's commit does (device identity, metadata
/// written first) and tag it as a snapshot, all under one lock. Returns the
/// snapshot tag.
pub fn commit_backup_snapshot(store: &SkillStore, message: &str) -> anyhow::Result<String> {
    let skills_dir = central_repo::skills_dir();
    git_backup::with_repo_lock("git commit", || {
        commit_with_metadata_unlocked(store, &skills_dir, message)?;
        git_backup::create_snapshot_tag_unlocked(&skills_dir)
    })
}

/// Clone a backup into the library with the saved git engine. Credentials in
/// the URL go to the keychain, and a failed clone puts the host's previous
/// credential back. The clone and the reindex of what arrived run under one
/// lock ([`reindex_guard::clone_and_reindex`]), so a failed reindex leaves its
/// marker and metadata deletions stay blocked. `strict_target` also refuses a
/// populated folder that is not a repo (the CLI's `--skills-root`).
///
/// Unlike the app, a local path or `file://` remote is not refused: a backup
/// on a local or mounted disk is the CLI user's to choose.
///
/// [`reindex_guard::clone_and_reindex`]: crate::core::reindex_guard::clone_and_reindex
pub fn clone_backup(store: &SkillStore, url: &str, strict_target: bool) -> anyhow::Result<()> {
    sync_engine_pref(store);
    let skills_dir = central_repo::skills_dir();
    with_url_credentials(url, |clean| {
        crate::core::reindex_guard::clone_and_reindex(store, &skills_dir, clean, strict_target)
    })
}

/// Point the backup at a remote, as the app's backup settings do: the saved
/// git engine applies, credentials in the URL go to the keychain (or the call
/// fails; they never reach `.git/config`, and a failure puts the host's
/// previous credential back), and the remote setting is saved with the
/// credential-free URL, which is returned. A local remote is accepted, as by
/// [`clone_backup`].
pub fn set_backup_remote(store: &SkillStore, url: &str) -> anyhow::Result<String> {
    set_backup_remote_in(&git_credentials::SystemKeychain, store, url, |clean| {
        store.set_setting("git_backup_remote_url", clean)
    })
}

/// [`set_backup_remote`], with the keychain and the save of the setting
/// given. Origin and the setting change under one repository lock: when the
/// setting cannot be saved, origin is put back as it was (or removed, where
/// there was none) before the lock is let go, and the error puts the host's
/// previous credential back (sm-1pg.3 A5).
fn set_backup_remote_in(
    keychain: &impl git_credentials::Keychain,
    store: &SkillStore,
    url: &str,
    save_setting: impl FnOnce(&str) -> anyhow::Result<()>,
) -> anyhow::Result<String> {
    sync_engine_pref(store);
    let skills_dir = central_repo::skills_dir();
    with_url_credentials_in(keychain, url, |clean| {
        git_backup::with_repo_lock("git set remote", || {
            let prior = git_backup::configured_remote_url(&skills_dir);
            let published = git_backup::set_remote_unlocked(&skills_dir, clean)
                .and_then(|()| save_setting(clean));
            if let Err(e) = published {
                let restored = git_backup::restore_remote_url_unlocked(&skills_dir, prior.as_deref());
                if let Err(undo) = restored {
                    log::warn!("git set remote: could not put the previous origin back: {undo:#}");
                }
                return Err(e);
            }
            Ok(clean.to_string())
        })
    })
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct GithubBackupConnectResult {
    /// Credential-free HTTPS URL of the backup repository.
    pub url: String,
    pub login: String,
    pub repo_created: bool,
    /// False when a pre-existing PUBLIC repository was connected — the UI
    /// warns; app-created repositories are always private.
    pub repo_private: bool,
    /// True when the remote already has commits — the frontend restores
    /// (clones) instead of initializing a fresh backup.
    pub remote_has_content: bool,
}

/// GitHub guided connect (backup redesign Phase 2, PAT mode): validate the
/// token, find or create the private backup repository, store the token in
/// the OS keychain, and save the credential-free URL. The keychain is
/// mandatory here — guided mode never falls back to token-in-URL.
#[tauri::command]
pub async fn github_backup_connect(
    store: State<'_, Arc<SkillStore>>,
    token: String,
    repo_name: String,
) -> Result<GithubBackupConnectResult, AppError> {
    let store = store.inner().clone();
    sync_engine_pref(&store);
    tokio::task::spawn_blocking(move || {
        connect_with_token(&store, token.trim(), repo_name.trim(), "pat")
    })
    .await?
}

/// Shared tail of both connect paths (PAT and Device Flow): validate the
/// token, find/create the repo, keychain the token, save the URL, and probe
/// whether the remote already has content. `method` ("oauth" | "pat") is
/// persisted so the disconnect matrix (§3.1) can point revocation at the
/// right GitHub page.
fn connect_with_token(
    store: &SkillStore,
    token: &str,
    repo_name: &str,
    method: &str,
) -> Result<GithubBackupConnectResult, AppError> {
    if token.is_empty() {
        return Err(AppError::invalid_input("Token is empty"));
    }
    if !github_api::is_valid_repo_name(repo_name) {
        return Err(AppError::invalid_input("Invalid repository name"));
    }

    let proxy_url = store.proxy_url();
    let info = github_api::connect_backup_repo(token, repo_name, proxy_url.as_deref())
        .map_err(AppError::network)?;

    git_credentials::store_credential(
        "github.com",
        &git_credentials::RemoteCredential {
            username: info.login.clone(),
            password: token.to_string(),
        },
    )
    .map_err(|e| AppError::internal(format!("KEYCHAIN_UNAVAILABLE: {e:#}")))?;

    store
        .set_setting("git_backup_remote_url", &info.url)
        .map_err(AppError::db)?;
    store
        .set_setting("github_auth_method", method)
        .map_err(AppError::db)?;

    let remote_has_content =
        git_backup::remote_has_heads(&info.url).map_err(classify_git_chain)?;

    Ok(GithubBackupConnectResult {
        url: info.url,
        login: info.login,
        repo_created: info.repo_created,
        repo_private: info.repo_private,
        remote_has_content,
    })
}

#[tauri::command]
pub async fn github_device_flow_start(
    store: State<'_, Arc<SkillStore>>,
) -> Result<github_api::DeviceFlowStart, AppError> {
    let store = store.inner().clone();
    tokio::task::spawn_blocking(move || {
        let proxy_url = store.proxy_url();
        github_api::device_flow_start(proxy_url.as_deref()).map_err(AppError::network)
    })
    .await?
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct GithubDevicePollResult {
    /// "pending" | "slow_down" | "connected"
    pub status: String,
    pub result: Option<GithubBackupConnectResult>,
}

/// One device-flow poll. On authorization the OAuth token stays in the
/// backend: it goes straight through `connect_with_token` into the OS
/// keychain and is never returned to the webview.
#[tauri::command]
pub async fn github_device_flow_poll(
    store: State<'_, Arc<SkillStore>>,
    device_code: String,
    repo_name: String,
) -> Result<GithubDevicePollResult, AppError> {
    let store = store.inner().clone();
    sync_engine_pref(&store);
    tokio::task::spawn_blocking(move || {
        let proxy_url = store.proxy_url();
        match github_api::device_flow_poll(&device_code, proxy_url.as_deref())
            .map_err(AppError::network)?
        {
            github_api::DevicePollOutcome::Pending => Ok(GithubDevicePollResult {
                status: "pending".to_string(),
                result: None,
            }),
            github_api::DevicePollOutcome::SlowDown => Ok(GithubDevicePollResult {
                status: "slow_down".to_string(),
                result: None,
            }),
            github_api::DevicePollOutcome::Authorized { token } => {
                let result = connect_with_token(&store, &token, repo_name.trim(), "oauth")?;
                Ok(GithubDevicePollResult {
                    status: "connected".to_string(),
                    result: Some(result),
                })
            }
        }
    })
    .await?
}

/// Sanitize a remote URL before it is persisted anywhere: embedded
/// credentials go to the OS keychain, the returned URL is what the frontend
/// must save and display.
#[tauri::command]
pub async fn git_backup_sanitize_remote_url(url: String) -> Result<String, AppError> {
    git_fetcher::validate_git_url(&url).map_err(AppError::git)?;
    tokio::task::spawn_blocking(move || sanitize_url_to_keychain(url.trim()).map_err(AppError::git))
        .await?
}

#[tauri::command]
pub async fn git_backup_set_remote(
    store: State<'_, Arc<SkillStore>>,
    url: String,
) -> Result<String, AppError> {
    sync_engine_pref(&store);
    git_fetcher::validate_git_url(&url).map_err(AppError::git)?;
    let skills_dir = central_repo::skills_dir();
    tokio::task::spawn_blocking(move || {
        let effective = sanitize_url_to_keychain(url.trim()).map_err(AppError::git)?;
        git_backup::set_remote(&skills_dir, &effective).map_err(classify_git_chain)?;
        Ok(effective)
    })
    .await?
}

/// Disconnect the local machine from the backup remote (#260, §3.1 断开本机):
/// remove the git origin, clear the saved remote URL setting, and delete the
/// machine's stored access credential. Remote repository data and the local
/// repo are kept; other devices are unaffected.
#[tauri::command]
pub async fn git_backup_remove_remote(store: State<'_, Arc<SkillStore>>) -> Result<(), AppError> {
    let store = store.inner().clone();
    let skills_dir = central_repo::skills_dir();
    tokio::task::spawn_blocking(move || disconnect_local(&store, &skills_dir)).await?
}

fn disconnect_local(store: &SkillStore, skills_dir: &Path) -> Result<(), AppError> {
    // Collect credential hosts before the URLs are gone.
    let mut hosts = std::collections::HashSet::new();
    if let Some(url) = git_backup::raw_remote_url(skills_dir) {
        hosts.extend(git_credentials::https_host(&url));
    }
    if let Ok(Some(url)) = store.get_setting("git_backup_remote_url") {
        hosts.extend(git_credentials::https_host(&url));
    }

    git_backup::remove_remote(skills_dir).map_err(AppError::git)?;
    store
        .set_setting("git_backup_remote_url", "")
        .map_err(AppError::db)?;
    let _ = store.set_setting("github_auth_method", "");

    for host in hosts {
        if let Err(e) = git_credentials::delete_credential(&host) {
            log::warn!("git disconnect: failed to delete keychain credential: {e:#}");
        }
    }
    Ok(())
}

#[tauri::command]
pub async fn git_backup_commit(
    store: State<'_, Arc<SkillStore>>,
    message: String,
) -> Result<(), AppError> {
    let store = store.inner().clone();
    let skills_dir = central_repo::skills_dir();
    tokio::task::spawn_blocking(move || {
        git_backup::with_repo_lock("git commit", || {
            commit_with_metadata_unlocked(&store, &skills_dir, &message)
        })
        .map_err(AppError::git)
    })
    .await?
}

#[tauri::command]
pub async fn git_backup_push(store: State<'_, Arc<SkillStore>>) -> Result<(), AppError> {
    sync_engine_pref(&store);
    let skills_dir = central_repo::skills_dir();
    tokio::task::spawn_blocking(move || git_backup::push(&skills_dir).map_err(classify_git_chain)).await?
}

#[tauri::command]
pub async fn git_backup_pull(
    store: State<'_, Arc<SkillStore>>,
) -> Result<merge::MergeSummary, AppError> {
    let store = store.inner().clone();
    sync_engine_pref(&store);
    let skills_dir = central_repo::skills_dir();
    tokio::task::spawn_blocking(move || {
        git_backup::with_repo_lock("git pull", || {
            // sm-2eo.7 R11: refused before anything changes, the identity too.
            crate::core::reindex_guard::ensure_old_library_in()?;
            // Merge commits must carry this device's identity too.
            apply_device_identity(&store, &skills_dir);
            // Object merge by default since 3d-β; merge_engine=system is the
            // escape hatch back to the line-level git merge.
            let summary = pull_and_reconcile_unlocked(&store, &skills_dir)?;
            log_pull(&store, &summary);
            Ok(summary)
        })
        .map_err(classify_git_chain)
    })
    .await?
}

/// Pull the library and reindex it, under the caller's repo lock. Every
/// route that pulls comes through here: the app's pull and its sync, the
/// automatic backup and the CLI. So each ends the audit hold of every skill
/// the pull changed, as the skill's library folder before and after it
/// shows, and of no other (sm-2eo.2). While the old library is still being
/// taken in it refuses before it pulls, as the reindex after would
/// (sm-2eo.7 R10).
pub(crate) fn pull_and_reconcile_unlocked(
    store: &SkillStore,
    skills_dir: &Path,
) -> anyhow::Result<merge::MergeSummary> {
    crate::core::reindex_guard::ensure_old_library_in()?;
    let held = crate::core::audit_policy::HeldBeforePull::snapshot(store);
    let pulled = merge::gated_pull_unlocked(store, skills_dir);
    let reindexed = match &pulled {
        Ok(_) => reconcile_skills_index_unlocked(store),
        Err(_) => Ok(()),
    };
    // Whatever failed, the folders show what the pull changed.
    held.end_holds_it_changed(store, pulled.as_ref().ok());
    let summary = pulled?;
    reindexed?;
    Ok(summary)
}

/// Log a pull the app ran, as `summary` reports it.
fn log_pull(store: &SkillStore, summary: &merge::MergeSummary) {
    store.log_audit(
        crate::core::audit_log::AuditDraft::new("sync_merge")
            .detail(format!(
                "engine={} updated={} kept_local={} conflicts={} pending={}",
                summary.engine,
                summary.updated.len(),
                summary.kept_local.len(),
                summary.new_conflicts.len(),
                summary.pending_total
            ))
            .ok(),
    );
}

/// Outcome of a full sync transaction for the frontend.
#[derive(Debug, Clone, serde::Serialize)]
pub struct SyncOutcome {
    /// Local changes were committed as part of this sync.
    pub committed: bool,
    /// Merge result when a merge ran (None when nothing to pull).
    pub merge: Option<merge::MergeSummary>,
    pub pushed: bool,
    /// Snapshot tag on the pushed state (None when nothing was pushed).
    pub snapshot_tag: Option<String>,
}

/// Full backup sync as one transaction under a single repo lock (merge-engine
/// design §9 并发收敛): commit → fetch/merge → snapshot → push, retrying the
/// fetch/merge/push tail when another device pushes concurrently. Replaces
/// the frontend-orchestrated commit/pull/push sequence, whose lock gaps let a
/// benign race surface as a non-fast-forward "needs recovery" error.
#[tauri::command]
pub async fn git_backup_sync(
    store: State<'_, Arc<SkillStore>>,
    message: String,
) -> Result<SyncOutcome, AppError> {
    let store = store.inner().clone();
    sync_engine_pref(&store);
    let skills_dir = central_repo::skills_dir();
    tokio::task::spawn_blocking(move || {
        git_backup::with_repo_lock("git sync", || run_sync_blocking(&store, &skills_dir, &message))
            .map_err(classify_git_chain)
    })
    .await?
}

const SYNC_PUSH_ATTEMPTS: usize = 3;

pub(crate) fn run_sync_blocking(
    store: &SkillStore,
    skills_dir: &Path,
    message: &str,
) -> anyhow::Result<SyncOutcome> {
    // sm-2eo.7 R11: a pull it may need refuses while the old library is
    // still being taken in, so the whole sync refuses first, before it
    // commits, rather than after, with its commit left unreported.
    crate::core::reindex_guard::ensure_old_library_in()?;
    apply_device_identity(store, skills_dir);

    // Local changes first — they must be safe before any network step.
    sync_metadata::write_all_from_db_unlocked(store)?;
    // Rebuild the oversized exclusions BEFORE the dirty check: a previously
    // excluded skill that shrank below the limit re-enters the backup by
    // making .gitignore (and the skill itself) show up as changes.
    if let Err(e) =
        git_backup::apply_oversized_exclusions(skills_dir, git_backup::SKILL_SIZE_LIMIT_BYTES)
    {
        log::warn!("backup size: exclusion scan failed (continuing): {e:#}");
    }
    let committed = backup_commit::commit_pending_unlocked(skills_dir, message)?
        == CommitOutcome::Committed;

    // Best-effort initial fetch: a missing remote branch (fresh remote) or a
    // network failure must not block the local commit; push surfaces real
    // connectivity errors below when there is something to push.
    let branch = git_backup::current_branch(skills_dir);
    if let Err(e) = git_backup::fetch_branch(skills_dir, &branch) {
        log::info!("git sync: initial fetch failed (continuing): {e:#}");
    }

    let mut merge_summary: Option<merge::MergeSummary> = None;
    let mut pushed = false;
    let mut snapshot_tag: Option<String> = None;
    for attempt in 0..SYNC_PUSH_ATTEMPTS {
        let status = git_backup::get_status(skills_dir)?;
        if status.behind > 0 {
            merge_summary = Some(pull_and_reconcile_unlocked(store, skills_dir)?);
        }

        let status = git_backup::get_status(skills_dir)?;
        let needs_push =
            committed || status.ahead > 0 || matches!(status.upstream_health.as_str(), "no_upstream" | "push_failed");
        if !needs_push {
            break;
        }
        // Reuses an existing tag on HEAD, so retries don't mint duplicates.
        snapshot_tag = Some(git_backup::create_snapshot_tag_unlocked(skills_dir)?);
        match git_backup::push_unlocked(skills_dir) {
            Ok(()) => {
                pushed = true;
                break;
            }
            Err(e) => {
                let msg = format!("{e:#}");
                let rejected = msg.contains("non-fast-forward")
                    || msg.contains("fetch first")
                    || msg.contains("[rejected]")
                    || msg.contains("failed to push some refs");
                if !rejected || attempt + 1 == SYNC_PUSH_ATTEMPTS {
                    return Err(e);
                }
                log::info!("git sync: push rejected (attempt {}), refetching", attempt + 1);
                git_backup::fetch_branch(skills_dir, &branch)?;
            }
        }
    }

    store.log_audit(
        crate::core::audit_log::AuditDraft::new("sync")
            .detail(format!(
                "committed={} merged={} pushed={}",
                committed,
                merge_summary.is_some(),
                pushed
            ))
            .ok(),
    );
    Ok(SyncOutcome { committed, merge: merge_summary, pushed, snapshot_tag })
}

/// Pending "needs attention" conflicts (merge-engine design §4) for the
/// Backup page. Reads the rebuildable SQLite projection.
#[tauri::command]
pub async fn git_backup_pending_conflicts(
    store: State<'_, Arc<SkillStore>>,
) -> Result<Vec<crate::core::skill_store::PendingConflictRow>, AppError> {
    let store = store.inner().clone();
    tokio::task::spawn_blocking(move || store.list_pending_conflicts().map_err(AppError::db))
        .await?
}

/// Resolve one pending conflict (§4 解决动作): action is one of
/// "keep_local" | "use_remote" | "keep_both". Returns the safety snapshot
/// tag taken before the resolution.
#[tauri::command]
pub async fn git_backup_resolve_conflict(
    store: State<'_, Arc<SkillStore>>,
    skill_id: String,
    action: String,
) -> Result<String, AppError> {
    let Some(action) = merge::resolve::ResolveAction::parse(&action) else {
        return Err(AppError::invalid_input("Unknown resolve action"));
    };
    let store = store.inner().clone();
    let skills_dir = central_repo::skills_dir();
    tokio::task::spawn_blocking(move || {
        resolve_conflict_blocking(&store, &skills_dir, &skill_id, action).map_err(classify_git_chain)
    })
    .await?
}

/// The work of [`git_backup_resolve_conflict`]. A resolution that landed is
/// reindexed and audited even when it kept a copy set aside: the message
/// that says where follows them (Codex #19).
pub(crate) fn resolve_conflict_blocking(
    store: &SkillStore,
    skills_dir: &Path,
    skill_id: &str,
    action: merge::resolve::ResolveAction,
) -> anyhow::Result<String> {
    git_backup::with_repo_lock("resolve conflict", || {
        // Before the safety tag, as the reindex after would (sm-2eo.7 R10).
        crate::core::reindex_guard::ensure_old_library_in()?;
        apply_device_identity(store, skills_dir);
        let outcome = merge::resolve::resolve_conflict_outcome_unlocked(store, skills_dir, skill_id, action)?;
        reconcile_skills_index_unlocked(store)?;
        store.log_audit(
            crate::core::audit_log::AuditDraft::new("resolve_conflict")
                .skill(skill_id, skill_id)
                .detail(format!("action={action:?}"))
                .ok(),
        );
        match outcome.kept {
            Some(kept) => Err(kept),
            None => Ok(outcome.safety_tag),
        }
    })
}

/// Clone the remote into the skills directory. Local skills that differ from
/// the remote's same-named copies stop the clone (`CLONE_LOCAL_DIFFERS`)
/// unless `set_aside` is exactly that list, as the user confirmed it: their
/// local versions are then copied to a folder beside the library, returned.
#[tauri::command]
pub async fn git_backup_clone(
    store: State<'_, Arc<SkillStore>>,
    url: String,
    set_aside: Option<Vec<String>>,
) -> Result<Option<String>, AppError> {
    git_fetcher::validate_git_url(&url).map_err(AppError::git)?;
    let store = store.inner().clone();
    sync_engine_pref(&store);
    let skills_dir = central_repo::skills_dir();
    tokio::task::spawn_blocking(move || {
        let effective = sanitize_url_to_keychain(url.trim()).map_err(AppError::git)?;
        git_backup::with_repo_lock("git clone", || {
            // Before the clone, as the reindex after would (sm-2eo.7 R10).
            crate::core::reindex_guard::ensure_old_library_in()?;
            let local_copies = git_backup::clone_into_unlocked(
                &skills_dir,
                &effective,
                &set_aside.unwrap_or_default(),
            )?;
            apply_device_identity(&store, &skills_dir);
            reconcile_skills_index_unlocked(&store)
                .map_err(|e| name_what_was_left(e, &[("local versions of differing skills", &local_copies)]))?;
            Ok(local_copies.map(|path| path.display().to_string()))
        })
        .map_err(classify_git_chain)
    })
    .await?
}

/// What a re-clone left beside the library (see [`git_backup::RecloneOutcome`]).
#[derive(Debug, Clone, serde::Serialize)]
pub struct RecloneResult {
    pub kept_git: Option<String>,
    pub local_copies: Option<String>,
}

/// Recovery: set the local `.git` aside and re-clone from the configured
/// remote. Existing skill files go through the same flow as
/// [`git_backup_clone`], including `set_aside`.
#[tauri::command]
pub async fn git_backup_reclone(
    store: State<'_, Arc<SkillStore>>,
    url: String,
    set_aside: Option<Vec<String>>,
) -> Result<RecloneResult, AppError> {
    git_fetcher::validate_git_url(&url).map_err(AppError::git)?;
    let store = store.inner().clone();
    sync_engine_pref(&store);
    let skills_dir = central_repo::skills_dir();
    tokio::task::spawn_blocking(move || {
        let effective = sanitize_url_to_keychain(url.trim()).map_err(AppError::git)?;
        git_backup::with_repo_lock("git reclone", || {
            // Before the re-clone, as the reindex after would (sm-2eo.7 R10).
            crate::core::reindex_guard::ensure_old_library_in()?;
            let outcome = git_backup::reclone_from_remote_unlocked(
                &skills_dir,
                &effective,
                &set_aside.unwrap_or_default(),
            )?;
            apply_device_identity(&store, &skills_dir);
            reconcile_skills_index_unlocked(&store).map_err(|e| {
                name_what_was_left(
                    e,
                    &[
                        ("the previous .git history", &outcome.kept_git),
                        ("local versions of differing skills", &outcome.local_copies),
                    ],
                )
            })?;
            let shown = |path: Option<std::path::PathBuf>| path.map(|p| p.display().to_string());
            Ok(RecloneResult {
                kept_git: shown(outcome.kept_git),
                local_copies: shown(outcome.local_copies),
            })
        })
        .map_err(classify_git_chain)
    })
    .await?
}

/// An error after a (re-)clone that left files beside the library must still
/// say where they are.
fn name_what_was_left(
    e: anyhow::Error,
    left: &[(&str, &Option<std::path::PathBuf>)],
) -> anyhow::Error {
    let kept: Vec<String> = left
        .iter()
        .filter_map(|(what, path)| path.as_ref().map(|p| format!("{what} kept at {}", p.display())))
        .collect();
    if kept.is_empty() {
        e
    } else {
        e.context(format!("cloned, with {}", kept.join("; ")))
    }
}

#[tauri::command]
pub async fn git_backup_create_snapshot(
    store: State<'_, Arc<SkillStore>>,
) -> Result<String, AppError> {
    let _ = store;
    let skills_dir = central_repo::skills_dir();
    tokio::task::spawn_blocking(move || {
        git_backup::create_snapshot_tag(&skills_dir).map_err(AppError::git)
    })
    .await?
}

#[tauri::command]
pub async fn git_backup_list_versions(
    store: State<'_, Arc<SkillStore>>,
    limit: Option<u32>,
) -> Result<Vec<git_backup::GitBackupVersion>, AppError> {
    let _ = store;
    let skills_dir = central_repo::skills_dir();
    tokio::task::spawn_blocking(move || {
        git_backup::list_snapshot_versions(&skills_dir, limit.map(|v| v as usize))
            .map_err(AppError::git)
    })
    .await?
}

/// Restore a snapshot. Returns the safety-point tag that captured the
/// pre-restore state, so the UI can tell the user the restore is undoable.
#[tauri::command]
pub async fn git_backup_restore_version(
    store: State<'_, Arc<SkillStore>>,
    tag: String,
) -> Result<String, AppError> {
    let store = store.inner().clone();
    let skills_dir = central_repo::skills_dir();
    tokio::task::spawn_blocking(move || {
        git_backup::with_repo_lock("git restore snapshot", || {
            // Before the safety point, as the reindex after would (sm-2eo.7 R10).
            crate::core::reindex_guard::ensure_old_library_in()?;
            // The safety-point and restore commits are made by this device.
            apply_device_identity(&store, &skills_dir);
            let safety_tag = git_backup::restore_snapshot_version_unlocked(&skills_dir, &tag)?;
            reconcile_skills_index_unlocked(&store)?;
            Ok(safety_tag)
        })
        .map_err(AppError::git)
    })
    .await?
}

/// Effective device name (§4.3 设备命名): the saved setting, or a persisted
/// hostname-derived default.
#[tauri::command]
pub async fn backup_device_name(store: State<'_, Arc<SkillStore>>) -> Result<String, AppError> {
    let store = store.inner().clone();
    tokio::task::spawn_blocking(move || Ok(effective_device_name(&store))).await?
}

/// Rename this device. Only affects backups made from now on — history keeps
/// the author it was written with. Returns the sanitized name actually saved.
#[tauri::command]
pub async fn backup_set_device_name(
    store: State<'_, Arc<SkillStore>>,
    name: String,
) -> Result<String, AppError> {
    let store = store.inner().clone();
    tokio::task::spawn_blocking(move || {
        let sanitized = git_backup::sanitize_device_name(&name);
        if sanitized.is_empty() {
            return Err(AppError::invalid_input("Device name is empty"));
        }
        store
            .set_setting("backup_device_name", &sanitized)
            .map_err(AppError::db)?;
        let skills_dir = central_repo::skills_dir();
        if let Err(e) = git_backup::configure_device_identity(&skills_dir, &sanitized) {
            log::warn!("device name: failed to configure git identity: {e:#}");
        }
        Ok(sanitized)
    })
    .await?
}

#[tauri::command]
pub async fn git_backup_size_report() -> Result<git_backup::BackupSizeReport, AppError> {
    let skills_dir = central_repo::skills_dir();
    tokio::task::spawn_blocking(move || git_backup::size_report(&skills_dir).map_err(AppError::io))
        .await?
}

/// Migrate credentials embedded in the remote URL (`user:token@host`) into
/// the OS keychain (§3.7). Rewrites `.git/config` and the saved setting to
/// the credential-free URL, verifies authentication still works, and rolls
/// everything back on any failure — no half-migrated state. Returns the
/// sanitized URL when a migration happened, `None` when there was nothing to
/// migrate.
#[tauri::command]
pub async fn git_backup_migrate_credentials(
    store: State<'_, Arc<SkillStore>>,
) -> Result<Option<String>, AppError> {
    let store = store.inner().clone();
    tokio::task::spawn_blocking(move || migrate_embedded_credentials(&store).map_err(AppError::git))
        .await?
}

pub fn migrate_embedded_credentials(store: &SkillStore) -> anyhow::Result<Option<String>> {
    sync_engine_pref(store);
    let skills_dir = central_repo::skills_dir();
    git_backup::with_repo_lock("git credential migration", || {
        migrate_embedded_credentials_unlocked(store, &skills_dir)
    })
}

fn migrate_embedded_credentials_unlocked(
    store: &SkillStore,
    skills_dir: &Path,
) -> anyhow::Result<Option<String>> {
    let has_embedded = |url: &String| git_credentials::split_credentials_from_url(url).is_some();

    let config_url = if skills_dir.join(".git").exists() {
        git_backup::raw_remote_url(skills_dir)
    } else {
        None
    };
    let setting_url = store
        .get_setting("git_backup_remote_url")
        .ok()
        .flatten()
        .filter(|s| !s.trim().is_empty());

    let config_had_creds = config_url.as_ref().map(has_embedded).unwrap_or(false);
    let source_url = if config_had_creds {
        config_url.clone()
    } else {
        setting_url.clone().filter(has_embedded)
    };
    let Some(source_url) = source_url else {
        return Ok(None);
    };

    let (cred, sanitized) = git_credentials::split_credentials_from_url(&source_url)
        .expect("source_url was checked to carry credentials");
    let host = git_credentials::https_host(&sanitized)
        .context("Cannot determine host for credential migration")?;

    // Step 1: token into the keychain. Nothing on disk has changed yet, so a
    // failure here leaves everything as it was.
    git_credentials::store_credential(&host, &cred)?;

    // Step 2: rewrite `.git/config` to the credential-free URL, then verify
    // that authentication through the keychain still works. Any failure rolls
    // back to the exact previous state.
    if config_had_creds {
        if let Err(e) = git_backup::set_remote_url_only(skills_dir, &sanitized) {
            let _ = git_credentials::delete_credential(&host);
            return Err(e);
        }
        if let Err(e) = git_backup::verify_remote_auth(skills_dir) {
            let _ = git_backup::set_remote_url_only(skills_dir, &source_url);
            let _ = git_credentials::delete_credential(&host);
            return Err(e.context(
                "Credential migration verification failed; previous configuration restored",
            ));
        }
    }

    // Step 3: rewrite the saved setting.
    if setting_url.as_deref() != Some(sanitized.as_str()) {
        if let Err(e) = store.set_setting("git_backup_remote_url", &sanitized) {
            if config_had_creds {
                let _ = git_backup::set_remote_url_only(skills_dir, &source_url);
            }
            let _ = git_credentials::delete_credential(&host);
            return Err(e);
        }
    }

    log::info!("git credentials: migrated embedded token to OS keychain for {host}");
    Ok(Some(sanitized))
}

#[cfg(test)]
mod tests {
    use super::*;
    use git_credentials::{Keychain, RemoteCredential};

    struct TestEnv {
        _lock: std::sync::MutexGuard<'static, ()>,
        _tmp: tempfile::TempDir,
        store: SkillStore,
        skills_dir: std::path::PathBuf,
    }

    impl Drop for TestEnv {
        fn drop(&mut self) {
            central_repo::set_test_base_dir_override(None);
        }
    }

    /// Isolated base dir (askpass script, skills repo, DB) + mock keyring.
    fn test_env() -> TestEnv {
        git_credentials::use_mock_keyring();
        let lock = central_repo::test_base_dir_lock();
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("base");
        central_repo::set_test_base_dir_override(Some(base.clone()));
        let skills_dir = central_repo::skills_dir();
        std::fs::create_dir_all(&skills_dir).unwrap();
        let store = SkillStore::new(&base.join("test.db")).unwrap();
        TestEnv {
            _lock: lock,
            _tmp: tmp,
            store,
            skills_dir,
        }
    }

    fn git(dir: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn origin_url(dir: &Path) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["remote", "get-url", "origin"])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[test]
    fn device_name_default_persists_and_rename_updates_repo_config() {
        let env = test_env();
        // First resolve derives a hostname default and persists it, so the
        // name stays stable even if the hostname later changes.
        let name = effective_device_name(&env.store);
        assert!(!name.is_empty());
        assert_eq!(
            env.store.get_setting("backup_device_name").unwrap().as_deref(),
            Some(name.as_str())
        );

        // With a repo present, a rename rewrites the repo-local identity used
        // for all future commits (§4.3).
        git(&env.skills_dir, &["init", "-b", "main"]);
        env.store
            .set_setting("backup_device_name", "Work Laptop")
            .unwrap();
        apply_device_identity(&env.store, &env.skills_dir);
        let user_name = std::process::Command::new("git")
            .arg("-C")
            .arg(&env.skills_dir)
            .args(["config", "--local", "--get", "user.name"])
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&user_name.stdout).trim(),
            "Work Laptop"
        );
    }

    #[test]
    fn sync_transaction_commits_merges_and_pushes_in_one_call() {
        let env = test_env();
        // Local repo wired to a bare remote.
        let remote = env._tmp.path().join("remote.git");
        assert!(std::process::Command::new("git")
            .args(["init", "--bare", "--initial-branch=main"])
            .arg(&remote)
            .output()
            .unwrap()
            .status
            .success());
        crate::core::git_backup::init_repo_unlocked(&env.skills_dir, "Device A").unwrap();
        crate::core::git_backup::set_remote_unlocked(&env.skills_dir, remote.to_str().unwrap())
            .unwrap();
        crate::core::git_backup::push_unlocked(&env.skills_dir).unwrap();

        // Another device clones and pushes a change (with protocol markers).
        let other = env._tmp.path().join("other");
        assert!(std::process::Command::new("git")
            .arg("clone")
            .arg(&remote)
            .arg(&other)
            .output()
            .unwrap()
            .status
            .success());
        crate::core::git_backup::configure_device_identity(&other, "Device B").unwrap();
        std::fs::write(other.join("from-b.md"), "b").unwrap();
        crate::core::git_backup::commit_all_unlocked(&other, "from B").unwrap();
        git(&other, &["push", "origin", "main"]);

        // Local uncommitted edit + being behind: one sync call must commit,
        // merge, snapshot and push — no separate commit/pull/push round trips.
        std::fs::write(env.skills_dir.join("local.md"), "a").unwrap();
        let outcome = run_sync_blocking(&env.store, &env.skills_dir, "backup").unwrap();
        assert!(outcome.committed);
        assert!(outcome.merge.is_some(), "a merge must have run");
        assert!(outcome.pushed);
        assert!(outcome.snapshot_tag.is_some());

        // Remote now holds the merged state with both files.
        let remote_head = {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(&remote)
                .args(["rev-parse", "main"])
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        let local_head = {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(&env.skills_dir)
                .args(["rev-parse", "HEAD"])
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        assert_eq!(remote_head, local_head);
        assert!(env.skills_dir.join("from-b.md").exists());
        assert!(env.skills_dir.join("local.md").exists());

        // A second sync with nothing new is a full no-op.
        let quiet = run_sync_blocking(&env.store, &env.skills_dir, "backup").unwrap();
        assert!(!quiet.committed);
        assert!(quiet.merge.is_none());
        assert!(!quiet.pushed);
        assert!(quiet.snapshot_tag.is_none());
    }

    #[test]
    fn migrate_is_noop_without_embedded_credentials() {
        let env = test_env();
        git(&env.skills_dir, &["init", "-b", "main"]);
        git(
            &env.skills_dir,
            &["remote", "add", "origin", "https://github.com/acme/repo.git"],
        );
        env.store
            .set_setting("git_backup_remote_url", "https://github.com/acme/repo.git")
            .unwrap();

        let result =
            migrate_embedded_credentials_unlocked(&env.store, &env.skills_dir).unwrap();
        assert_eq!(result, None);
        assert_eq!(origin_url(&env.skills_dir), "https://github.com/acme/repo.git");
    }

    #[test]
    fn disconnect_clears_origin_and_setting_and_is_idempotent() {
        // #260 acceptance: after "disconnect this machine" neither the git
        // origin nor the saved setting may survive, so nothing can backfill
        // the URL when the settings page reopens.
        let env = test_env();
        git(&env.skills_dir, &["init", "-b", "main"]);
        git(
            &env.skills_dir,
            &["remote", "add", "origin", "https://github.com/acme/repo.git"],
        );
        env.store
            .set_setting("git_backup_remote_url", "https://github.com/acme/repo.git")
            .unwrap();

        disconnect_local(&env.store, &env.skills_dir).unwrap();
        assert_eq!(origin_url(&env.skills_dir), "");
        assert_eq!(
            env.store.get_setting("git_backup_remote_url").unwrap().as_deref(),
            Some("")
        );

        // A second disconnect (nothing left to remove) must still succeed.
        disconnect_local(&env.store, &env.skills_dir).unwrap();
    }

    #[test]
    fn migrate_sanitizes_setting_when_no_repo_exists() {
        let env = test_env();
        // Only the saved setting carries a token (repo not initialized yet):
        // the token moves to the keychain and the setting is rewritten, with
        // no network verification possible or needed.
        env.store
            .set_setting(
                "git_backup_remote_url",
                "https://user:tok@github.com/acme/repo.git",
            )
            .unwrap();

        let result =
            migrate_embedded_credentials_unlocked(&env.store, &env.skills_dir).unwrap();
        assert_eq!(result.as_deref(), Some("https://github.com/acme/repo.git"));
        assert_eq!(
            env.store.get_setting("git_backup_remote_url").unwrap().as_deref(),
            Some("https://github.com/acme/repo.git")
        );
    }

    #[test]
    fn migrate_rolls_back_config_and_setting_on_verify_failure() {
        let env = test_env();
        // Unreachable host: verification must fail after the config rewrite,
        // and the rollback must restore the exact original state (§3.7 —
        // no half-migrated state).
        let token_url = "https://user:sometok@127.0.0.1:1/acme/repo.git";
        git(&env.skills_dir, &["init", "-b", "main"]);
        git(&env.skills_dir, &["remote", "add", "origin", token_url]);
        env.store
            .set_setting("git_backup_remote_url", token_url)
            .unwrap();

        let err = migrate_embedded_credentials_unlocked(&env.store, &env.skills_dir).unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("verification failed"),
            "unexpected error: {msg}"
        );
        assert!(
            !msg.contains("sometok"),
            "token must not leak into the error: {msg}"
        );
        assert_eq!(origin_url(&env.skills_dir), token_url);
        assert_eq!(
            env.store.get_setting("git_backup_remote_url").unwrap().as_deref(),
            Some(token_url)
        );
    }

    // ── Entry points shared with the CLI (sm-1pg.3, 24f74cd) ──

    /// A keychain whose entries a test can read back, from any thread.
    #[derive(Default)]
    struct RecordingKeychain(
        std::sync::Mutex<std::collections::BTreeMap<String, RemoteCredential>>,
    );

    impl RecordingKeychain {
        fn is_empty(&self) -> bool {
            self.0.lock().unwrap().is_empty()
        }
    }

    impl Keychain for RecordingKeychain {
        fn load(&self, host: &str) -> anyhow::Result<Option<RemoteCredential>> {
            Ok(self.0.lock().unwrap().get(host).cloned())
        }

        fn store(&self, host: &str, cred: &RemoteCredential) -> anyhow::Result<()> {
            self.0.lock().unwrap().insert(host.to_string(), cred.clone());
            Ok(())
        }

        fn delete(&self, host: &str) -> anyhow::Result<()> {
            self.0.lock().unwrap().remove(host);
            Ok(())
        }
    }

    fn credential(username: &str, password: &str) -> RemoteCredential {
        RemoteCredential {
            username: username.to_string(),
            password: password.to_string(),
        }
    }

    /// The keychain holds one credential per host: a CLI command that fails
    /// with a new one must not leave the working one replaced.
    #[test]
    fn a_failed_command_puts_the_hosts_previous_credential_back() {
        let host = "git.example.com";
        let url = "https://bot:new-secret@git.example.com/acme/backup.git";
        let keychain = RecordingKeychain::default();
        keychain.store(host, &credential("owner", "old-secret")).unwrap();

        let err = with_url_credentials_in(&keychain, url, |clean| -> anyhow::Result<()> {
            assert_eq!(clean, "https://git.example.com/acme/backup.git");
            assert_eq!(keychain.load(host).unwrap(), Some(credential("bot", "new-secret")));
            anyhow::bail!("refused by the remote")
        })
        .unwrap_err();
        assert_eq!(format!("{err:#}"), "refused by the remote");
        assert_eq!(keychain.load(host).unwrap(), Some(credential("owner", "old-secret")));

        let empty = RecordingKeychain::default();
        with_url_credentials_in(&empty, url, |_| -> anyhow::Result<()> {
            anyhow::bail!("refused by the remote")
        })
        .unwrap_err();
        assert_eq!(empty.load(host).unwrap(), None, "a failure left the new credential");

        with_url_credentials_in(&keychain, url, |_| Ok(())).unwrap();
        assert_eq!(keychain.load(host).unwrap(), Some(credential("bot", "new-secret")));
    }

    /// The fork's guard still decides what may be moved: a URL that hides a
    /// secret where the keychain cannot take it runs nothing and stores
    /// nothing.
    #[test]
    fn a_url_the_guard_refuses_runs_nothing() {
        let keychain = RecordingKeychain::default();
        for url in [
            "https://bot:sm-hidden-1@git.example.com/r.git#sm-hidden-2",
            "https://git.example.com/r.git?access_token=sm-hidden-3",
        ] {
            let mut ran = false;
            let err = with_url_credentials_in(&keychain, url, |_| {
                ran = true;
                Ok(())
            })
            .unwrap_err();
            assert!(!ran, "{url} reached the command");
            assert!(!format!("{err:#}").contains("sm-hidden"), "{err:#}");
        }
        assert!(keychain.is_empty());
    }

    /// A refused set-remote (no repo yet) changes neither the setting nor the
    /// origin.
    #[test]
    fn a_refused_set_backup_remote_changes_nothing() {
        let env = test_env();
        let token_url = "https://user:sometok@127.0.0.1:1/acme/repo.git";

        assert!(set_backup_remote(&env.store, token_url).is_err());
        assert_eq!(env.store.get_setting("git_backup_remote_url").unwrap(), None);
        assert!(!env.skills_dir.join(".git").exists());
    }

    /// Two commands with credentials for one host at once: the one that
    /// fails never puts back what it read over the credential the other
    /// stored and succeeded with, nor takes that credential out while the
    /// other is using it (sm-1pg.3 A5).
    #[test]
    fn a_failing_command_never_undoes_a_sibling_credential() {
        let host = "git.example.com";
        let winner = "https://bot:winner-secret@git.example.com/acme/backup.git";
        let loser = "https://bot:loser-secret@git.example.com/acme/backup.git";
        for round in 0..8 {
            let keychain = RecordingKeychain::default();
            let start = std::sync::Barrier::new(2);
            let pause = std::time::Duration::from_millis(if round % 2 == 0 { 20 } else { 1 });
            std::thread::scope(|threads| {
                threads.spawn(|| {
                    start.wait();
                    with_url_credentials_in(&keychain, loser, |_| -> anyhow::Result<()> {
                        std::thread::sleep(pause);
                        anyhow::bail!("refused by the remote")
                    })
                    .unwrap_err();
                });
                threads.spawn(|| {
                    start.wait();
                    with_url_credentials_in(&keychain, winner, |_| {
                        std::thread::sleep(pause);
                        let held = keychain.load(host).unwrap();
                        assert_eq!(held, Some(credential("bot", "winner-secret")));
                        Ok(())
                    })
                    .unwrap();
                });
            });
            assert_eq!(
                keychain.load(host).unwrap(),
                Some(credential("bot", "winner-secret")),
                "round {round}: the failing command undid its sibling's credential"
            );
        }
    }

    /// A set-remote whose setting cannot be saved leaves origin, the
    /// setting and the host's credential as they were, with or without an
    /// origin before it (sm-1pg.3 A5).
    #[test]
    fn a_set_remote_whose_setting_cannot_be_saved_changes_nothing() {
        let env = test_env();
        init_backup_repo(&env.store).unwrap();
        let host = "127.0.0.1:1";
        let token_url = "https://bot:new-secret@127.0.0.1:1/acme/backup.git";
        let keychain = RecordingKeychain::default();
        let unsaved = |_: &str| -> anyhow::Result<()> { anyhow::bail!("the settings are read-only") };
        let setting = || env.store.get_setting("git_backup_remote_url").unwrap();

        let err = set_backup_remote_in(&keychain, &env.store, token_url, unsaved).unwrap_err();
        assert_eq!(format!("{err:#}"), "the settings are read-only");
        assert_eq!(origin_url(&env.skills_dir), "");
        assert_eq!(setting(), None);
        assert!(keychain.is_empty());

        let prior = "https://127.0.0.1:1/acme/old.git";
        keychain.store(host, &credential("owner", "old-secret")).unwrap();
        let saved = |clean: &str| env.store.set_setting("git_backup_remote_url", clean);
        set_backup_remote_in(&keychain, &env.store, prior, saved).unwrap();

        set_backup_remote_in(&keychain, &env.store, token_url, unsaved).unwrap_err();
        assert_eq!(origin_url(&env.skills_dir), prior);
        assert_eq!(setting().as_deref(), Some(prior));
        assert_eq!(keychain.load(host).unwrap(), Some(credential("owner", "old-secret")));
        let config = std::fs::read_to_string(env.skills_dir.join(".git/config")).unwrap();
        assert!(!config.contains("new-secret"), "{config}");
    }

    /// The CLI's `git init` skipped writing the metadata, so the first
    /// snapshot of a library whose presets had never been written out did not
    /// carry them.
    #[test]
    fn init_backup_repo_puts_the_metadata_in_the_first_snapshot() {
        let env = test_env();
        env.store
            .insert_scenario(&crate::core::skill_store::ScenarioRecord {
                id: "p1".to_string(),
                name: "Work".to_string(),
                description: None,
                icon: None,
                sort_order: 0,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();
        assert!(!sync_metadata::metadata_dir().exists());

        init_backup_repo(&env.store).unwrap();

        let tracked = std::process::Command::new("git")
            .arg("-C")
            .arg(&env.skills_dir)
            .args(["ls-files", ".skills-manager/scenarios"])
            .output()
            .unwrap();
        assert!(
            !String::from_utf8_lossy(&tracked.stdout).trim().is_empty(),
            "the preset's metadata is not in the first commit"
        );
    }

    /// The CLI's `git clone` left the index as it was. A backup made before
    /// metadata existed holds only skill folders, which nothing at startup
    /// indexes, so the cloned skills stayed invisible.
    #[test]
    fn clone_backup_indexes_what_it_cloned() {
        let env = test_env();
        let remote = bare_backup(&env);

        clone_backup(&env.store, remote.to_str().unwrap(), false).unwrap();

        assert_eq!(skill_names(&env.store), vec!["foo".to_string()]);
    }

    /// A bare repository holding one skill folder, `foo`, and no metadata:
    /// a backup made before metadata existed.
    fn bare_backup(env: &TestEnv) -> std::path::PathBuf {
        let source = env._tmp.path().join("source");
        std::fs::create_dir_all(source.join("foo")).unwrap();
        std::fs::write(source.join("foo/SKILL.md"), "---\nname: foo\n---\n").unwrap();
        git(&source, &["init", "-b", "main"]);
        git(&source, &["add", "-A"]);
        git(
            &source,
            &["-c", "user.name=T", "-c", "user.email=t@example.com", "commit", "-m", "old backup"],
        );
        let remote = env._tmp.path().join("remote.git");
        assert!(std::process::Command::new("git")
            .args(["clone", "--bare"])
            .arg(&source)
            .arg(&remote)
            .output()
            .unwrap()
            .status
            .success());
        remote
    }

    fn skill_names(store: &SkillStore) -> Vec<String> {
        store.get_all_skills().unwrap().into_iter().map(|skill| skill.name).collect()
    }

    /// `path` as a `file://` URI: `file:///C:/...` on Windows,
    /// `file:///tmp/...` elsewhere.
    fn file_uri(path: &Path) -> String {
        let slashed = path.to_string_lossy().replace('\\', "/");
        match slashed.starts_with('/') {
            true => format!("file://{slashed}"),
            false => format!("file:///{slashed}"),
        }
    }

    /// A backup on a local or mounted disk is the CLI user's to choose: a
    /// plain path and a `file://` URI without a user, query or fragment are
    /// cloned from and set as the remote as they are (sm-1pg.3 A4).
    #[test]
    fn a_local_path_or_a_clean_file_uri_is_a_backup_remote() {
        let env = test_env();
        let remote = bare_backup(&env);
        let uri = file_uri(&remote);

        clone_backup(&env.store, &uri, false).unwrap();
        assert_eq!(skill_names(&env.store), vec!["foo".to_string()]);
        assert_eq!(origin_url(&env.skills_dir), uri);

        let local = remote.to_string_lossy().to_string();
        for url in [local.as_str(), uri.as_str()] {
            assert_eq!(set_backup_remote(&env.store, url).unwrap(), url);
            assert_eq!(origin_url(&env.skills_dir), url);
            assert_eq!(env.store.get_setting("git_backup_remote_url").unwrap().as_deref(), Some(url));
        }
    }

    /// The guard keeps a clean `file://` URI, whatever names its folder, and
    /// refuses one with a user, a query or a fragment before anything runs
    /// or is stored, without repeating the secret.
    #[test]
    fn a_file_uri_is_kept_unless_it_carries_a_user_query_or_fragment() {
        let keychain = RecordingKeychain::default();
        for url in [
            "file:///C:/backups/skills.git",
            "file:///tmp/skills.git",
            "file://localhost/srv/skills.git",
            "file://server/share/skills.git",
        ] {
            let used = with_url_credentials_in(&keychain, url, |clean| Ok(clean.to_string()));
            assert_eq!(used.unwrap(), url);
        }
        for url in [
            "file://user:sm-hidden-1@host/repo.git",
            "file://sm-hidden-2@host/repo.git",
            "file:///repo.git?token=sm-hidden-3",
            "file:///repo.git#sm-hidden-4",
        ] {
            let mut ran = false;
            let err = with_url_credentials_in(&keychain, url, |_| {
                ran = true;
                Ok(())
            })
            .unwrap_err();
            assert!(!ran, "{url} reached the command");
            assert!(!format!("{err:#}").contains("sm-hidden"), "{err:#}");
        }
        assert!(keychain.is_empty());
    }

    // ── reconciling what a clone or restore brought (sm-1pg.3 A6) ──

    fn skill_folder(env: &TestEnv, name: &str) -> std::path::PathBuf {
        let dir = env.skills_dir.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("SKILL.md"), format!("---\nname: {name}\n---\n")).unwrap();
        dir
    }

    fn skill_row(id: &str, central_path: &Path) -> crate::core::skill_store::SkillRecord {
        crate::core::skill_store::SkillRecord {
            id: id.to_string(),
            name: id.to_string(),
            description: None,
            source_type: "import".to_string(),
            source_ref: None,
            source_ref_resolved: None,
            source_subpath: None,
            source_branch: None,
            source_revision: None,
            remote_revision: None,
            central_path: central_path.to_string_lossy().to_string(),
            content_hash: None,
            enabled: true,
            created_at: 1,
            updated_at: 1,
            status: "ok".to_string(),
            update_status: "local_only".to_string(),
            last_checked_at: None,
            last_check_error: None,
        }
    }

    /// Each row's id, name and folder, in id order.
    fn rows(store: &SkillStore) -> Vec<(String, String, String)> {
        let mut rows: Vec<_> = store
            .get_all_skills()
            .unwrap()
            .into_iter()
            .map(|skill| (skill.id, skill.name, skill.central_path))
            .collect();
        rows.sort();
        rows
    }

    fn reindex_failed_marker() -> std::path::PathBuf {
        central_repo::base_dir().join(".skills-manager.reindex-failed")
    }

    /// A snapshot only partly there (skill records without the schema, or
    /// presets alone) fails closed: the rows stay as they were, no folder is
    /// taken in under a fresh id, and the failure marker is left. This
    /// device's identity files alone are no snapshot: that library is one
    /// backed up before metadata existed, and its folders are taken in.
    #[test]
    fn a_partial_snapshot_fails_closed_and_leaves_the_failure_marker() {
        let env = test_env();
        let kept = skill_folder(&env, "kept");
        env.store.insert_skill(&skill_row("kept-id", &kept)).unwrap();
        sync_metadata::write_all_from_db_unlocked(&env.store).unwrap();
        skill_folder(&env, "arrived");
        let meta = sync_metadata::metadata_dir();
        std::fs::remove_file(meta.join("schema.json")).unwrap();
        assert!(meta.join("skills").join("kept-id.json").is_file());
        let before = rows(&env.store);

        reconcile_skills_index_unlocked(&env.store).unwrap_err();
        assert_eq!(rows(&env.store), before);
        assert!(reindex_failed_marker().is_file());

        std::fs::remove_file(reindex_failed_marker()).unwrap();
        std::fs::remove_dir_all(&meta).unwrap();
        std::fs::create_dir_all(meta.join("presets")).unwrap();
        reconcile_skills_index_unlocked(&env.store).unwrap_err();
        assert_eq!(rows(&env.store), before);
        assert!(reindex_failed_marker().is_file());

        std::fs::remove_file(reindex_failed_marker()).unwrap();
        std::fs::remove_dir_all(&meta).unwrap();
        std::fs::create_dir_all(meta.join("devices")).unwrap();
        std::fs::write(meta.join("device.json"), "{}").unwrap();
        reconcile_skills_index_unlocked(&env.store).unwrap();
        let names: Vec<String> = rows(&env.store).into_iter().map(|(_, name, _)| name).collect();
        assert_eq!(names.len(), 2);
        assert!(names.contains(&"kept-id".to_string()) && names.contains(&"arrived".to_string()));
        assert!(sync_metadata::has_complete_skill_snapshot());
        assert!(!reindex_failed_marker().exists());
    }

    /// A library backed up before metadata existed is taken in as one
    /// transaction: a failure after its first row change leaves every row
    /// as it was and the failure marker, and the next try takes it in.
    #[test]
    fn a_failed_pre_metadata_reconcile_changes_no_row() {
        let env = test_env();
        let kept = skill_folder(&env, "kept");
        env.store.insert_skill(&skill_row("kept-id", &kept)).unwrap();
        let gone = env.skills_dir.join("gone");
        env.store.insert_skill(&skill_row("gone-id", &gone)).unwrap();
        skill_folder(&env, "arrived");
        let before = rows(&env.store);

        {
            let _armed = crate::core::fail_points::arm("reconcile.row_written");
            reconcile_skills_index_unlocked(&env.store).unwrap_err();
        }
        assert_eq!(rows(&env.store), before);
        assert!(reindex_failed_marker().is_file());
        assert!(!sync_metadata::metadata_exists());

        reconcile_skills_index_unlocked(&env.store).unwrap();
        let names: Vec<String> = rows(&env.store).into_iter().map(|(_, name, _)| name).collect();
        assert_eq!(names.len(), 2);
        assert!(names.contains(&"kept-id".to_string()) && names.contains(&"arrived".to_string()));
        assert!(sync_metadata::has_complete_skill_snapshot());
    }

    /// The backup of a library with no skills holds its schema and presets
    /// but not the empty folder of its skill records, which Git does not
    /// keep. A clone of it is a whole snapshot: the preset arrives, the
    /// folder is made and no failure marker is left (sm-1pg.3 A6).
    #[test]
    fn a_backup_of_no_skills_clones_into_a_new_library() {
        let env = test_env();
        init_backup_repo(&env.store).unwrap();
        env.store
            .insert_scenario(&crate::core::skill_store::ScenarioRecord {
                id: "p1".to_string(),
                name: "Work".to_string(),
                description: None,
                icon: None,
                sort_order: 0,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();
        commit_backup_snapshot(&env.store, "a preset").unwrap();
        let remote = env._tmp.path().join("remote.git");
        git(&env.skills_dir, &["clone", "--bare", ".", remote.to_str().unwrap()]);
        let tracked = std::process::Command::new("git")
            .arg("-C")
            .arg(&remote)
            .args(["ls-tree", "-r", "--name-only", "HEAD"])
            .output()
            .unwrap();
        let tracked = String::from_utf8_lossy(&tracked.stdout).to_string();
        assert!(tracked.contains(".skills-manager/schema.json"), "{tracked}");
        assert!(!tracked.contains(".skills-manager/skills/"), "{tracked}");

        let fresh = env._tmp.path().join("fresh");
        central_repo::set_test_base_dir_override(Some(fresh.clone()));
        std::fs::create_dir_all(central_repo::skills_dir()).unwrap();
        let store = SkillStore::new(&fresh.join("test.db")).unwrap();
        clone_backup(&store, remote.to_str().unwrap(), false).unwrap();

        let presets: Vec<String> =
            store.get_all_scenarios().unwrap().into_iter().map(|p| p.name).collect();
        assert!(presets.contains(&"Work".to_string()), "{presets:?}");
        assert!(skill_names(&store).is_empty());
        assert!(!reindex_failed_marker().exists());
        assert!(sync_metadata::metadata_dir().join("skills").is_dir());
    }

    const CREDENTIAL_PROBE_ENV: &str = "SKILLS_MANAGER_GIT_CMD_CREDENTIAL_PROBE";
    const URL_SECRET: &str = "sm-cli-url-secret-4c1e";

    struct CapturedLogs(std::sync::Mutex<String>);

    impl log::Log for CapturedLogs {
        fn enabled(&self, _: &log::Metadata) -> bool {
            true
        }

        fn log(&self, record: &log::Record) {
            let mut text = self.0.lock().unwrap_or_else(|e| e.into_inner());
            text.push_str(&format!("{}\n", record.args()));
        }

        fn flush(&self) {}
    }

    static LOGS: CapturedLogs = CapturedLogs(std::sync::Mutex::new(String::new()));

    /// A credential typed into the CLI's `git clone` or `git set-remote` URL
    /// goes to the keychain and reaches no `.git/config`, no setting, nothing
    /// the CLI prints and no log line. The probe runs in a child process: it
    /// installs the process's one logger.
    #[test]
    fn a_url_credential_reaches_no_config_output_or_log() {
        let name = concat!(module_path!(), "::url_credential_probe")
            .split_once("::")
            .unwrap()
            .1;
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--ignored", "--nocapture", "--test-threads=1"])
            .env(CREDENTIAL_PROBE_ENV, "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}{stderr}"
        );
        assert!(!stdout.contains(URL_SECRET), "the credential reached stdout");
        assert!(!stderr.contains(URL_SECRET), "the credential reached stderr");
    }

    #[test]
    #[ignore = "run by a_url_credential_reaches_no_config_output_or_log in a child process"]
    fn url_credential_probe() {
        if std::env::var_os(CREDENTIAL_PROBE_ENV).is_none() {
            return;
        }
        log::set_logger(&LOGS).expect("only this test runs in the probe process");
        log::set_max_level(log::LevelFilter::Trace);
        let env = test_env();
        let token_url = format!("https://bot:{URL_SECRET}@127.0.0.1:1/acme/backup.git");
        let clean_url = "https://127.0.0.1:1/acme/backup.git";
        let printed_status = || {
            serde_json::to_string(&git_backup::get_status(&env.skills_dir).unwrap()).unwrap()
        };

        // `git clone`: nothing listens there, so the clone fails, and the
        // credential it stored is taken out again.
        let err = clone_backup(&env.store, &token_url, true).unwrap_err();
        assert!(!format!("{err:#}").contains(URL_SECRET), "{err:#}");
        assert!(!env.skills_dir.join(".git").exists());
        assert!(!printed_status().contains(URL_SECRET));

        // A file:// URI with a user, a query or a fragment is refused before
        // anything is cloned, set or stored (sm-1pg.3 A4).
        let file_urls = [
            format!("file://user:{URL_SECRET}@host/repo.git"),
            format!("file:///repo.git?token={URL_SECRET}"),
            format!("file:///repo.git#{URL_SECRET}"),
        ];
        for url in &file_urls {
            let err = clone_backup(&env.store, url, true).unwrap_err();
            assert!(!format!("{err:#}").contains(URL_SECRET), "{err:#}");
            assert!(!env.skills_dir.join(".git").exists());
        }

        // `git init`, then `git set-remote`: the fetch fails, which
        // set-remote tolerates, and the remote is saved without the secret.
        init_backup_repo(&env.store).unwrap();
        assert_eq!(set_backup_remote(&env.store, &token_url).unwrap(), clean_url);
        assert_eq!(origin_url(&env.skills_dir), clean_url);
        let config = std::fs::read_to_string(env.skills_dir.join(".git/config")).unwrap();
        assert!(!config.contains(URL_SECRET), "{config}");
        assert_eq!(
            env.store.get_setting("git_backup_remote_url").unwrap().as_deref(),
            Some(clean_url)
        );
        assert!(!printed_status().contains(URL_SECRET));

        for url in &file_urls {
            let err = set_backup_remote(&env.store, url).unwrap_err();
            assert!(!format!("{err:#}").contains(URL_SECRET), "{err:#}");
            assert_eq!(origin_url(&env.skills_dir), clean_url);
            let config = std::fs::read_to_string(env.skills_dir.join(".git/config")).unwrap();
            assert!(!config.contains(URL_SECRET), "{config}");
            assert_eq!(
                env.store.get_setting("git_backup_remote_url").unwrap().as_deref(),
                Some(clean_url)
            );
            assert!(!printed_status().contains(URL_SECRET));
        }

        let logs = LOGS.0.lock().unwrap().clone();
        assert_eq!(
            logs.matches("stored credential for 127.0.0.1:1").count(),
            2,
            "both commands store the credential through the keychain: {logs}"
        );
        assert!(
            logs.contains("removed credential for 127.0.0.1:1"),
            "the failed clone kept its credential: {logs}"
        );
        assert!(!logs.contains(URL_SECRET), "a credential reached the logs: {logs}");
    }
}

pub(crate) fn reconcile_skills_index_unlocked(store: &SkillStore) -> anyhow::Result<()> {
    // Neither way below is safe while the old library is being taken in
    // (sm-2eo.7 R9).
    crate::core::reindex_guard::ensure_old_library_in()?;
    sync_metadata::cleanup_temporary_files()?;
    // Any part of a snapshot is read as one: a part alone fails, keeping the
    // rows and leaving the failure marker, rather than having its skills
    // found again under fresh ids (sm-1pg.3 A6).
    if sync_metadata::has_metadata_artifact() {
        if let Err(err) = sync_metadata::ensure_complete_skill_snapshot() {
            let result = Err(err);
            crate::core::reindex_guard::record_reindex_outcome(&result);
            return result;
        }
        return sync_metadata::reindex_from_metadata_unlocked(store);
    }
    let result = reconcile_pre_metadata_library(store);
    if result.is_err() {
        crate::core::reindex_guard::record_reindex_outcome(&result);
    }
    result
}

/// Reconciles a library backed up before metadata existed: rows whose folder
/// is gone go, and each skill folder without a row gets one. Every folder is
/// read and hashed before the first write, and the row writes are one
/// transaction, so a failure leaves the rows as they were (sm-1pg.3 A6).
fn reconcile_pre_metadata_library(store: &SkillStore) -> anyhow::Result<()> {
    let skills_dir = central_repo::skills_dir();
    std::fs::create_dir_all(&skills_dir)?;

    let stale: Vec<String> = store
        .get_all_skills()?
        .into_iter()
        .filter(|skill| !Path::new(&skill.central_path).exists())
        .map(|skill| skill.id)
        .collect();
    let found = unrecorded_skill_folders(store, &skills_dir)?;

    let transaction = crate::core::reindex_guard::ReindexTransaction::begin(store)?;
    for id in &stale {
        store.delete_skill(id)?;
        crate::core::fail_points::hit("reconcile.row_written")?;
    }
    for record in &found {
        store.insert_skill(record)?;
        crate::core::fail_points::hit("reconcile.row_written")?;
    }
    transaction.commit()?;

    sync_metadata::write_all_from_db_unlocked(store)
}

/// A new row for each skill folder in `skills_dir` that has none.
fn unrecorded_skill_folders(
    store: &SkillStore,
    skills_dir: &Path,
) -> anyhow::Result<Vec<crate::core::skill_store::SkillRecord>> {
    let mut found = Vec::new();
    for entry in WalkDir::new(skills_dir)
        .min_depth(1)
        .max_depth(6)
        .into_iter()
        .filter_entry(|e| e.file_name().to_string_lossy() != ".git" && !crate::core::swap_leftovers::is_leftover_name(e.file_name())) // sm-69q.23
        .flatten()
    {
        let path = entry.path().to_path_buf();
        if !entry.file_type().is_dir() || !skill_metadata::is_valid_skill_dir(&path) {
            continue;
        }

        let central_path = path.to_string_lossy().to_string();
        if store.get_skill_by_central_path(&central_path)?.is_some() {
            continue;
        }

        let meta = crate::core::skill_metadata::parse_skill_md(&path);
        let inferred_name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "unknown-skill".to_string());
        let name = meta
            .name
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(inferred_name);
        let now = chrono::Utc::now().timestamp_millis();

        found.push(crate::core::skill_store::SkillRecord {
            id: uuid::Uuid::new_v4().to_string(),
            name,
            description: meta.description,
            source_type: "import".to_string(),
            source_ref: Some(central_path.clone()),
            source_ref_resolved: None,
            source_subpath: None,
            source_branch: None,
            source_revision: None,
            remote_revision: None,
            central_path,
            content_hash: crate::core::content_hash::hash_directory(&path).ok(),
            enabled: true,
            created_at: now,
            updated_at: now,
            status: "ok".to_string(),
            update_status: "local_only".to_string(),
            last_checked_at: Some(now),
            last_check_error: None,
        });
    }
    Ok(found)
}
