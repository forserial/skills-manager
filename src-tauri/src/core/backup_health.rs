//! Push outcomes live in the library's settings, outside the backed-up worktree.
use super::{
    auto_backup::SETTING_LAST_ERROR,
    central_repo,
    git_backup::{self, GitBackupStatus},
    git_fetcher::scp_addresses_shown,
};
use anyhow::{Context, Result};
use chrono::Utc;
use fs2::FileExt;
use regex::Regex;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    path::{Path, PathBuf},
    sync::OnceLock,
    time::Duration,
};

const SETTING: &str = "backup_push_health";

/// `text` with every remote URL in it cut down to what may be kept or shown:
/// no user part (`https://user:token@host/…`, `user@host:path`), query or
/// fragment, any of which can carry a secret or an account name (sm-2eo.6).
/// The value of an `Authorization` header, or of a `Bearer` or `Basic`
/// credential a host or helper repeats, goes too.
///
/// Git's scp-like addresses, at an IPv6 host too, are cut down both before
/// and after the URLs, so that a rewrite of a URL cannot keep one from being
/// recognized.
pub fn sanitize(text: &str) -> String {
    let text = scp_addresses_shown(text);
    let text = urls_shown(&text);
    scp_addresses_shown(&text).into_owned()
}

fn urls_shown(text: &str) -> String {
    static USERINFO: OnceLock<Regex> = OnceLock::new();
    static QUERY: OnceLock<Regex> = OnceLock::new();
    static SCP_USER: OnceLock<Regex> = OnceLock::new();
    static HEADER: OnceLock<Regex> = OnceLock::new();
    static SCHEME: OnceLock<Regex> = OnceLock::new();
    let text = HEADER
        .get_or_init(|| Regex::new(r"(?i)\b((?:proxy-)?authorization\s*:)[^\r\n]*").unwrap())
        .replace_all(text, "${1} ***");
    // A credential, not a word: it has a digit or a base64 or token symbol.
    let text = SCHEME
        .get_or_init(|| Regex::new(r"(?i)\b(bearer|basic)(\s+)([A-Za-z0-9._~+/=\-]{6,})").unwrap())
        .replace_all(&text, |caps: &regex::Captures| {
            let value = &caps[3];
            if value.chars().any(|c| c.is_ascii_digit() || "._~+/=-".contains(c)) {
                format!("{}{}***", &caps[1], &caps[2])
            } else {
                caps[0].to_string()
            }
        });
    let text = USERINFO
        .get_or_init(|| Regex::new(r"([a-zA-Z][a-zA-Z0-9+.\-]*://)[^/\s?#]*@").unwrap())
        .replace_all(&text, "${1}");
    let text = QUERY
        .get_or_init(|| {
            Regex::new(r#"([a-zA-Z][a-zA-Z0-9+.\-]*://[^\s?#'"<>]*)[?#][^\s'"<>]*"#).unwrap()
        })
        .replace_all(&text, "${1}");
    // Git's scp-like form, wherever a word starts.
    SCP_USER
        .get_or_init(|| {
            Regex::new(
                r#"(?m)(^|[\s'"(\[=,])[A-Za-z0-9._~%+\-]+@([A-Za-z0-9](?:[A-Za-z0-9.\-]*[A-Za-z0-9])?:)"#,
            )
            .unwrap()
        })
        .replace_all(&text, "${1}${2}")
        .into_owned()
}

/// A private key for the endpoint git addresses with `url`, so remotes that
/// look alike once shown (two routes on one gateway, two SSH users on one
/// host) keep apart records. It is a hash: the settings never hold the query
/// or user it includes. An http(s) user part is left out of it: that is a
/// credential, not part of the address.
pub(crate) fn endpoint_key(url: &str) -> String {
    let url = url.trim();
    let mut address = super::git_credentials::split_credentials_from_url(url)
        .map_or_else(|| url.to_string(), |(_, clean)| clean);
    let lower = address.to_ascii_lowercase();
    if lower.contains("://") && !lower.starts_with("file://") {
        if let Some(fragment) = address.find('#') {
            address.truncate(fragment);
        }
    }
    format!("{:x}", Sha256::digest(address.as_bytes()))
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
    /// [`endpoint_key`] of the remote; absent in histories kept before it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    endpoint: Option<String>,
    branch: String,
    #[serde(default)]
    snapshot_tags: Option<BTreeMap<String, String>>,
    #[serde(flatten)]
    history: PushHistory,
}

// Standalone repositories do not have manager settings. Never create a
// database as a side effect of asking Git for status.
pub(super) fn connection(dir: &Path, flags: OpenFlags) -> Result<Option<Connection>> {
    let Some(path) = central_repo::backup_settings_path(dir) else {
        return Ok(None);
    };
    if !path.try_exists()? {
        return Ok(None);
    }
    let conn = Connection::open_with_flags(path, flags)?;
    conn.busy_timeout(Duration::from_secs(5))?;
    Ok(Some(conn))
}

pub(super) fn setting(conn: &Connection, key: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row("SELECT value FROM settings WHERE key=?1", [key], |r| {
            r.get(0)
        })
        .optional()?)
}

pub(super) fn save(conn: &Connection, key: &str, value: &str) -> Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO settings (key, value) VALUES (?1, ?2)",
        params![key, value],
    )?;
    Ok(())
}

// Scrub what older versions kept at store startup so status polling never
// needs a writer: the automatic backup's error, the push history's remote and
// error, and the remote of each contact kept. Only the addresses change;
// endpoint keys, times, credential sources and history stay as they were.
pub(super) fn sanitize_legacy_setting(conn: &Connection) -> Result<()> {
    replace_unless_rewritten(conn, SETTING_LAST_ERROR, |raw| Some(sanitize(raw)))?;
    replace_unless_rewritten(conn, SETTING, |raw| {
        scrubbed_records(raw, &["remote", "last_push_error"])
    })?;
    replace_unless_rewritten(conn, super::backup_identity::SETTING, |raw| {
        scrubbed_records(raw, &["remote"])
    })
}

/// Replaces the setting `key` with what `clean` makes of it, unless that is
/// the same or the setting was rewritten after it was read: the comparison
/// keeps a newer write from another process.
fn replace_unless_rewritten(
    conn: &Connection,
    key: &str,
    clean: impl Fn(&str) -> Option<String>,
) -> Result<()> {
    let Some(raw) = setting(conn, key)? else {
        return Ok(());
    };
    if let Some(clean) = clean(&raw).filter(|clean| *clean != raw) {
        conn.execute(
            "UPDATE settings SET value=?1 WHERE key=?2 AND value=?3",
            params![clean, key, raw],
        )?;
    }
    Ok(())
}

/// `raw`, a JSON record or list of records, with the text under each of
/// `keys` sanitized; `None` when nothing in it changes or it cannot be read,
/// as its readers then keep no history from it anyway.
fn scrubbed_records(raw: &str, keys: &[&str]) -> Option<String> {
    let mut value: serde_json::Value = serde_json::from_str(raw).ok()?;
    let records = match &mut value {
        serde_json::Value::Array(records) => records.iter_mut().collect(),
        record => vec![record],
    };
    let mut changed = false;
    for record in records {
        for key in keys {
            if let Some(serde_json::Value::String(text)) = record.get_mut(*key) {
                let clean = sanitize(text);
                changed |= clean != *text;
                *text = clean;
            }
        }
    }
    changed.then(|| value.to_string())
}

/// The history for origin at `url` (its raw URL, empty without one) and
/// `branch`, or a new one.
fn load(raw: Option<&str>, url: &str, branch: &str) -> Result<Stored> {
    let remote = sanitize(url.trim());
    let endpoint = endpoint_key(url);
    if let Some(raw) = raw {
        let mut stored: Stored =
            serde_json::from_str(raw).context("Invalid backup push history")?;
        // Kept before the key existed, it matches by how the remote is shown.
        let same_remote = match &stored.endpoint {
            Some(kept) => *kept == endpoint,
            None => sanitize(&stored.remote) == remote,
        };
        if same_remote && stored.branch == branch {
            stored.remote = remote;
            stored.endpoint = Some(endpoint);
            stored.history.last_push_error =
                stored.history.last_push_error.as_deref().map(sanitize);
            return Ok(stored);
        }
    }
    Ok(Stored {
        remote,
        endpoint: Some(endpoint),
        branch: branch.into(),
        ..Default::default()
    })
}

// Git keeps origin's tracking refs when its URL is replaced. Keep the last
// observed tip separately, including an explicit observation of a missing
// branch. Hash the URL so embedded credentials never enter this cache.
//
// A value reads `<identity> <tip> <witness> <token>`. The witness is origin's
// tracking ref when the tip was observed: the tip stands only while the ref
// is still there. A missing branch stands only while origin has no tracking
// ref for it. The token is new on every write, so no value recurs.
const BRANCH_EVIDENCE: &str = "skillsmanager.backup-branch-evidence";
/// Evidence that matches no remote, so the waiting count is unknown.
const FORGOTTEN_EVIDENCE: &str = "unknown";
/// The witness when origin has no tracking ref for the branch.
const NO_TRACKING: &str = "none";

// Another Git process can hold `.git/config.lock` just as a push or fetch
// observes a new tip. The library settings then keep that observation in place
// of the exact value the file still holds. Any later write to the file gives
// it a new token, which retires the observation for good.
//
// An observation is later than another only if it read the stores after the
// other was written. Two observations that each read the stores before the
// other was written cannot be ordered, so they leave the count unknown. So
// does an observation that neither store takes: a marker file beside
// `.git/config` then invalidates the value the file holds. The marker needs
// neither the config lock nor the settings.
const PENDING_EVIDENCE: &str = "backup_branch_evidence";
/// A marker's file name starts so, and ends with a digest of the value.
const INVALIDATION_MARKER_PREFIX: &str = "skills-manager-backup-invalidated-";

// Observations of origin take turns, across processes, from before one reads
// the tracking ref until its evidence is kept. So an observation is never
// kept after one that asked origin later, even when both find the file and
// the settings as they were. Status reads take no turn.
const OBSERVATION_TURN: &str = "skills-manager-backup-evidence-observe.lock";

#[derive(Serialize, Deserialize)]
struct PendingEvidence {
    /// The `.git/config` value, token included, that refused `evidence`.
    replaces: Option<String>,
    evidence: String,
}

/// The pending row as a writer read it before writing. Each row carries a new
/// token, so a row that still reads the same was not rewritten meanwhile.
enum SeenPending {
    Nothing,
    Row(String),
    Unreadable,
}

impl SeenPending {
    fn read(dir: &Path) -> Self {
        let row = connection(dir, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .and_then(|conn| conn.map_or(Ok(None), |conn| setting(&conn, PENDING_EVIDENCE)));
        match row {
            Ok(None) => Self::Nothing,
            Ok(Some(row)) => Self::Row(row),
            Err(_) => Self::Unreadable,
        }
    }

    /// Whether `row` is the row that was read.
    fn is(&self, row: Option<&str>) -> bool {
        match self {
            Self::Nothing => row.is_none(),
            Self::Row(seen) => row == Some(seen.as_str()),
            Self::Unreadable => false,
        }
    }
}

/// What became of an observation that `.git/config` refused.
enum PendingOutcome {
    Kept,
    /// A later observation, over the file's current value, stands.
    Superseded,
    /// The file's current value cannot be ordered against the observation.
    Unordered(Option<String>),
}

fn evidence_prefix(url: &str, branch: &str) -> String {
    let identity = Sha256::digest(format!("{url}\0{branch}").as_bytes());
    format!("{identity:x} ")
}

fn with_token(evidence: &str) -> String {
    format!("{evidence} {}", uuid::Uuid::new_v4().simple())
}

fn without_token(value: &str) -> &str {
    value
        .rsplit_once(' ')
        .map_or(value, |(evidence, _)| evidence)
}

fn local_config(repo: &git2::Repository) -> Result<git2::Config> {
    Ok(repo.config()?.open_level(git2::ConfigLevel::Local)?)
}

/// Wait for this library's turn to observe origin and keep the evidence. The
/// turn lasts while the returned file is open. Its holder never waits for the
/// repository lock or the store's shared connection, which a waiting setup or
/// push may hold.
fn observation_turn(dir: &Path) -> Result<File> {
    // Beside the settings, like the repository lock: an open file inside the
    // worktree would stop a reclone from renaming it on Windows.
    let path = match central_repo::backup_settings_path(dir) {
        Some(settings) => settings.with_file_name(OBSERVATION_TURN),
        None => git2::Repository::open(dir)?.path().join(OBSERVATION_TURN),
    };
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .context("Could not open the backup observation lock")?;
    file.lock_exclusive()
        .context("Could not wait for another backup observation")?;
    Ok(file)
}

/// Retire the branch evidence before origin's URL changes. Fails when the
/// file cannot take it, so the URL never changes under the old evidence.
pub(super) fn forget_branch_evidence(dir: &Path) -> Result<()> {
    let _turn = observation_turn(dir)?;
    let repo = git2::Repository::open(dir)?;
    let replaced = kept_evidence(&repo);
    let seen = SeenPending::read(dir);
    let forgotten = with_token(FORGOTTEN_EVIDENCE);
    git_backup::run_git(dir, &["config", "--local", BRANCH_EVIDENCE, &forgotten])?;
    settle_written_evidence(dir, &repo, replaced.as_deref(), &seen, &forgotten);
    Ok(())
}

fn kept_evidence(repo: &git2::Repository) -> Option<String> {
    local_config(repo).ok()?.get_string(BRANCH_EVIDENCE).ok()
}

fn origin_tracking_tip(repo: &git2::Repository, branch: &str) -> Option<String> {
    let tracking_ref = format!("refs/remotes/origin/{branch}");
    repo.refname_to_id(&tracking_ref)
        .ok()
        .map(|oid| oid.to_string())
}

/// The tip `value` records for `url` and `branch`, while origin's tracking
/// ref (`tracking`) is still the witness it was observed with.
fn witnessed_tip(value: &str, url: &str, branch: &str, tracking: Option<&str>) -> Option<String> {
    let fields = value.strip_prefix(&evidence_prefix(url, branch))?;
    // Values kept before witnesses have no witness to check against.
    let [tip, witness, _token] = fields.split(' ').collect::<Vec<_>>()[..] else {
        return None;
    };
    // Only a missing tracking ref can witness a missing branch.
    let coherent = tip != "absent" || witness == NO_TRACKING;
    (coherent && witness == tracking.unwrap_or(NO_TRACKING)).then(|| tip.to_owned())
}

/// The tip a status read counts from, read without writing anything: the
/// evidence in `.git/config`, or the pending observation that replaced it.
/// Unknown once the tracking ref has moved on, when the file's value was
/// invalidated, or when the settings cannot tell whether an observation is
/// pending.
fn observed_tip(dir: &Path, repo: &git2::Repository, url: &str, branch: &str) -> Option<String> {
    let kept = kept_evidence(repo);
    if invalidated(repo, kept.as_deref()) {
        return None;
    }
    let value = match pending_evidence(dir).ok()? {
        Some(pending) if pending.replaces == kept => pending.evidence,
        _ => kept?,
    };
    let tracking = origin_tracking_tip(repo, branch);
    witnessed_tip(&value, url, branch, tracking.as_deref())
}

/// The pending observation, if there is one, or an error when the settings
/// cannot be read or hold one that does not parse.
fn pending_evidence(dir: &Path) -> Result<Option<PendingEvidence>> {
    let Some(conn) = connection(dir, OpenFlags::SQLITE_OPEN_READ_ONLY)? else {
        return Ok(None);
    };
    let Some(raw) = setting(&conn, PENDING_EVIDENCE)? else {
        return Ok(None);
    };
    let pending = serde_json::from_str(&raw).context("Invalid pending backup branch evidence")?;
    Ok(Some(pending))
}

/// Whether the pending `row` was kept in place of `value`.
fn row_replaces(row: &str, value: Option<&str>) -> bool {
    serde_json::from_str::<PendingEvidence>(row)
        .is_ok_and(|pending| pending.replaces.as_deref() == value)
}

/// Write `evidence` to `.git/config` under a new token, or keep it pending in
/// the library settings when the file cannot take it, as while another writer
/// holds its lock. Evidence the file already holds gets a new token too, so
/// what an earlier observation kept never stands for this one.
fn record_branch_evidence(dir: &Path, evidence: &str) -> Result<()> {
    let repo = git2::Repository::open(dir)?;
    let mut config = local_config(&repo)?;
    let kept = config.get_string(BRANCH_EVIDENCE).ok();
    let seen = SeenPending::read(dir);
    let value = with_token(evidence);
    if let Err(refused) = config.set_str(BRANCH_EVIDENCE, &value) {
        let pending = PendingEvidence {
            replaces: kept,
            evidence: value,
        };
        return keep_pending_evidence(dir, &pending, &seen).with_context(|| refused.to_string());
    }
    settle_written_evidence(dir, &repo, kept.as_deref(), &seen, &value);
    Ok(())
}

/// Keep `pending` in the library settings, unless either store changed since
/// the writer read them (`seen`). When the settings refuse it too, or the
/// change cannot be ordered against it, invalidate the file's value instead.
fn keep_pending_evidence(dir: &Path, pending: &PendingEvidence, seen: &SeenPending) -> Result<()> {
    let repo = git2::Repository::open(dir)?;
    match save_pending_evidence(dir, pending, seen) {
        Ok(PendingOutcome::Kept | PendingOutcome::Superseded) => Ok(()),
        Ok(PendingOutcome::Unordered(current)) => invalidate(&repo, current.as_deref()),
        Err(refused) => {
            if let Err(error) = invalidate(&repo, kept_evidence(&repo).as_deref()) {
                log::warn!("{error:#}");
            }
            Err(refused)
        }
    }
}

fn save_pending_evidence(
    dir: &Path,
    pending: &PendingEvidence,
    seen: &SeenPending,
) -> Result<PendingOutcome> {
    let mut conn = connection(dir, OpenFlags::SQLITE_OPEN_READ_WRITE)?
        .context("No library settings can keep the branch evidence")?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let row = setting(&tx, PENDING_EVIDENCE)?;
    // Read with the settings locked, so no other observation is kept meanwhile.
    let current = kept_evidence(&git2::Repository::open(dir)?);
    if current == pending.replaces && seen.is(row.as_deref()) {
        save(&tx, PENDING_EVIDENCE, &serde_json::to_string(pending)?)?;
        tx.commit()?;
        return Ok(PendingOutcome::Kept);
    }
    // A row kept over the file's new value was kept by a writer that read the
    // stores after this observation did.
    let superseded = current != pending.replaces
        && row
            .as_deref()
            .is_some_and(|row| row_replaces(row, current.as_deref()));
    Ok(if superseded {
        PendingOutcome::Superseded
    } else {
        PendingOutcome::Unordered(current)
    })
}

/// Tidy up once `written` has replaced `replaced` in `.git/config`, and
/// clear the marker of `replaced`. When the settings cannot be tidied, they
/// may hold a later observation, so neither `written` nor the file's current
/// value stands.
fn settle_written_evidence(
    dir: &Path,
    repo: &git2::Repository,
    replaced: Option<&str>,
    seen: &SeenPending,
    written: &str,
) {
    if let Err(error) = retire_pending_evidence(dir, seen, written) {
        log::warn!("Could not discard pending backup branch evidence: {error:#}");
        let current = git2::Repository::open(dir)
            .ok()
            .and_then(|fresh| kept_evidence(&fresh));
        if let Err(error) = invalidate_both(repo, written, current.as_deref()) {
            log::warn!("{error:#}");
        }
    }
    if let Err(error) = clear_invalidation(repo, replaced) {
        log::warn!("Could not clear invalidated backup branch evidence: {error:#}");
    }
}

/// Delete the pending row that `written` superseded. A row kept over
/// `written`, or over a value written to the file since, is later and stays.
/// The row the writer read (`seen`) is earlier and goes, while the file still
/// holds `written`. Any other row cannot be ordered against either value, so
/// both are invalidated before it goes.
fn retire_pending_evidence(dir: &Path, seen: &SeenPending, written: &str) -> Result<()> {
    let Some(mut conn) = connection(dir, OpenFlags::SQLITE_OPEN_READ_WRITE)? else {
        return Ok(());
    };
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let Some(row) = setting(&tx, PENDING_EVIDENCE)? else {
        return Ok(());
    };
    // Read with the settings locked, so no other observation is kept meanwhile.
    let repo = git2::Repository::open(dir)?;
    let current = kept_evidence(&repo);
    if row_replaces(&row, Some(written)) || row_replaces(&row, current.as_deref()) {
        return Ok(());
    }
    if current.as_deref() != Some(written) || !seen.is(Some(&row)) {
        invalidate_both(&repo, written, current.as_deref())?;
    }
    tx.execute("DELETE FROM settings WHERE key=?1", [PENDING_EVIDENCE])?;
    tx.commit()?;
    Ok(())
}

fn invalidation_marker(repo: &git2::Repository, value: Option<&str>) -> PathBuf {
    let digest = Sha256::digest(value.unwrap_or_default().as_bytes());
    let name = format!("{INVALIDATION_MARKER_PREFIX}{digest:x}");
    repo.path().join(name)
}

/// Whether `value`, as `.git/config` holds it, was invalidated. Only reads.
fn invalidated(repo: &git2::Repository, value: Option<&str>) -> bool {
    // A marker that cannot be ruled out counts.
    !matches!(invalidation_marker(repo, value).try_exists(), Ok(false))
}

fn invalidate(repo: &git2::Repository, value: Option<&str>) -> Result<()> {
    // The marker's presence is the record; its text only helps a reader.
    fs::write(invalidation_marker(repo, value), value.unwrap_or_default())
        .context("Could not invalidate the backup branch evidence")
}

fn invalidate_both(repo: &git2::Repository, written: &str, current: Option<&str>) -> Result<()> {
    invalidate(repo, Some(written))?;
    invalidate(repo, current)
}

/// Remove the marker of `value`, which the file no longer holds.
fn clear_invalidation(repo: &git2::Repository, value: Option<&str>) -> Result<()> {
    match fs::remove_file(invalidation_marker(repo, value)) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}

/// Record what `refs`, as `url` advertised them, show of `branch`, given
/// origin's tracking ref from before they were asked for, in the caller's
/// observation turn. A tip is kept only with the tracking ref at it. A
/// missing branch is kept only with the ref unchanged, then pruned, and the
/// absence confirmed. So no tip is paired with a witness from another
/// moment, and a branch that comes back always moves the witness.
fn cache_advertised_tip(
    dir: &Path,
    url: &str,
    branch: &str,
    refs: &BTreeMap<String, String>,
    tracking_before: Option<&str>,
) -> Result<()> {
    // Only the usual tracking ref witnesses the branch, and only it is pruned.
    if !tracks_branch_as_usual(dir, branch) {
        return record_branch_evidence(dir, FORGOTTEN_EVIDENCE);
    }
    let tracking = origin_tracking_tip(&git2::Repository::open(dir)?, branch);
    let identity = evidence_prefix(url, branch);
    let evidence = match refs.get(&format!("refs/heads/{branch}")) {
        Some(tip) if tracking.as_deref() == Some(tip.as_str()) => {
            format!("{identity}{tip} {tip}")
        }
        None if tracking.as_deref() == tracking_before => {
            if absence_confirmed(dir, url, branch, tracking.as_deref()) {
                format!("{identity}absent {NO_TRACKING}")
            } else {
                FORGOTTEN_EVIDENCE.to_owned()
            }
        }
        _ => FORGOTTEN_EVIDENCE.to_owned(),
    };
    record_branch_evidence(dir, &evidence)
}

/// Whether origin's fetch refspec maps `branch` to its usual tracking ref.
fn tracks_branch_as_usual(dir: &Path, branch: &str) -> bool {
    let Ok(specs) = git_backup::run_git(dir, &["config", "--get-all", "remote.origin.fetch"])
    else {
        return false;
    };
    let spec = specs.trim_start_matches('+');
    spec == "refs/heads/*:refs/remotes/origin/*"
        || spec == format!("refs/heads/{branch}:refs/remotes/origin/{branch}")
}

/// Whether origin is left with no tracking ref for a branch that `url` did
/// not have. A ref still at `stale` is deleted, as `git fetch --prune` would,
/// and `url` is asked again, since a push may have brought the branch back
/// before the ref went. Such a branch gets its tracking ref back.
fn absence_confirmed(dir: &Path, url: &str, branch: &str, stale: Option<&str>) -> bool {
    let Some(stale) = stale else {
        return true;
    };
    // The ref tracks the fetch URL; another push URL says nothing about it.
    if git_backup::raw_remote_url(dir).as_deref() != Some(url) {
        return false;
    }
    let tracking_ref = format!("refs/remotes/origin/{branch}");
    if git_backup::run_git(dir, &["update-ref", "-d", &tracking_ref, stale]).is_err() {
        return false;
    }
    let branch_ref = format!("refs/heads/{branch}");
    let Ok(refs) = advertised_backup_refs(dir, url, &branch_ref) else {
        return false;
    };
    if let Some(tip) = refs.get(&branch_ref) {
        // Only where no other fetch or push has put the ref meanwhile. Git
        // refuses a tip whose commit was never fetched; a fetch restores it.
        let restored = git_backup::run_git(dir, &["update-ref", &tracking_ref, tip, ""]);
        if let Err(error) = restored {
            log::debug!("Tracking ref left for the next fetch: {error:#}");
        }
        return false;
    }
    git2::Repository::open(dir).is_ok_and(|repo| origin_tracking_tip(&repo, branch).is_none())
}

pub(super) fn refresh_branch_evidence(dir: &Path, url: &str, branch: &str) -> Result<()> {
    let _turn = observation_turn(dir)?;
    observe_branch(dir, url, branch)
}

/// Ask `url` for `branch` and keep what it shows, in the caller's turn.
fn observe_branch(dir: &Path, url: &str, branch: &str) -> Result<()> {
    let tracking_before = origin_tracking_tip(&git2::Repository::open(dir)?, branch);
    let refs = advertised_backup_refs(dir, url, &format!("refs/heads/{branch}"))?;
    cache_advertised_tip(dir, url, branch, &refs, tracking_before.as_deref())
}

// A changed tracking ref or push source supersedes the old count even if the
// destination is unavailable by the time we read its advertised tip.
fn refresh_transferred_tip(
    dir: &Path,
    url: &str,
    branch: &str,
    push_source: Option<&str>,
) -> Result<()> {
    let _turn = observation_turn(dir)?;
    let repo = git2::Repository::open(dir)?;
    let tracking = origin_tracking_tip(&repo, branch);
    // Only a value that stands on its own can show that the file is current:
    // a pending observation may be later than the file, and an invalidated
    // value no longer counts.
    let nothing_pending = matches!(pending_evidence(dir), Ok(None));
    let kept =
        kept_evidence(&repo).filter(|value| nothing_pending && !invalidated(&repo, Some(value)));
    let file_tip = kept
        .as_deref()
        .and_then(|value| witnessed_tip(value, url, branch, tracking.as_deref()));
    if let (Some(kept), Some(tip)) = (kept.as_deref(), file_tip) {
        let at_tip = |name: &str| {
            repo.refname_to_id(name)
                .is_ok_and(|oid| oid.to_string() == tip)
        };
        let tracking_ref = format!("refs/remotes/origin/{branch}");
        if at_tip(&tracking_ref) && push_source.map_or(true, at_tip) {
            // The file is current: confirm it.
            return record_branch_evidence(dir, without_token(kept));
        }
    }
    // Retire what either store holds before the destination is asked.
    record_branch_evidence(dir, FORGOTTEN_EVIDENCE)?;
    observe_branch(dir, url, branch)
}

pub(super) fn after_branch_push(dir: &Path, push_url: &str, branch: &str) {
    if git_backup::raw_remote_url(dir).as_deref() != Some(push_url) {
        return;
    }
    let branch_ref = format!("refs/heads/{branch}");
    if let Err(error) = refresh_transferred_tip(dir, push_url, branch, Some(&branch_ref)) {
        log::warn!(
            "Could not record the pushed branch tip: {}",
            sanitize(&format!("{error:#}"))
        );
    }
}

fn pushes_to_fetch_branch(dir: &Path, branch: &str, fetch_url: &str) -> bool {
    git_backup::run_git(dir, &["remote", "get-url", "--push", "--all", "origin"])
        .is_ok_and(|urls| urls == fetch_url)
        && pushes_current_branch_to_origin(dir, branch)
}

pub(super) fn commits_waiting(dir: &Path, branch: &str, fetch_url: &str) -> Option<u32> {
    if !pushes_to_fetch_branch(dir, branch, fetch_url) {
        return None;
    }
    let repo = git2::Repository::open(dir).ok()?;
    let head = repo.head().ok()?;
    if head.name() != Some(&format!("refs/heads/{branch}")) {
        return None;
    }
    let head = head.target()?;
    if !tracks_branch_as_usual(dir, branch) {
        return None;
    }
    let tip = observed_tip(dir, &repo, fetch_url, branch)?;
    let waiting = if tip == "absent" {
        let mut walk = repo.revwalk().ok()?;
        walk.push(head).ok()?;
        walk.try_fold(0usize, |count, oid| oid.map(|_| count + 1))
            .ok()?
    } else {
        let tip = git2::Oid::from_str(&tip).ok()?;
        repo.graph_ahead_behind(head, tip).ok()?.0
    };
    waiting.try_into().ok()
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
    let Some(mut conn) = connection(dir, OpenFlags::SQLITE_OPEN_READ_WRITE)? else {
        return Ok(());
    };
    let remote = git_backup::raw_remote_url(dir).unwrap_or_default();
    let branch = git_backup::current_branch(dir);
    let local_tags = local_snapshot_tags(dir)?;
    if error.is_none() {
        // A successful retry sent all current tags. If a previously failed
        // tag disappeared or moved locally, verify its original remote object.
        let (previous, _) = read(&conn, &remote, &branch)?;
        if previous.snapshot_tags.as_ref().is_some_and(|tags| {
            tags.iter()
                .any(|(name, oid)| local_tags.get(name) != Some(oid))
        }) && !confirmed_at_destination(dir, &branch, &previous).unwrap_or(false)
        {
            anyhow::bail!("Previously failed snapshot tags are unconfirmed at the backup remote");
        }
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let (mut stored, _) = read(&tx, &remote, &branch)?;
    let now = Utc::now().to_rfc3339();
    if let Some(msg) = error {
        stored.history.last_push_error = Some(msg.into());
        stored.history.last_push_failure_at = Some(now);
        stored.history.consecutive_push_failures =
            stored.history.consecutive_push_failures.saturating_add(1);
        let pending = stored.snapshot_tags.get_or_insert_with(BTreeMap::new);
        for (name, oid) in local_tags {
            pending.entry(name).or_insert(oid);
        }
    } else {
        stored.history.last_push_success_at = Some(now);
        stored.clear_failure();
    }
    if error.is_none()
        || setting(&tx, SETTING_LAST_ERROR)?
            .as_deref()
            .is_some_and(looks_like_push_error)
    {
        tx.execute("DELETE FROM settings WHERE key=?1", [SETTING_LAST_ERROR])?;
    }
    save(&tx, SETTING, &serde_json::to_string(&stored)?)?;
    Ok(tx.commit()?)
}

impl Stored {
    fn clear_failure(&mut self) {
        self.snapshot_tags = None;
        self.history.last_push_error = None;
        self.history.consecutive_push_failures = 0;
    }
}

fn local_snapshot_tags(dir: &Path) -> Result<BTreeMap<String, String>> {
    let refs = git_backup::run_git(
        dir,
        &[
            "for-each-ref",
            "--format=%(objectname) %(refname)",
            "refs/tags/sm-v-*",
        ],
    )?;
    Ok(parse_refs(&refs))
}

fn parse_refs(list: &str) -> BTreeMap<String, String> {
    list.lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let oid = fields.next()?;
            Some((fields.next()?.to_owned(), oid.to_owned()))
        })
        .collect()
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

/// The push history for origin at `url` (raw, empty without one) and the
/// automatic round's last error.
fn read(conn: &Connection, url: &str, branch: &str) -> Result<(Stored, Option<String>)> {
    let raw = setting(conn, SETTING)?;
    let mut stored = load(raw.as_deref(), url, branch)?;
    let mut auto_error = setting(conn, SETTING_LAST_ERROR)?
        .filter(|v| !v.trim().is_empty())
        .map(|v| sanitize(&v));
    if raw.is_none()
        && !url.trim().is_empty()
        && auto_error.as_deref().is_some_and(looks_like_push_error)
    {
        stored.history.last_push_error = auto_error.take();
        stored.history.consecutive_push_failures = 1;
    }
    Ok((stored, auto_error))
}

pub(super) fn apply(dir: &Path, status: &mut GitBackupStatus) -> Result<()> {
    let Some(mut conn) = connection(dir, OpenFlags::SQLITE_OPEN_READ_ONLY)? else {
        return Ok(());
    };
    let branch = status.branch.as_deref().unwrap_or_default();
    let url = status
        .remote_url
        .as_ref()
        .and_then(|_| git_backup::raw_remote_url(dir))
        .unwrap_or_default();
    let tx = conn.transaction()?;
    let (stored, auto_error) = read(&tx, &url, branch)?;
    tx.commit()?;
    let failed = stored.history.last_push_error.is_some();
    if failed && matches!(status.upstream_health.as_str(), "healthy" | "no_upstream") {
        status.upstream_health = "push_failed".into();
    }
    status.push_history = stored.history;
    status.last_auto_error = auto_error;
    Ok(())
}

pub(super) fn after_fetch(dir: &Path, branch: &str) -> Result<()> {
    let Some(url) = git_backup::raw_remote_url(dir) else {
        return Ok(());
    };
    let Some(mut conn) = connection(dir, OpenFlags::SQLITE_OPEN_READ_WRITE)? else {
        let _ = refresh_transferred_tip(dir, &url, branch, None);
        return Ok(());
    };
    let tx = conn.transaction()?;
    let (observed, _) = read(&tx, &url, branch)?;
    tx.commit()?;
    if observed.history.last_push_error.is_none() {
        let _ = refresh_transferred_tip(dir, &url, branch, None);
        return Ok(());
    }
    if !confirmed_at_destination(dir, branch, &observed).unwrap_or(false) {
        return Ok(());
    }

    // The network check ran without a SQLite write lock. A concurrent push
    // may have recorded a newer failure while the remote was answering.
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let (mut current, auto_error) = read(&tx, &url, branch)?;
    if current == observed {
        if auto_error.is_none() || auto_error == current.history.last_push_error {
            tx.execute("DELETE FROM settings WHERE key=?1", [SETTING_LAST_ERROR])?;
        }
        current.clear_failure();
        save(&tx, SETTING, &serde_json::to_string(&current)?)?;
    }
    Ok(tx.commit()?)
}

fn confirmed_at_destination(dir: &Path, branch: &str, stored: &Stored) -> Result<bool> {
    let repo = git2::Repository::open(dir)?;
    let head = repo.head()?;
    let branch_ref = format!("refs/heads/{branch}");
    if head.name() != Some(branch_ref.as_str()) {
        return Ok(false);
    }
    let head = head.peel_to_commit()?.id();
    let tags = match &stored.snapshot_tags {
        Some(tags) => tags.clone(),
        None => local_snapshot_tags(dir)?, // Pre-upgrade failures have no saved tag list.
    };
    let urls = git_backup::run_git(dir, &["remote", "get-url", "--push", "--all", "origin"])?;
    let check_origin_branch = pushes_current_branch_to_origin(dir, branch);
    // For triangular workflows or custom refspecs, let git report the
    // actual destination of the branch, independently of origin's tags.
    if !check_origin_branch && !default_push_is_current(dir, branch)? {
        return Ok(false);
    }
    // The tracking ref is read in the turn that keeps what origin shows.
    let _turn = observation_turn(dir)?;
    let tracking_before = origin_tracking_tip(&repo, branch);
    for url in urls.lines() {
        let refs = advertised_backup_refs(dir, url, &branch_ref)?;
        if check_origin_branch {
            let _ = cache_advertised_tip(dir, url, branch, &refs, tracking_before.as_deref());
        }
        if tags.iter().any(|(name, oid)| refs.get(name) != Some(oid)) {
            return Ok(false);
        }
        if check_origin_branch {
            let Some(tip) = refs.get(&branch_ref) else {
                return Ok(false);
            };
            let tip = git2::Oid::from_str(tip)?;
            if head != tip && !repo.graph_descendant_of(tip, head).unwrap_or(false) {
                return Ok(false);
            }
        }
    }
    let current = repo.head()?;
    Ok(!urls.is_empty()
        && current.name() == Some(branch_ref.as_str())
        && current.target() == Some(head))
}

// The libgit2 push uses the named origin. Let system git honor split or
// multiple destinations and any pushInsteadOf rewrites in those setups.
pub(super) fn uses_git2_for_push(dir: &Path, urls: &str) -> bool {
    urls.lines().count() == 1
        && super::git2_engine::applies_to(urls)
        && git_backup::raw_remote_url(dir).as_deref() == Some(urls)
}

pub(super) fn pushes_current_branch_to_origin(dir: &Path, branch: &str) -> bool {
    // A plain push git would refuse goes nowhere, origin included.
    if git_backup::BranchTarget::resolve(dir, branch).is_err() {
        return false;
    }
    // Ask the git executable that performs the push, including its conditional
    // includes and environment config. A custom or ambiguous mapping needs a
    // push report. The usual clone's fetch setting is present even before the
    // first push has established branch tracking.
    let keys = format!(
        r"^(remote\.origin\.(fetch|push|mirror)|remote\.pushdefault|push\.(default|followtags)|branch\.{}\.(remote|pushremote|merge))$",
        regex::escape(branch)
    );
    let Ok(settings) = git_backup::run_git(dir, &["config", "--null", "--get-regexp", &keys])
    else {
        return false;
    };
    let branch_ref = format!("refs/heads/{branch}");
    settings.split_terminator('\0').all(|entry| {
        let (key, value) = entry.split_once('\n').unwrap_or((entry, "true"));
        match key {
            "remote.origin.fetch" => true,
            "remote.origin.push" => false,
            "push.default" => matches!(value, "simple" | "current" | "upstream"),
            "remote.origin.mirror" | "push.followtags" => matches!(
                value.to_ascii_lowercase().as_str(),
                "false" | "no" | "off" | "0"
            ),
            _ if key.ends_with(".merge") => value == branch_ref,
            _ => value == "origin",
        }
    })
}

/// Whether every push URL of the branch's push remote already holds what a
/// backup push would send there. Each is asked on its own, through an
/// endpoint bound to it, with a dry run that only reads its refs: the same
/// credentials as a push, recorded as a contact with that endpoint. Never
/// when a plain push would be refused: nothing is asked then.
pub(super) fn default_push_is_current(dir: &Path, branch: &str) -> Result<bool> {
    let Ok(target) = git_backup::BranchTarget::resolve(dir, branch) else {
        return Ok(false);
    };
    let (options, refspecs) = target.push_args();
    let urls = git_backup::push_urls(dir, &target.remote)?;
    let endpoints = urls
        .iter()
        .map(|url| git_backup::Endpoint::bind(dir, &target.remote, url))
        .collect::<Result<Vec<_>>>()?;
    for (url, endpoint) in urls.iter().zip(&endpoints) {
        let mut args = vec!["push", "--dry-run", "--porcelain", "--no-verify"];
        args.extend(options.iter().map(String::as_str));
        args.push(endpoint.name());
        args.extend(refspecs.iter().map(String::as_str));
        let output = super::backup_identity::contact(Some(dir), url, |env| {
            git_backup::run_git_env(dir, &args, &endpoint.env(env))
        })?;
        // A dry run can exit successfully while reporting refs it would update.
        let current = push_included_branch(&output, branch)
            && output
                .lines()
                .all(|line| !line.contains('\t') || line.starts_with("=\t"));
        if !current {
            return Ok(false);
        }
    }
    Ok(!urls.is_empty())
}

pub(super) fn push_included_branch(output: &str, branch: &str) -> bool {
    let branch_ref = format!("refs/heads/{branch}");
    let mut destinations = 0;
    let mut branch_seen = None;
    for line in output.lines() {
        if line.starts_with("To ") {
            if branch_seen.is_some() {
                return false;
            }
            branch_seen = Some(false);
        } else if line == "Done" {
            if branch_seen.take() != Some(true) {
                return false;
            }
            destinations += 1;
        } else if let Some((flag, row)) = line.split_once('\t') {
            let Some(seen) = branch_seen.as_mut() else {
                return false;
            };
            if !matches!(flag, "=" | " " | "*" | "+" | "-") {
                return false;
            }
            let Some((src, dst)) = row
                .split_once('\t')
                .and_then(|(refs, _)| refs.split_once(':'))
            else {
                return false;
            };
            *seen |= (src == branch_ref || src == "HEAD" && branch != "HEAD")
                && dst.starts_with("refs/heads/");
        }
    }
    destinations > 0 && branch_seen.is_none()
}

/// The branches a push receipt shows `branch` reaching, accepted or already
/// there.
pub(super) fn branch_destinations(output: &str, branch: &str) -> Vec<String> {
    let branch_ref = format!("refs/heads/{branch}");
    output
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .filter(|(flag, _)| matches!(*flag, "=" | " " | "*" | "+"))
        .filter_map(|(_, row)| row.split_once('\t')?.0.split_once(':'))
        .filter(|(src, dst)| {
            (*src == branch_ref || *src == "HEAD") && dst.starts_with("refs/heads/")
        })
        .map(|(_, dst)| dst.to_string())
        .collect()
}

fn advertised_backup_refs(
    dir: &Path,
    url: &str,
    branch_ref: &str,
) -> Result<BTreeMap<String, String>> {
    if super::git2_engine::applies_to(url) {
        return Ok(super::git2_engine::ls_remote_oids(Some(dir), url)?
            .into_iter()
            .collect());
    }
    // Addressed through a remote bound to `url`, so git asks exactly the
    // endpoint the record and the credential are for.
    let endpoint = git_backup::Endpoint::bind(dir, "origin", url)?;
    let refs = super::backup_identity::contact(Some(dir), url, |env| {
        git_backup::run_git_env(
            dir,
            &[
                "ls-remote",
                "--refs",
                endpoint.name(),
                branch_ref,
                "refs/tags/sm-v-*",
            ],
            &endpoint.env(env),
        )
    })?;
    Ok(parse_refs(&refs))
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
        drop(store);
        let store = SkillStore::new(&central_repo::db_path()).unwrap();
        let status = git_backup::get_status(&dir).unwrap();
        assert_eq!(status.upstream_health, "push_failed");
        assert_eq!(status.ahead, 0, "legacy count still requires an upstream");
        assert_eq!(status.commits_waiting, Some(1));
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
