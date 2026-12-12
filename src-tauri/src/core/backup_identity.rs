//! Which credential answered each contact with a backup remote (sm-2eo.6).
//!
//! A remote can be reached with the token stored in this app, a system
//! credential helper, an SSH key, or nothing, and a host answers "repository
//! not found" to an account that has no access. So a failure only makes sense
//! next to the source that was used. Each contact is recorded per remote in
//! the library's settings beside the push history: no migration, and nothing
//! inside the backed-up `skills/` worktree. Only the source kind, a time and
//! the outcome are kept, never a secret, a username or a URL's user part.
//!
//! A source is recorded only when it was seen answering: the app's askpass
//! script was asked, a request carried an `Authorization` header, git
//! reported a credential's outcome to the helpers, or an SSH server got as
//! far as authentication. A contact that failed before that records `none`.

use super::{
    backup_health,
    git_backup::{self, GitBackupStatus},
    git_credentials,
};
use anyhow::Result;
use chrono::Utc;
use regex::Regex;
use rusqlite::{Connection, OpenFlags, TransactionBehavior};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

const SETTING: &str = "backup_remote_contacts";
/// A replaced backup remote ages out of the record instead of piling up.
const MAX_REMOTES: usize = 16;

/// Appended after every configured credential helper. Git asks helpers in
/// order until one answers, then tells each whether the credential worked
/// (`store`) or was refused (`erase`). This one notes only the operation, and
/// drains what git writes to it, which can hold the credential, unread.
const TRACE_HELPER: &str = "!f() { while read -r line; do :; done; \
[ -z \"$SKILLS_MANAGER_CREDENTIAL_TRACE\" ] || \
printf 'helper-%s\\n' \"$1\" >> \"$SKILLS_MANAGER_CREDENTIAL_TRACE\"; }; f";

const NOT_FOUND_HINT: &str = "Hosts also answer \"repository not found\" when the account \
that signed in has no access to the repository.";

/// Git's messages are matched in English, whatever the user's locale.
const LOCALE: [(&str, &str); 2] = [("LC_ALL", "C"), ("LANGUAGE", "C")];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CredentialSource {
    /// The credential the owner gave this app: its keychain entry, or a
    /// remote URL that still embeds it because it has not been migrated yet.
    StoredToken,
    /// Credentials from outside the app: a git credential helper, an askpass
    /// program set up for git, or the system sign-in libgit2 can use.
    CredentialHelper,
    /// An SSH key, from the agent or the user's SSH configuration.
    SshAgent,
    /// Nothing was seen answering: the remote did not ask, no source had an
    /// answer, or the contact failed before credentials came into it.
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
            Self::None => "none, the request carried no credential",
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

/// Run one system git network command against `url` and record which
/// credential source answered it.
///
/// `url` must be the endpoint the command talks to, a push URL for a push.
/// `settings` is the library's skills directory, whose settings get the
/// record; `None` only explains a failure. `run` receives the environment to
/// give git. It runs a second time only when the host refuses the stored
/// token before changing anything, with the user's own helpers, the order
/// libgit2 uses.
pub(crate) fn contact<T>(
    settings: Option<&Path>,
    url: &str,
    run: impl Fn(&[(String, String)]) -> Result<T>,
) -> Result<T> {
    let attempt = match Transport::of(url) {
        Transport::Http => http_contact(url, &run),
        Transport::Ssh => ssh_contact(&run),
        Transport::Local => Attempt::new(CredentialSource::None, run(&locale_env())),
    };
    record(settings, url, attempt)
}

/// Record a finished contact with `url` and explain a "repository not found".
#[cfg(test)]
fn finish<T>(
    settings: Option<&Path>,
    url: &str,
    source: CredentialSource,
    result: Result<T>,
) -> Result<T> {
    record(settings, url, Attempt::new(source, result))
}

/// [`finish`] for a libgit2 operation, with what its callback offered.
pub(crate) fn finish_observed<T>(
    settings: Option<&Path>,
    url: &str,
    observer: &CredentialObserver,
    result: Result<T>,
) -> Result<T> {
    let offered = observer.lock();
    let mut attempt = Attempt::new(offered.source, result);
    attempt.secrets = offered.secrets.clone();
    drop(offered);
    record(settings, url, attempt)
}

/// Every recorded remote contact for the library at `skills_dir`, newest first.
pub fn remote_contacts(skills_dir: &Path) -> Result<Vec<RemoteContact>> {
    match backup_health::connection(skills_dir, OpenFlags::SQLITE_OPEN_READ_ONLY)? {
        Some(conn) => stored(&conn),
        None => Ok(Vec::new()),
    }
}

/// Fill in the last contact with origin, through its fetch or any push URL.
pub(super) fn apply(dir: &Path, status: &mut GitBackupStatus) -> Result<()> {
    let Some(fetch_url) = status.remote_url.clone() else {
        return Ok(());
    };
    let Some(conn) = backup_health::connection(dir, OpenFlags::SQLITE_OPEN_READ_ONLY)? else {
        return Ok(());
    };
    let mut urls = vec![backup_health::sanitize(&fetch_url)];
    if let Ok(push_urls) =
        git_backup::run_git(dir, &["remote", "get-url", "--push", "--all", "origin"])
    {
        urls.extend(push_urls.lines().map(backup_health::sanitize));
    }
    // Records written before the URL lost its query or SSH user still match.
    status.last_remote_contact = stored(&conn)?
        .into_iter()
        .find(|contact| urls.contains(&backup_health::sanitize(&contact.remote)));
    Ok(())
}

#[cfg(test)]
fn explain_not_found(error: anyhow::Error, source: CredentialSource) -> anyhow::Error {
    explain(error, &[source])
}

/// `error` with the "repository not found" hint, naming each source used.
fn explain(error: anyhow::Error, used: &[CredentialSource]) -> anyhow::Error {
    let message = format!("{error:#}");
    if !is_repository_not_found(&message) || message.contains(NOT_FOUND_HINT) {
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
                r"(?i)\brepository\b[^\n]*?\bnot found|requested url returned error: 404|http status code: 404|could not be found or you don't have permission",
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
                Regex::new(r"(?i)requested url returned error: 403|http status code: 403").unwrap()
            })
            .is_match(message)
}

/// The message reports a ref the remote updated or rejected, so the request
/// reached the point where refs change and must not be sent again.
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
}

impl<T> Attempt<T> {
    fn new(source: CredentialSource, result: Result<T>) -> Self {
        Self {
            source,
            result,
            used: vec![source],
            secrets: Vec::new(),
        }
    }

    /// The host refused the stored token before any ref could change.
    fn stored_token_turned_away(&self) -> bool {
        self.source == CredentialSource::StoredToken
            && self.result.as_ref().is_err_and(|error| {
                let message = format!("{error:#}");
                is_host_refusal(&message) && !reached_ref_updates(&message)
            })
    }

    /// This attempt, made after `earlier` was turned away.
    fn after(mut self, earlier: Attempt<T>) -> Self {
        self.used = earlier.used;
        self.used.push(self.source);
        self.secrets.extend(earlier.secrets);
        self
    }
}

/// Persist the outcome, then return it without any offered secret and with a
/// "repository not found" explained.
fn record<T>(settings: Option<&Path>, url: &str, attempt: Attempt<T>) -> Result<T> {
    let Attempt {
        source,
        result,
        used,
        mut secrets,
    } = attempt;
    if let Some((cred, _)) = git_credentials::split_credentials_from_url(url) {
        secrets.extend([cred.username, cred.password]);
    }
    let result = result.map_err(|error| explain(scrub(error, &secrets), &used));
    if let Some(dir) = settings {
        if let Err(error) = persist(dir, url, source, result.is_ok()) {
            log::warn!(
                "Could not record which credential reached the backup remote: {}",
                backup_health::sanitize(&format!("{error:#}"))
            );
        }
    }
    result
}

fn scrub(error: anyhow::Error, secrets: &[String]) -> anyhow::Error {
    let message = format!("{error:#}");
    let scrubbed = git_credentials::scrub_secrets(&message, secrets);
    if scrubbed == message {
        error
    } else {
        anyhow::anyhow!(scrubbed)
    }
}

fn locale_env() -> Vec<(String, String)> {
    LOCALE
        .iter()
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect()
}

fn ssh_contact<T>(run: &impl Fn(&[(String, String)]) -> Result<T>) -> Attempt<T> {
    let result = run(&locale_env());
    let reached = match &result {
        Ok(_) => true,
        Err(error) => ssh_authentication_reached(&format!("{error:#}")),
    };
    let source = if reached {
        CredentialSource::SshAgent
    } else {
        CredentialSource::None
    };
    Attempt::new(source, result)
}

/// The SSH server answered at or after authentication. A name lookup, a
/// refused connection or an unknown host key fail before any key is offered.
fn ssh_authentication_reached(message: &str) -> bool {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN
        .get_or_init(|| {
            Regex::new(
                r"(?im)permission denied|^\s*(error|remote):|repository not found|does not appear to be a git repository|does not exist|access denied|could not be found",
            )
            .unwrap()
        })
        .is_match(message)
}

fn http_contact<T>(url: &str, run: &impl Fn(&[(String, String)]) -> Result<T>) -> Attempt<T> {
    if git_credentials::split_credentials_from_url(url).is_some() {
        // Git sends a URL's own credential before asking anyone.
        let mut attempt = traced(url, false, run);
        if attempt.source != CredentialSource::None {
            attempt.source = CredentialSource::StoredToken;
            attempt.used = vec![attempt.source];
        }
        return attempt;
    }
    let stored_first = traced(url, true, run);
    if !stored_first.stored_token_turned_away() {
        return stored_first;
    }
    let helpers = traced(url, false, run);
    // A retry that failed before any helper answered says nothing about the
    // account: the refused token stays the failure to report.
    if helpers.result.is_ok() || helpers.source == CredentialSource::CredentialHelper {
        helpers.after(stored_first)
    } else {
        stored_first
    }
}

/// One run with the askpass script and [`TRACE_HELPER`] noting their calls,
/// and git's HTTP trace noting the headers sent, values redacted.
fn traced<T>(
    url: &str,
    offer_stored: bool,
    run: &impl Fn(&[(String, String)]) -> Result<T>,
) -> Attempt<T> {
    let auth = git_credentials::system_git_auth(url, offer_stored, &[TRACE_HELPER]);
    let mut env = locale_env();
    env.extend(auth.env);
    let trace_dir = tempfile::tempdir();
    let files = match &trace_dir {
        Ok(dir) => {
            let files = TraceFiles::in_dir(dir.path());
            env.extend(files.env());
            Some(files)
        }
        Err(error) => {
            log::warn!("Cannot note which credential answers this git command: {error}");
            None
        }
    };
    let result = run(&env);
    let source = files.map_or(CredentialSource::None, |files| {
        files.read().source(auth.offers_stored)
    });
    let mut attempt = Attempt::new(source, result);
    attempt.secrets = auth.secrets;
    attempt
}

struct TraceFiles {
    credentials: std::path::PathBuf,
    http: std::path::PathBuf,
}

impl TraceFiles {
    fn in_dir(dir: &Path) -> Self {
        Self {
            credentials: dir.join("credentials"),
            http: dir.join("http"),
        }
    }

    fn env(&self) -> Vec<(String, String)> {
        // Git for Windows' shell and git itself both take forward slashes.
        let shell_path = |path: &Path| path.to_string_lossy().replace('\\', "/");
        vec![
            (
                git_credentials::ENV_CREDENTIAL_TRACE.to_string(),
                shell_path(&self.credentials),
            ),
            ("GIT_TRACE_CURL".to_string(), shell_path(&self.http)),
            ("GIT_TRACE_CURL_NO_DATA".to_string(), "1".to_string()),
            // The default, set in case the user turned it off: header values
            // that carry credentials are written as `<redacted>`.
            ("GIT_TRACE_REDACT".to_string(), "1".to_string()),
        ]
    }

    fn read(&self) -> Trace {
        let read = |path: &Path| std::fs::read_to_string(path).unwrap_or_default();
        let mut trace = Trace::parse(&read(&self.credentials));
        trace.authorization_sent = Trace::sent_authorization(&read(&self.http));
        trace
    }
}

/// What one git command was seen doing with credentials.
#[derive(Debug, Default)]
struct Trace {
    /// This app's askpass script was asked, so the stored token was sent.
    askpass: bool,
    /// Git told the helpers a credential worked or was refused.
    outcome_reported: bool,
    /// A request carried an `Authorization` header.
    authorization_sent: bool,
}

impl Trace {
    /// The calls the askpass script and [`TRACE_HELPER`] noted.
    fn parse(text: &str) -> Self {
        let mut trace = Self::default();
        for line in text.lines() {
            match line.trim() {
                "askpass" => trace.askpass = true,
                "helper-store" | "helper-erase" => trace.outcome_reported = true,
                _ => {}
            }
        }
        trace
    }

    /// Whether git's HTTP trace shows a request sent with credentials.
    fn sent_authorization(http_trace: &str) -> bool {
        http_trace.lines().any(|line| {
            line.split_once("=> Send header: ").is_some_and(|(_, header)| {
                header
                    .get(..14)
                    .is_some_and(|name| name.eq_ignore_ascii_case("authorization:"))
            })
        })
    }

    /// The source seen answering, `None` when none was.
    fn source(&self, offers_stored: bool) -> CredentialSource {
        if self.askpass {
            return CredentialSource::StoredToken;
        }
        if offers_stored && !self.authorization_sent {
            // Helpers were cleared and askpass was never asked: nothing was sent.
            return CredentialSource::None;
        }
        if self.authorization_sent || self.outcome_reported {
            // A configured helper, an askpass program set up outside this
            // app, or a header the user configured for git.
            return CredentialSource::CredentialHelper;
        }
        CredentialSource::None
    }
}

fn persist(dir: &Path, url: &str, source: CredentialSource, succeeded: bool) -> Result<()> {
    let Some(mut conn) = backup_health::connection(dir, OpenFlags::SQLITE_OPEN_READ_WRITE)? else {
        return Ok(());
    };
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let remote = backup_health::sanitize(url.trim());
    let mut contacts = stored(&tx)?;
    contacts.retain(|contact| backup_health::sanitize(&contact.remote) != remote);
    contacts.insert(
        0,
        RemoteContact {
            remote,
            credential_source: source,
            at: Utc::now().to_rfc3339(),
            succeeded,
        },
    );
    contacts.truncate(MAX_REMOTES);
    backup_health::save(&tx, SETTING, &serde_json::to_string(&contacts)?)?;
    Ok(tx.commit()?)
}

fn stored(conn: &Connection) -> Result<Vec<RemoteContact>> {
    let raw = backup_health::setting(conn, SETTING)?;
    // A damaged record loses only its history; it never blocks backup or status.
    Ok(raw
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default())
}

#[cfg(test)]
mod http_auth_server;
#[cfg(test)]
mod tests;
