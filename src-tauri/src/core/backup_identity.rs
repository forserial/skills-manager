//! Which credential answered each contact with a backup remote (sm-2eo.6).
//!
//! A remote can be reached with the token stored in this app, a system
//! credential helper, an SSH key, or nothing, and a host answers "repository
//! not found" to an account that has no access. So a failure only makes sense
//! next to the source that was used. Each contact is recorded per remote in
//! the library's settings beside the push history: no migration, and nothing
//! inside the backed-up `skills/` worktree. Only the source kind, a time, the
//! outcome, the URL as it may be shown and a hash that tells endpoints apart
//! are kept, never a secret, a username or a URL's user part.
//!
//! A source is recorded only when it was seen answering. Over HTTP that is
//! git's own credential protocol: the app's askpass script was asked for the
//! stored token, or git reported a credential's outcome to the helpers after
//! one of them (or an askpass program set up for git) answered, or git sent
//! an `Authorization` header after a helper before the trace answered, which
//! is how a host that answers "not found" to an account is seen. Git's curl
//! trace, which shows that header, goes to git's stderr and is read and
//! removed in memory. For SSH, OpenSSH's debug log, read the same way, must
//! show a key accepted. Anything else, from a name lookup that failed to a
//! header the user configured, records `none`. Nothing a request carries is
//! written to disk to find this out.

use super::{
    backup_health, central_repo,
    git_backup::{self, GitBackupStatus},
    git_command::git_command,
    git_credentials,
};
use anyhow::Result;
use chrono::{DateTime, Utc};
use regex::Regex;
use rusqlite::{Connection, OpenFlags, TransactionBehavior};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

pub(super) const SETTING: &str = "backup_remote_contacts";
/// A replaced backup remote ages out of the record instead of piling up.
const MAX_BACKUP_REMOTES: usize = 16;
/// Skill sources are capped apart, so they never push out the backup remote.
const MAX_SOURCE_REMOTES: usize = 64;

/// Appended after every configured credential helper. Git asks helpers in
/// order until one answers, so this one hears `get` only when none did, and
/// git then tells every helper whether the credential worked (`store`) or was
/// refused (`erase`). It notes only the operation, and drains what git writes
/// to it, which can hold the credential, unread.
const TRACE_HELPER: &str = "!f() { while read -r line; do :; done; \
[ -z \"$SKILLS_MANAGER_CREDENTIAL_TRACE\" ] || \
printf 'helper-%s\\n' \"$1\" >> \"$SKILLS_MANAGER_CREDENTIAL_TRACE\"; }; f";

const NOT_FOUND_HINT: &str = "Hosts also answer \"repository not found\" when the account \
that signed in has no access to the repository.";

/// Git's messages are matched in English, whatever the user's locale.
const LOCALE: [(&str, &str); 2] = [("LC_ALL", "C"), ("LANGUAGE", "C")];

/// The SSH command git gets when the user has not chosen one: OpenSSH with
/// its debug log on stderr, where the git runner reads whether a key was
/// accepted and removes the log before any message is formed.
pub(crate) const SSH_TRACE_COMMAND: &str = "ssh -v";
/// The word the git runner notes when OpenSSH accepted a key.
const SSH_KEY_ACCEPTED: &str = "ssh-key-accepted";

/// Where an HTTP command's curl trace goes: git's stderr (file descriptor
/// 2), which the git runner reads in memory, never a file. Headers only,
/// their credentials redacted, the trace prefix kept so each line is known.
const CURL_TRACE: [(&str, &str); 4] = [
    ("GIT_TRACE_CURL", "2"),
    ("GIT_TRACE_CURL_NO_DATA", "1"),
    ("GIT_TRACE_REDACT", "1"),
    ("GIT_TRACE_BARE", "0"),
];
/// The word the git runner notes when git sent an `Authorization` header.
const AUTHORIZATION_SENT: &str = "authorization-sent";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CredentialSource {
    /// The token the owner gave this app, from its keychain entry.
    StoredToken,
    /// Credentials from outside the app: a git credential helper, an askpass
    /// program set up for git, or the system sign-in libgit2 can use.
    CredentialHelper,
    /// An SSH key, from the agent or the user's SSH configuration.
    SshAgent,
    /// Nothing was seen answering: the remote did not ask, no source had an
    /// answer, the contact failed before credentials came into it, or the
    /// URL itself carried a password.
    #[default]
    None,
}

impl CredentialSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::StoredToken => "stored_token",
            Self::CredentialHelper => "credential_helper",
            Self::SshAgent => "ssh_agent",
            Self::None => "none",
        }
    }

    fn description(self) -> &'static str {
        match self {
            Self::StoredToken => "the token stored in Skills Manager",
            Self::CredentialHelper => "the system git credential helper",
            Self::SshAgent => "an SSH key",
            Self::None => "none seen answering",
        }
    }
}

/// The last contact with one remote.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RemoteContact {
    /// The remote's URL without a user part, query or fragment.
    pub remote: String,
    pub credential_source: CredentialSource,
    /// When the contact ended (RFC 3339).
    pub at: String,
    pub succeeded: bool,
}

/// What a contact was for: the library's backup or one of its skill sources.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Scope {
    #[default]
    Backup,
    Source,
}

impl Scope {
    fn is_backup(&self) -> bool {
        *self == Self::Backup
    }
}

/// A contact as the settings keep it.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Kept {
    #[serde(flatten)]
    contact: RemoteContact,
    /// [`backup_health::endpoint_key`] of the URL contacted, which tells
    /// apart remotes that look alike once shown. Absent in older records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Scope::is_backup")]
    scope: Scope,
}

impl Kept {
    /// Whether this record is for the endpoint `endpoint`, shown as `remote`.
    /// An older record without a key matches by how it is shown.
    fn is_for(&self, scope: Scope, endpoint: &str, remote: &str) -> bool {
        match &self.endpoint {
            Some(kept) => self.scope == scope && kept == endpoint,
            None => scope == Scope::Backup && self.contact.remote == remote,
        }
    }

    /// When the contact ended; `None`, which sorts first, when that cannot
    /// be read.
    fn ended(&self) -> Option<DateTime<Utc>> {
        DateTime::parse_from_rfc3339(&self.contact.at)
            .ok()
            .map(|at| at.with_timezone(&Utc))
    }
}

/// Of `kept`, newest kept first, the contact that ended last; on a tie, the
/// one kept last. A record arriving late from a delayed writer never stands
/// for a contact that ended after it.
fn latest(kept: impl DoubleEndedIterator<Item = Kept>) -> Option<Kept> {
    kept.rev().max_by_key(Kept::ended)
}

/// What a libgit2 credentials callback offered, read after the operation.
#[derive(Clone, Default)]
pub struct CredentialObserver(Arc<Mutex<Offered>>);

#[derive(Default)]
struct Offered {
    source: CredentialSource,
    secrets: Vec<String>,
}

impl CredentialObserver {
    pub fn offered(&self, source: CredentialSource) {
        self.lock().source = source;
    }

    /// Note a secret value just offered, so no error text can carry it.
    pub fn offered_secret(&self, secret: &str) {
        if !secret.is_empty() {
            self.lock().secrets.push(secret.to_string());
        }
    }

    pub fn source(&self) -> CredentialSource {
        self.lock().source
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Offered> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Run one read-only system git network command against `url` and record
/// which credential source answered it.
///
/// `url` must be the endpoint the command talks to. `settings` is the
/// library's skills directory, whose settings get the record; `None` only
/// explains a failure. `run` receives the environment to give git. It runs a
/// second time only when the host refuses the stored token, with the user's
/// own helpers, the order libgit2 uses. A command that can change refs goes
/// through [`contact_push`] instead.
pub(crate) fn contact<T>(
    settings: Option<&Path>,
    url: &str,
    run: impl Fn(&[(String, String)]) -> Result<T>,
) -> Result<T> {
    let attempt = match Transport::of(url) {
        Transport::Http => with_helper_fallback(|offer| traced(settings, url, offer, &run)),
        Transport::Ssh => ssh_contact(settings, &run),
        Transport::Local => Attempt::new(CredentialSource::None, run(&locale_env())),
    };
    record(settings, url, Scope::Backup, attempt)
}

/// [`contact`] for a push, which is never sent twice: refs may have changed
/// whatever the reply. With a stored token for the host, `check` (the same
/// push as a dry run, which only reads the host's refs) runs first, and the
/// user's helpers take over if the host refuses the token there. `run` then
/// sends the push once, with the source that got in.
pub(crate) fn contact_push<T>(
    settings: Option<&Path>,
    url: &str,
    check: impl Fn(&[(String, String)]) -> Result<()>,
    run: impl Fn(&[(String, String)]) -> Result<T>,
) -> Result<T> {
    let attempt = match Transport::of(url) {
        Transport::Http => checked_push(
            git_credentials::has_stored_credential(url),
            |offer| traced(settings, url, offer, &check),
            |offer| traced(settings, url, offer, &run),
        ),
        Transport::Ssh => ssh_contact(settings, &run),
        Transport::Local => Attempt::new(CredentialSource::None, run(&locale_env())),
    };
    record(settings, url, Scope::Backup, attempt)
}

/// [`contact`] for libgit2. `run` is told whether to offer the stored token
/// and returns what its credentials callback offered with the outcome.
pub(crate) fn contact_git2<T>(
    settings: Option<&Path>,
    url: &str,
    run: impl Fn(bool) -> (CredentialObserver, Result<T>),
) -> Result<T> {
    let attempt = with_helper_fallback(|offer| observed(run(offer)));
    record(settings, url, Scope::Backup, attempt)
}

/// [`contact_push`] for libgit2: `check` connects for a push without sending
/// anything.
pub(crate) fn contact_push_git2<T>(
    settings: Option<&Path>,
    url: &str,
    check: impl Fn(bool) -> (CredentialObserver, Result<()>),
    run: impl Fn(bool) -> (CredentialObserver, Result<T>),
) -> Result<T> {
    let attempt = checked_push(
        git_credentials::has_stored_credential(url),
        |offer| observed(check(offer)),
        |offer| observed(run(offer)),
    );
    record(settings, url, Scope::Backup, attempt)
}

/// Record a finished contact with `url` and explain a "repository not found".
#[cfg(test)]
fn finish<T>(
    settings: Option<&Path>,
    url: &str,
    source: CredentialSource,
    result: Result<T>,
) -> Result<T> {
    record(settings, url, Scope::Backup, Attempt::new(source, result))
}

/// Record the end of a libgit2 contact with a skill source in the library's
/// settings, beside the backup remote's, so every remote contact can be
/// reviewed. They are capped apart and never count as the backup's own.
///
/// Both records keep the time the contact ended, taken once: a wait for the
/// first never dates the second after a later contact (sm-2eo.7).
pub(crate) fn note_source_contact(url: &str, observer: &CredentialObserver, succeeded: bool) {
    let ended_at = Utc::now();
    let source = observer.source();
    if succeeded {
        // sm-2eo.7
        super::remote_contacts::note_source_success_at(url, Some(source), ended_at);
    }
    let Some(dir) = source_contacts_library() else {
        return;
    };
    if let Err(error) = persist_at(&dir, url, Scope::Source, source, succeeded, ended_at) {
        log::warn!(
            "Could not record which credential reached a skill source: {}",
            backup_health::sanitize(&format!("{error:#}"))
        );
    }
}

/// The library whose settings get a skill source's contact. Tests record
/// only into a library they set up, never the developer's own.
fn source_contacts_library() -> Option<PathBuf> {
    #[cfg(test)]
    if !central_repo::base_dir_override_active() {
        return None;
    }
    Some(central_repo::skills_dir())
}

/// Every recorded remote contact for the library at `skills_dir`, newest
/// first: the backup remote's and its skill sources'.
pub fn remote_contacts(skills_dir: &Path) -> Result<Vec<RemoteContact>> {
    match backup_health::connection(skills_dir, OpenFlags::SQLITE_OPEN_READ_ONLY)? {
        Some(conn) => Ok(stored(&conn)?.into_iter().map(|kept| kept.contact).collect()),
        None => Ok(Vec::new()),
    }
}

/// The contact these records keep with `url` in `scope`, if it succeeded:
/// libgit2's contacts were kept here before `remote_contacts` kept successes
/// apart (sm-2eo.7). Only the newest contact per endpoint is kept, so a
/// failure since hides it. A record that cannot be read has none.
pub(crate) fn last_success(
    skills_dir: &Path,
    scope: super::remote_contacts::ContactScope,
    url: &str,
) -> Option<RemoteContact> {
    let conn = backup_health::connection(skills_dir, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()??;
    let scope = match scope {
        super::remote_contacts::ContactScope::Backup => Scope::Backup,
        super::remote_contacts::ContactScope::Source => Scope::Source,
    };
    let endpoint = backup_health::endpoint_key(url);
    let remote = backup_health::sanitize(url.trim());
    let kept = stored(&conn).ok()?.into_iter();
    latest(kept.filter(|kept| kept.is_for(scope, &endpoint, &remote)))
        .map(|kept| kept.contact)
        .filter(|contact| contact.succeeded)
}

/// Fill in the last contact with origin, through its fetch or any push URL.
pub(super) fn apply(dir: &Path, status: &mut GitBackupStatus) -> Result<()> {
    let Some(fetch_url) = git_backup::raw_remote_url(dir) else {
        return Ok(());
    };
    let Some(conn) = backup_health::connection(dir, OpenFlags::SQLITE_OPEN_READ_ONLY)? else {
        return Ok(());
    };
    let mut urls = vec![fetch_url];
    if let Ok(push_urls) =
        git_backup::run_git(dir, &["remote", "get-url", "--push", "--all", "origin"])
    {
        urls.extend(push_urls.lines().map(str::to_string));
    }
    let endpoints: Vec<(String, String)> = urls
        .iter()
        .map(|url| (backup_health::endpoint_key(url), backup_health::sanitize(url.trim())))
        .collect();
    let kept = stored(&conn)?.into_iter().filter(|kept| {
        endpoints
            .iter()
            .any(|(endpoint, remote)| kept.is_for(Scope::Backup, endpoint, remote))
    });
    status.last_remote_contact = latest(kept).map(|kept| kept.contact);
    Ok(())
}

#[cfg(test)]
fn explain_not_found(error: anyhow::Error, source: CredentialSource) -> anyhow::Error {
    let not_found = is_repository_not_found(&format!("{error:#}"));
    explain(error, &[source], not_found)
}

/// `error`, a "repository not found" when `not_found`, with the hint about
/// access, naming each source used.
fn explain(error: anyhow::Error, used: &[CredentialSource], not_found: bool) -> anyhow::Error {
    let message = format!("{error:#}");
    if !not_found || message.contains(NOT_FOUND_HINT) {
        return error;
    }
    let used = used
        .iter()
        .map(|source| source.description())
        .collect::<Vec<_>>()
        .join(", then ");
    anyhow::anyhow!("{message}\n{NOT_FOUND_HINT} Credential used: {used}.")
}

fn is_repository_not_found(message: &str) -> bool {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN
        .get_or_init(|| {
            Regex::new(
                r"(?i)\brepository\b[^\n]*?\bnot found|requested url returned error: 404|status code: 404|could not be found or you don't have permission",
            )
            .unwrap()
        })
        .is_match(message)
}

/// The host turned the credential away: refused it, forbade the request, or
/// answered as if the repository did not exist.
fn is_host_refusal(message: &str) -> bool {
    static FORBIDDEN: OnceLock<Regex> = OnceLock::new();
    message.contains("Authentication failed")
        || is_repository_not_found(message)
        || FORBIDDEN
            .get_or_init(|| {
                Regex::new(r"(?i)requested url returned error: 403|status code: 403").unwrap()
            })
            .is_match(message)
}

/// The message reports a ref the remote updated or rejected. A read-only
/// command never says this; it guards the retry should a push come by.
fn reached_ref_updates(message: &str) -> bool {
    message.lines().any(|line| {
        let line = line.trim_start();
        line.starts_with("!\t")
            || line.starts_with("To ")
            || line.contains("[remote rejected]")
            || line.contains("[rejected]")
            || line.contains("failed to push some refs")
    })
}

enum Transport {
    Http,
    Ssh,
    Local,
}

impl Transport {
    fn of(url: &str) -> Self {
        let lower = url.trim().to_ascii_lowercase();
        if lower.starts_with("https://") || lower.starts_with("http://") {
            return Self::Http;
        }
        if ["ssh://", "git+ssh://", "ssh+git://"]
            .iter()
            .any(|scheme| lower.starts_with(scheme))
        {
            return Self::Ssh;
        }
        // Git's scp-like `[user@]host:path`: a colon before any slash, and
        // not a Windows drive letter.
        let scp_host = (!lower.contains("://"))
            .then(|| lower.split_once(':'))
            .flatten()
            .map(|(host, _)| host);
        match scp_host {
            Some(host) if host.len() > 1 && !host.contains(['/', '\\']) => Self::Ssh,
            _ => Self::Local,
        }
    }
}

struct Attempt<T> {
    /// The source seen answering last.
    source: CredentialSource,
    result: Result<T>,
    /// Every source seen answering, in order, to name in an explanation.
    used: Vec<CredentialSource>,
    /// Secret values offered, kept out of the error.
    secrets: Vec<String>,
    /// The source a check before a push got in with, and when: a successful
    /// contact even if the push itself is then refused (sm-2eo.7).
    checked_in: Option<(CredentialSource, DateTime<Utc>)>,
    /// When the operation ended: an attempt is made once its result is in.
    ended_at: DateTime<Utc>,
}

impl<T> Attempt<T> {
    fn new(source: CredentialSource, result: Result<T>) -> Self {
        Self {
            source,
            result,
            used: vec![source],
            secrets: Vec::new(),
            checked_in: None,
            ended_at: Utc::now(),
        }
    }

    /// This push, made after `check` got in, if it did.
    fn checked_by(mut self, check: &Attempt<()>) -> Self {
        self.checked_in = check
            .result
            .is_ok()
            .then_some((check.source, check.ended_at));
        self
    }

    /// The host refused the stored token before any ref could change.
    fn stored_token_turned_away(&self) -> bool {
        self.source == CredentialSource::StoredToken
            && self.result.as_ref().is_err_and(|error| {
                let message = format!("{error:#}");
                is_host_refusal(&message) && !reached_ref_updates(&message)
            })
    }

    /// Whether a source of the user's own got in, or answered at least.
    fn helper_answered(&self) -> bool {
        self.result.is_ok() || self.source == CredentialSource::CredentialHelper
    }

    /// This attempt, made after `earlier` was turned away.
    fn after<U>(mut self, earlier: Attempt<U>) -> Self {
        let mut used = earlier.used;
        used.push(self.source);
        self.used = used;
        self.secrets.extend(earlier.secrets);
        self
    }
}

impl Attempt<()> {
    /// A failed check as the failure of the operation it stood in for.
    fn into_failure<T>(self) -> Attempt<T> {
        Attempt {
            source: self.source,
            result: self
                .result
                .and_then(|()| Err(anyhow::anyhow!("the remote check passed"))),
            used: self.used,
            secrets: self.secrets,
            checked_in: None,
            ended_at: self.ended_at,
        }
    }
}

/// `run(true)`, offering the stored token, and once more with the user's
/// own sources only if the host refused it and one of them answers then.
fn with_helper_fallback<T>(run: impl Fn(bool) -> Attempt<T>) -> Attempt<T> {
    let stored_first = run(true);
    if !stored_first.stored_token_turned_away() {
        return stored_first;
    }
    let helpers = run(false);
    // A retry that failed before any helper answered says nothing about the
    // account: the refused token stays the failure to report.
    if helpers.helper_answered() {
        helpers.after(stored_first)
    } else {
        stored_first
    }
}

/// A push sent once, by the source a read-only `check` saw get in.
fn checked_push<T>(
    has_stored: bool,
    check: impl Fn(bool) -> Attempt<()>,
    run: impl Fn(bool) -> Attempt<T>,
) -> Attempt<T> {
    if !has_stored {
        return run(true);
    }
    let stored_check = check(true);
    if !stored_check.stored_token_turned_away() {
        return run(true).checked_by(&stored_check);
    }
    let helper_check = check(false);
    if helper_check.result.is_ok() {
        return run(false).checked_by(&helper_check).after(stored_check);
    }
    // Nothing got in, so nothing is sent: the checks' failure is the push's.
    if helper_check.helper_answered() {
        helper_check.after(stored_check).into_failure()
    } else {
        stored_check.into_failure()
    }
}

/// What a libgit2 callback offered, as an attempt.
fn observed<T>((observer, result): (CredentialObserver, Result<T>)) -> Attempt<T> {
    let offered = observer.lock();
    let mut attempt = Attempt::new(offered.source, result);
    attempt.secrets = offered.secrets.clone();
    attempt
}

/// Persist the outcome, then return it without any offered secret and with a
/// "repository not found" explained.
fn record<T>(settings: Option<&Path>, url: &str, scope: Scope, attempt: Attempt<T>) -> Result<T> {
    let Attempt {
        source,
        result,
        used,
        mut secrets,
        checked_in,
        ended_at,
    } = attempt;
    if let Some((cred, _)) = git_credentials::split_credentials_from_url(url) {
        secrets.extend(git_credentials::credential_secrets(&cred.username, &cred.password));
    }
    let from_http = matches!(Transport::of(url), Transport::Http);
    let result = result.map_err(|error| {
        // Read before the host's own words go, which may be what says so.
        let not_found = is_repository_not_found(&format!("{error:#}"));
        explain(scrub(error, &secrets, from_http), &used, not_found)
    });
    if let Some(dir) = settings {
        if let Err(error) = persist_at(dir, url, scope, source, result.is_ok(), ended_at) {
            log::warn!(
                "Could not record which credential reached the backup remote: {}",
                backup_health::sanitize(&format!("{error:#}"))
            );
        }
        // sm-2eo.7: the last successful contact, a push's check included,
        // as of when the check got in.
        let answered = if result.is_ok() {
            Some((source, ended_at))
        } else {
            checked_in
        };
        if let Some((answered, at)) = answered.filter(|_| scope.is_backup()) {
            super::remote_contacts::note_backup_success_at(dir, url, answered, at);
        }
    }
    result
}

/// A successful backup contact through `source` that ended `at`, recorded as
/// every attempt is: for tests that deliver attempts in another order than
/// they ended, as a delayed writer can.
#[cfg(test)]
pub(crate) fn record_backup_contact_at(
    skills_dir: &Path,
    url: &str,
    source: CredentialSource,
    at: DateTime<Utc>,
) {
    let attempt = Attempt {
        ended_at: at,
        ..Attempt::new(source, Ok(()))
    };
    let _ = record(Some(skills_dir), url, Scope::Backup, attempt);
}

/// `error` without any offered secret, URL user part, query or header value,
/// and, from an HTTP host, without the host's own words.
fn scrub(error: anyhow::Error, secrets: &[String], from_http: bool) -> anyhow::Error {
    let message = format!("{error:#}");
    let mut scrubbed = git_credentials::scrub_secrets(&message, secrets);
    if from_http {
        scrubbed = without_host_text(&scrubbed);
    }
    let scrubbed = backup_health::sanitize(&scrubbed);
    if scrubbed == message {
        error
    } else {
        anyhow::anyhow!(scrubbed)
    }
}

/// Shown where an HTTP host's own words were.
const HOST_TEXT_WITHHELD: &str = "[message from the host withheld]";

/// Why git's receive-pack, or a host's hook, refuses a ref. Any other reason
/// is the host's own words.
const KNOWN_REFUSALS: [&str; 22] = [
    "pre-receive hook declined",
    "hook declined",
    "protected branch hook declined",
    "deny updating a hidden ref",
    "shallow update not allowed",
    "deletion prohibited",
    "deletion of the current branch prohibited",
    "branch is currently checked out",
    "failed to update ref",
    "failed to delete",
    "failed to lock",
    "cannot lock ref",
    "missing necessary objects",
    "unpacker error",
    "n/a (unpacker error)",
    "non-fast-forward",
    "denying non-fast-forward",
    "bad ref",
    "funny refname",
    "invalid new value provided",
    "atomic push failure",
    "atomic transaction failed",
];

/// Why a host's unpacking failed, in git's own words.
const KNOWN_UNPACK_FAILURES: [&str; 2] =
    ["unpack-objects abnormal exit", "index-pack abnormal exit"];

/// `message` without what an HTTP host wrote into it: the lines git starts
/// with `remote:` (an error page's text, and what the host says during a
/// push), a protocol error's text, a refused ref's or unpacking's reason
/// unless git's own, and a reply git could not read. A credential a helper
/// gave git is never known to the app, so a host that repeats it there could
/// not be scrubbed otherwise. A "repository not found" stays, in git's words:
/// it explains the failure. Git's own lines (`fatal:`, the HTTP status, the
/// refs a push reached) are kept whole.
fn without_host_text(message: &str) -> String {
    let summary = |text: &str| {
        if is_repository_not_found(text) {
            "Repository not found."
        } else {
            HOST_TEXT_WITHHELD
        }
    };
    let mut kept: Vec<String> = Vec::new();
    for line in message.lines() {
        let text = line.trim_start();
        let withheld = if text.starts_with("remote:") {
            Some(format!("remote: {}", summary(text)))
        } else if let Some(at) = line.find("remote error:") {
            let end = at + "remote error:".len();
            Some(format!("{} {}", &line[..end], summary(&line[end..])))
        } else if let Some(at) = line.find("[remote rejected]") {
            // Refnames hold no spaces: the reason starts at the first " (".
            line[at..]
                .find(" (")
                .map(|open| at + open)
                .and_then(|open| {
                    let reason = line[open + 2..]
                        .strip_suffix(')')
                        .unwrap_or(&line[open + 2..]);
                    (!KNOWN_REFUSALS.contains(&reason))
                        .then(|| format!("{} (reason withheld)", &line[..open]))
                })
        } else if let Some(reason) = text.strip_prefix("error: remote unpack failed:") {
            (!KNOWN_UNPACK_FAILURES.contains(&reason.trim()))
                .then(|| format!("error: remote unpack failed: {HOST_TEXT_WITHHELD}"))
        } else if let Some(at) = line.find("invalid server response; got") {
            let end = at + "invalid server response; got".len();
            Some(format!("{} {HOST_TEXT_WITHHELD}", &line[..end]))
        } else {
            None
        };
        match withheld {
            // One note stands for a run of the host's lines.
            Some(note) if kept.last() == Some(&note) => {}
            Some(note) => kept.push(note),
            None => kept.push(line.to_string()),
        }
    }
    kept.join("\n")
}

fn locale_env() -> Vec<(String, String)> {
    LOCALE
        .iter()
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect()
}

/// One SSH command. Unless the user chose the SSH program, it runs with
/// OpenSSH's debug log, which the git runner reads for an accepted key.
fn ssh_contact<T>(
    settings: Option<&Path>,
    run: &impl Fn(&[(String, String)]) -> Result<T>,
) -> Attempt<T> {
    traced_ssh(ssh_program_chosen(settings), run)
}

fn traced_ssh<T>(
    program_chosen: bool,
    run: &impl Fn(&[(String, String)]) -> Result<T>,
) -> Attempt<T> {
    let mut env = locale_env();
    let trace = (!program_chosen).then(TraceFile::create).flatten();
    if let Some(trace) = &trace {
        env.push(("GIT_SSH_COMMAND".to_string(), SSH_TRACE_COMMAND.to_string()));
        env.extend(trace.env());
    }
    let result = run(&env);
    let accepted = trace.is_some_and(|trace| trace.read().ssh_key_accepted);
    let source = if accepted {
        CredentialSource::SshAgent
    } else {
        CredentialSource::None
    };
    Attempt::new(source, result)
}

/// Whether the user picked how git runs SSH. Then its log is theirs and the
/// key used is not seen, so the contact records `none`.
fn ssh_program_chosen(settings: Option<&Path>) -> bool {
    let set = |name: &str| std::env::var_os(name).is_some_and(|value| !value.is_empty());
    if ["GIT_SSH_COMMAND", "GIT_SSH", "GIT_SSH_VARIANT"]
        .iter()
        .any(|name| set(name))
    {
        return true;
    }
    configured(settings, r"^(core\.sshcommand|ssh\.variant)$")
        .is_none_or(|settings| !settings.is_empty())
}

/// Whether the user set git up to send an `Authorization` header of their
/// own (`http.extraHeader`) to `url`. A curl trace cannot tell it from a
/// helper's credential, so the contact then records `none`. A header set
/// for another URL is not sent there and counts for nothing.
fn authorization_header_configured(settings: Option<&Path>, url: &str) -> bool {
    let Some(target) = UrlParts::of(url) else {
        return true;
    };
    configured(settings, r"^http\..*extraheader$").is_none_or(|settings| {
        extra_headers_for(&target, &settings).iter().any(|header| {
            header
                .trim_start()
                .to_ascii_lowercase()
                .starts_with("authorization:")
        })
    })
}

/// The `http.extraHeader` values git sends to `target`, from `settings` in
/// the order git reads them. As in git's `http.<url>.*` matching, a setting
/// applies when its URL matches, unless one that matched more closely came
/// before it, and an empty value clears the headers gathered so far.
fn extra_headers_for(target: &UrlParts, settings: &[(String, String)]) -> Vec<String> {
    let mut closest = None;
    let mut headers = Vec::new();
    for (name, value) in settings {
        let Some(rest) = name.strip_prefix("http.") else {
            continue;
        };
        let rank = match rest.strip_suffix(".extraheader") {
            None if rest == "extraheader" => UrlMatch::default(),
            None => continue,
            Some(prefix) => match UrlParts::of(prefix).and_then(|prefix| prefix.matches(target)) {
                Some(rank) => rank,
                None => continue,
            },
        };
        if closest.is_some_and(|closest| rank < closest) {
            continue;
        }
        closest = Some(rank);
        if value.is_empty() {
            headers.clear();
        } else {
            headers.push(value.clone());
        }
    }
    headers
}

/// An HTTP URL as git compares it with the URL of an `http.<url>.*`
/// setting, spelled as git's `url_normalize` spells it: scheme and host in
/// lower case, a default port and leading zeros dropped, escapes in the user
/// name and path normalized, dot segments resolved and an empty path read
/// as `/`.
struct UrlParts {
    scheme: String,
    user: Option<String>,
    host: String,
    port: Option<String>,
    path: String,
}

/// How closely a setting's URL matched, in git's order: the longer host,
/// then the longer path, then a user name that matched.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
struct UrlMatch {
    host_len: usize,
    path_len: usize,
    user_matched: bool,
}

impl UrlParts {
    /// `None` where git finds the URL invalid, so that no setting scoped by
    /// URL can match it.
    fn of(url: &str) -> Option<Self> {
        let (scheme, rest) = url.trim().split_once("://")?;
        let scheme = scheme.to_ascii_lowercase();
        let (authority, path) = rest.split_at(rest.find(['/', '?', '#']).unwrap_or(rest.len()));
        let path = path.split(['?', '#']).next().unwrap_or_default();
        let (user, host_port) = match authority.split_once('@') {
            Some((user, host_port)) => {
                let name = user.split_once(':').map_or(user, |(name, _)| name);
                (Some(normalized_escapes(name)?), host_port)
            }
            None => (None, authority),
        };
        let (host, port) = match host_port.rsplit_once(':') {
            Some((host, port)) if port.bytes().all(|byte| byte.is_ascii_digit()) => (host, port),
            _ => (host_port, ""),
        };
        // Git allows no escapes in a host name; `*` is a setting's wildcard.
        let host_byte = |byte: u8| byte.is_ascii_alphanumeric() || b".-_[:]*".contains(&byte);
        if !host.bytes().all(host_byte) {
            return None;
        }
        let port = match (scheme.as_str(), port.trim_start_matches('0')) {
            _ if port.is_empty() => None,
            ("http", "80") | ("https", "443") => None,
            (_, digits) if digits.parse::<u16>().is_ok_and(|number| number > 0) => {
                Some(digits.to_string())
            }
            _ => return None,
        };
        Some(Self {
            scheme,
            user,
            host: host.to_ascii_lowercase(),
            port,
            path: normalized_path(path)?,
        })
    }

    /// How closely this setting's URL matches `target`, `None` when it does
    /// not: the same scheme, host (a `*` label matches any one label), port
    /// and user if it names one, and a path that `target`'s starts with,
    /// ending where a path segment ends.
    fn matches(&self, target: &Self) -> Option<UrlMatch> {
        if self.scheme != target.scheme || self.port != target.port {
            return None;
        }
        let user_matched = match &self.user {
            Some(user) if target.user.as_ref() != Some(user) => return None,
            Some(_) => true,
            None => false,
        };
        let labels: Vec<&str> = self.host.split('.').collect();
        let target_labels: Vec<&str> = target.host.split('.').collect();
        if labels.len() != target_labels.len()
            || labels
                .iter()
                .zip(&target_labels)
                .any(|(label, target)| *label != "*" && label != target)
        {
            return None;
        }
        let path_len = if self.path == "/" {
            1
        } else {
            let prefix = self.path.strip_suffix('/').unwrap_or(&self.path);
            let rest = target.path.strip_prefix(prefix)?;
            if !rest.is_empty() && !rest.starts_with('/') {
                return None;
            }
            prefix.len() + 1
        };
        Some(UrlMatch {
            host_len: self.host.len(),
            path_len,
            user_matched,
        })
    }
}

/// A URL path as git's `url_normalize` spells it: each segment's escapes
/// normalized, `.` segments dropped and each `..` taking the segment before
/// it. `None` for a `..` with nothing before it or a malformed escape.
fn normalized_path(path: &str) -> Option<String> {
    let mut segments = Vec::new();
    for segment in path.strip_prefix('/').unwrap_or(path).split('/') {
        match normalized_escapes(segment)?.as_str() {
            "." => {}
            ".." => {
                segments.pop()?;
            }
            segment => segments.push(segment.to_string()),
        }
    }
    Some(format!("/{}", segments.join("/")))
}

/// Part of a URL as git's `url_normalize` spells it. Each `%XX` is read as
/// its byte. Letters, digits, `-._~` and delimiters that came unescaped are
/// then written as they are. Everything else, including spaces, other
/// non-ASCII bytes and delimiters that came escaped, is written as `%XX` in
/// upper case. `None` for a `%` without two hex digits after it.
fn normalized_escapes(part: &str) -> Option<String> {
    const UNSAFE: &[u8] = b" <>\"%{}|\\^`";
    const DELIMITERS: &[u8] = b":/?#[]@!$&'()*+,;=";
    let bytes = part.as_bytes();
    let mut normalized = String::with_capacity(part.len());
    let mut at = 0;
    while at < bytes.len() {
        let escaped = bytes[at] == b'%';
        let byte = if escaped {
            let hex = std::str::from_utf8(bytes.get(at + 1..at + 3)?).ok()?;
            if !hex.bytes().all(|digit| digit.is_ascii_hexdigit()) {
                return None;
            }
            at += 3;
            u8::from_str_radix(hex, 16).ok()?
        } else {
            at += 1;
            bytes[at - 1]
        };
        let literal = (0x20..0x7F).contains(&byte)
            && !UNSAFE.contains(&byte)
            && !(escaped && DELIMITERS.contains(&byte));
        if literal {
            normalized.push(char::from(byte));
        } else {
            normalized.push_str(&format!("%{byte:02X}"));
        }
    }
    Some(normalized)
}

/// The git settings whose names match `pattern`, as a network command in
/// `settings` would see them, each name with its value, in the order git
/// reads them; `None` when git could not be run.
fn configured(settings: Option<&Path>, pattern: &str) -> Option<Vec<(String, String)>> {
    let mut command = git_command();
    if let Some(dir) = settings.filter(|dir| dir.join(".git").exists()) {
        command.arg("-C").arg(dir);
    }
    let output = command
        .args(["config", "--null", "--get-regexp", pattern])
        .output()
        .ok()?;
    // `--get-regexp` exits 1 when nothing matches.
    if !output.status.success() {
        return Some(Vec::new());
    }
    let listed = String::from_utf8_lossy(&output.stdout);
    let settings = listed
        .split('\0')
        .filter(|entry| !entry.is_empty())
        // A name without a value, a boolean true, has no line break.
        .map(|entry| entry.split_once('\n').unwrap_or((entry, "true")))
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect();
    Some(settings)
}

/// `stderr` of a git network command without the logs this module asked
/// for: OpenSSH's debug log under [`SSH_TRACE_COMMAND`] and git's curl trace
/// under [`CURL_TRACE`]. What they show, a key accepted or an
/// `Authorization` header sent, is noted for [`traced_ssh`] and [`traced`]
/// in the trace file `env` names. Nothing else reads them: they are gone
/// before any message is formed or logged. Other commands' stderr is
/// returned as it is.
pub(crate) fn take_transport_log(env: &[(String, String)], stderr: &str) -> String {
    let asked = |name: &str, wanted: &str| {
        env.iter()
            .any(|(key, value)| key == name && value == wanted)
    };
    let ssh_log = asked("GIT_SSH_COMMAND", SSH_TRACE_COMMAND);
    let (curl_name, curl_target) = CURL_TRACE[0];
    let curl_trace = asked(curl_name, curl_target);
    if !ssh_log && !curl_trace {
        return stderr.to_string();
    }
    let mut seen = Vec::new();
    let mut kept = Vec::new();
    for line in stderr.lines() {
        let text = line.trim_start();
        if ssh_log && is_ssh_log(text) {
            if ssh_key_accepted(text) {
                seen.push(SSH_KEY_ACCEPTED);
            }
        } else if let Some(entry) = curl_trace.then(|| git_trace_entry(line)).flatten() {
            if entry
                .to_ascii_lowercase()
                .starts_with("=> send header: authorization:")
            {
                seen.push(AUTHORIZATION_SENT);
            }
        } else {
            kept.push(line);
        }
    }
    seen.dedup();
    for word in seen {
        note(env, word);
    }
    let mut kept = kept.join("\n");
    if stderr.ends_with('\n') && !kept.is_empty() {
        kept.push('\n');
    }
    kept
}

/// A line of OpenSSH's debug log or of its closing summary.
fn is_ssh_log(text: &str) -> bool {
    [
        "debug1: ",
        "debug2: ",
        "debug3: ",
        "OpenSSH_",
        "Authenticated to ",
        "Transferred: ",
        "Bytes per second",
    ]
    .iter()
    .any(|start| text.starts_with(start))
}

fn ssh_key_accepted(text: &str) -> bool {
    text.starts_with("debug1: Authentication succeeded (publickey)")
        || (text.starts_with("Authenticated to ") && text.contains("using \"publickey\""))
}

/// What a line of git's trace says, without its time and source prefix;
/// `None` for any other line. Git's own messages never start with a time.
fn git_trace_entry(line: &str) -> Option<&str> {
    static PREFIX: OnceLock<Regex> = OnceLock::new();
    PREFIX
        .get_or_init(|| Regex::new(r"^\d{2}:\d{2}:\d{2}\.\d{6} \S+?:\d+ *").unwrap())
        .find(line)
        .map(|prefix| &line[prefix.end()..])
}

/// Append `word` to the trace file `env` names.
fn note(env: &[(String, String)], word: &str) {
    let trace = env
        .iter()
        .rev()
        .find(|(key, _)| key == git_credentials::ENV_CREDENTIAL_TRACE);
    let Some((_, path)) = trace else {
        return;
    };
    use std::io::Write as _;
    let noted = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut file| writeln!(file, "{word}"));
    if let Err(error) = noted {
        log::warn!("Cannot note which credential answered this git command: {error}");
    }
}

/// One run with the askpass script and [`TRACE_HELPER`] noting their calls,
/// and git's curl trace showing whether a credential was sent.
fn traced<T>(
    settings: Option<&Path>,
    url: &str,
    offer_stored: bool,
    run: &impl Fn(&[(String, String)]) -> Result<T>,
) -> Attempt<T> {
    let auth = git_credentials::system_git_auth(url, offer_stored, &[TRACE_HELPER]);
    let mut env = locale_env();
    env.extend(auth.env);
    let trace = TraceFile::create();
    if let Some(trace) = &trace {
        env.extend(trace.env());
        env.extend(
            CURL_TRACE
                .iter()
                .map(|(key, value)| (key.to_string(), value.to_string())),
        );
    }
    let result = run(&env);
    let other_credential = || {
        let embedded_password = git_credentials::split_credentials_from_url(url)
            .is_some_and(|(cred, _)| !cred.password.is_empty());
        embedded_password || authorization_header_configured(settings, url)
    };
    let source = trace.map_or(CredentialSource::None, |trace| {
        trace.read().source(other_credential)
    });
    let mut attempt = Attempt::new(source, result);
    attempt.secrets = auth.secrets;
    attempt
}

/// A file, in a directory of its own, where the askpass script, the trace
/// helper and the git runner note the word for each call they see.
struct TraceFile {
    _dir: tempfile::TempDir,
    path: PathBuf,
}

impl TraceFile {
    fn create() -> Option<Self> {
        match tempfile::tempdir() {
            Ok(dir) => {
                let path = dir.path().join("credentials");
                Some(Self { _dir: dir, path })
            }
            Err(error) => {
                log::warn!("Cannot note which credential answers this git command: {error}");
                None
            }
        }
    }

    fn env(&self) -> Vec<(String, String)> {
        // Git for Windows' shell takes forward slashes.
        vec![(
            git_credentials::ENV_CREDENTIAL_TRACE.to_string(),
            self.path.to_string_lossy().replace('\\', "/"),
        )]
    }

    fn read(&self) -> Trace {
        Trace::parse(&std::fs::read_to_string(&self.path).unwrap_or_default())
    }
}

/// What one git command was seen doing with credentials.
#[derive(Debug, Default)]
struct Trace {
    /// This app's askpass script was asked, so the stored token was sent.
    askpass: bool,
    /// [`TRACE_HELPER`] was asked, so no helper before it answered.
    helper_asked: bool,
    /// Git told the helpers a credential worked or was refused.
    outcome_reported: bool,
    /// Git sent an `Authorization` header.
    authorization_sent: bool,
    /// OpenSSH accepted a key.
    ssh_key_accepted: bool,
}

impl Trace {
    /// The words the askpass script, [`TRACE_HELPER`] and the runner noted.
    fn parse(text: &str) -> Self {
        let mut trace = Self::default();
        for line in text.lines() {
            match line.trim() {
                "askpass" => trace.askpass = true,
                "helper-get" => trace.helper_asked = true,
                "helper-store" | "helper-erase" => trace.outcome_reported = true,
                AUTHORIZATION_SENT => trace.authorization_sent = true,
                SSH_KEY_ACCEPTED => trace.ssh_key_accepted = true,
                _ => {}
            }
        }
        trace
    }

    /// The HTTP source seen answering, `None` when none was.
    ///
    /// Git reports a credential's outcome to the helpers only on success or
    /// refusal, so a host that answers "not found" or "forbidden" to an
    /// account is seen by the header git sent while no helper before the
    /// trace was left to ask. `other_credential` says whether something else
    /// can send one first, a password in the URL or a header the user set up,
    /// which then counts as none.
    fn source(&self, other_credential: impl FnOnce() -> bool) -> CredentialSource {
        if self.askpass {
            return CredentialSource::StoredToken;
        }
        let helper_answered =
            self.outcome_reported || (self.authorization_sent && !self.helper_asked);
        if helper_answered && !other_credential() {
            // A helper before the trace answered, or after every helper an
            // askpass program set up for git: both outside this app.
            return CredentialSource::CredentialHelper;
        }
        CredentialSource::None
    }
}

/// [`persist_at`] for a contact that ends now.
#[cfg(test)]
fn persist(
    dir: &Path,
    url: &str,
    scope: Scope,
    source: CredentialSource,
    succeeded: bool,
) -> Result<()> {
    persist_at(dir, url, scope, source, succeeded, Utc::now())
}

/// [`persist`] for a contact that ended `at`: the same time the contact
/// record keeps for it, so one contact is one time (sm-2eo.7).
fn persist_at(
    dir: &Path,
    url: &str,
    scope: Scope,
    source: CredentialSource,
    succeeded: bool,
    at: DateTime<Utc>,
) -> Result<()> {
    let Some(mut conn) = backup_health::connection(dir, OpenFlags::SQLITE_OPEN_READ_WRITE)? else {
        return Ok(());
    };
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let remote = backup_health::sanitize(url.trim());
    let endpoint = backup_health::endpoint_key(url);
    let mut kept = stored(&tx)?;
    // A delayed writer's contact that ended before the one on record is no
    // news about the endpoint.
    let later_on_record = kept.iter().any(|record| {
        record.is_for(scope, &endpoint, &remote) && record.ended().is_some_and(|ended| ended > at)
    });
    if later_on_record {
        return Ok(());
    }
    kept.retain(|record| !record.is_for(scope, &endpoint, &remote));
    kept.insert(
        0,
        Kept {
            contact: RemoteContact {
                remote,
                credential_source: source,
                at: at.to_rfc3339(),
                succeeded,
            },
            endpoint: Some(endpoint),
            scope,
        },
    );
    backup_health::save(&tx, SETTING, &serde_json::to_string(&capped(kept))?)?;
    Ok(tx.commit()?)
}

/// `kept`, newest first, with older keyless records of one remote merged and
/// each scope cut to its cap.
fn capped(kept: Vec<Kept>) -> Vec<Kept> {
    let mut keyless_seen: Vec<String> = Vec::new();
    let (mut backups, mut sources) = (0, 0);
    kept.into_iter()
        .filter(|record| {
            if record.endpoint.is_none() {
                if keyless_seen.contains(&record.contact.remote) {
                    return false;
                }
                keyless_seen.push(record.contact.remote.clone());
            }
            let (count, cap) = match record.scope {
                Scope::Backup => (&mut backups, MAX_BACKUP_REMOTES),
                Scope::Source => (&mut sources, MAX_SOURCE_REMOTES),
            };
            *count += 1;
            *count <= cap
        })
        .collect()
}

/// The records kept, each URL cut down to what may be shown even when an
/// older version kept more.
fn stored(conn: &Connection) -> Result<Vec<Kept>> {
    let raw = backup_health::setting(conn, SETTING)?;
    // A damaged record loses only its history; it never blocks backup or status.
    let mut kept: Vec<Kept> = raw
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default();
    for record in &mut kept {
        record.contact.remote = backup_health::sanitize(&record.contact.remote);
    }
    Ok(kept)
}

#[cfg(test)]
mod http_auth_server;
#[cfg(test)]
mod tests;
