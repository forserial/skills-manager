//! Which credential answered each contact with a backup remote (sm-2eo.6).
//!
//! A remote can be reached with the token stored in this app, a system
//! credential helper, an SSH key, or nothing, and a host answers "repository
//! not found" to an account that has no access. So a failure only makes sense
//! next to the source that was used. Each contact is recorded per remote in
//! the library's settings beside the push history: no migration, and nothing
//! inside the backed-up `skills/` worktree. Only the source kind, a time and
//! the outcome are kept, never a secret, a username or a URL's user part.

use super::{
    backup_health,
    git_backup::{self, GitBackupStatus},
    git_command::git_command,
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
    /// Nothing was sent: the remote did not ask, or no source had an answer.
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
    /// The remote's URL with any user part removed.
    pub remote: String,
    pub credential_source: CredentialSource,
    /// When the contact ended (RFC 3339).
    pub at: String,
    pub succeeded: bool,
}

/// What a libgit2 credentials callback offered, read after the operation.
#[derive(Clone, Default)]
pub struct CredentialObserver(Arc<Mutex<CredentialSource>>);

impl CredentialObserver {
    pub fn offered(&self, source: CredentialSource) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = source;
    }

    pub fn source(&self) -> CredentialSource {
        *self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Run one system git network command against `url` and record which
/// credential source answered it.
///
/// `settings` is the library's skills directory, whose settings get the
/// record; `None` only explains a failure. `run` receives the environment to
/// give git. It runs a second time only when the host refuses the stored
/// token, with the user's own helpers, the order libgit2 uses.
pub(crate) fn contact<T>(
    settings: Option<&Path>,
    url: &str,
    run: impl Fn(&[(String, String)]) -> Result<T>,
) -> Result<T> {
    let attempt = match Transport::of(url) {
        Transport::Http => http_contact(settings, url, &run),
        Transport::Ssh => Attempt {
            source: CredentialSource::SshAgent,
            result: run(&[]),
        },
        Transport::Local => Attempt {
            source: CredentialSource::None,
            result: run(&[]),
        },
    };
    finish(settings, url, attempt.source, attempt.result)
}

/// Record a finished contact with `url` and explain a "repository not found".
pub(crate) fn finish<T>(
    settings: Option<&Path>,
    url: &str,
    source: CredentialSource,
    result: Result<T>,
) -> Result<T> {
    if let Some(dir) = settings {
        if let Err(error) = persist(dir, url, source, result.is_ok()) {
            log::warn!(
                "Could not record which credential reached the backup remote: {}",
                backup_health::sanitize(&format!("{error:#}"))
            );
        }
    }
    result.map_err(|error| explain_not_found(error, source))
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
    let mut urls = vec![fetch_url];
    if let Ok(push_urls) =
        git_backup::run_git(dir, &["remote", "get-url", "--push", "--all", "origin"])
    {
        urls.extend(push_urls.lines().map(backup_health::sanitize));
    }
    status.last_remote_contact = stored(&conn)?
        .into_iter()
        .find(|contact| urls.contains(&contact.remote));
    Ok(())
}

pub(crate) fn explain_not_found(error: anyhow::Error, source: CredentialSource) -> anyhow::Error {
    let message = format!("{error:#}");
    if !is_repository_not_found(&message) || message.contains(NOT_FOUND_HINT) {
        return error;
    }
    anyhow::anyhow!(
        "{message}\n{NOT_FOUND_HINT} Credential used: {}.",
        source.description()
    )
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
    source: CredentialSource,
    result: Result<T>,
}

impl<T> Attempt<T> {
    fn stored_token_refused(&self) -> bool {
        self.source == CredentialSource::StoredToken
            && self
                .result
                .as_ref()
                .is_err_and(|error| format!("{error:#}").contains("Authentication failed"))
    }
}

fn http_contact<T>(
    settings: Option<&Path>,
    url: &str,
    run: &impl Fn(&[(String, String)]) -> Result<T>,
) -> Attempt<T> {
    if git_credentials::split_credentials_from_url(url).is_some() {
        // Git sends a URL's own credential before asking anyone.
        return Attempt {
            source: CredentialSource::StoredToken,
            result: run(&[]),
        };
    }
    let stored_first = traced(settings, url, true, run);
    if !stored_first.stored_token_refused() {
        return stored_first;
    }
    let helpers = traced(settings, url, false, run);
    // When no helper had an answer either, the refused token is the failure to report.
    if helpers.result.is_ok() || helpers.source != CredentialSource::None {
        helpers
    } else {
        stored_first
    }
}

/// One run with the askpass script and [`TRACE_HELPER`] noting their calls.
fn traced<T>(
    settings: Option<&Path>,
    url: &str,
    offer_stored: bool,
    run: &impl Fn(&[(String, String)]) -> Result<T>,
) -> Attempt<T> {
    let auth = git_credentials::system_git_auth(url, offer_stored, &[TRACE_HELPER]);
    let trace_dir = tempfile::tempdir();
    let mut env = auth.env;
    let trace_file = match &trace_dir {
        Ok(dir) => {
            let file = dir.path().join("trace");
            let shell_path = file.to_string_lossy().replace('\\', "/");
            env.push((
                git_credentials::ENV_CREDENTIAL_TRACE.to_string(),
                shell_path,
            ));
            Some(file)
        }
        Err(error) => {
            log::warn!("Cannot note which credential answers this git command: {error}");
            None
        }
    };
    let result = run(&env);
    let source = match trace_file {
        Some(file) => Trace::read(&file).source(auth.offers_stored, result.is_ok()),
        // Unobserved: name what was offered first.
        None => auth.offers_stored.then_some(CredentialSource::StoredToken),
    };
    let source = source.unwrap_or_else(|| inferred(settings, url));
    Attempt { source, result }
}

/// The calls one git command made to the askpass script and [`TRACE_HELPER`].
#[derive(Debug, Default)]
struct Trace {
    askpass: bool,
    /// Git asked the trace helper, so no configured helper had answered.
    helpers_exhausted: bool,
    /// Git reported a credential as working or refused, so one was sent.
    credential_sent: bool,
}

impl Trace {
    fn read(file: &Path) -> Self {
        Self::parse(&std::fs::read_to_string(file).unwrap_or_default())
    }

    fn parse(text: &str) -> Self {
        let mut trace = Self::default();
        for line in text.lines() {
            match line.trim() {
                "askpass" => trace.askpass = true,
                "helper-get" => trace.helpers_exhausted = true,
                "helper-store" | "helper-erase" => trace.credential_sent = true,
                _ => {}
            }
        }
        trace
    }

    /// The source that answered, or `None` when the trace cannot tell.
    fn source(&self, offers_stored: bool, succeeded: bool) -> Option<CredentialSource> {
        if self.askpass {
            return Some(CredentialSource::StoredToken);
        }
        if offers_stored {
            // Helpers were cleared and askpass was never asked: nothing was sent.
            return Some(CredentialSource::None);
        }
        if self.credential_sent {
            // From a helper before the trace helper, or from an askpass
            // program configured outside this app after it.
            return Some(CredentialSource::CredentialHelper);
        }
        // A helper's credential that worked would have been reported (`store`).
        (self.helpers_exhausted || succeeded).then_some(CredentialSource::None)
    }
}

/// A failed contact that left no trace. Either the host refused before asking
/// for credentials, or a configured helper answered and the host then refused
/// for another reason, as GitHub answers "repository not found" to an account
/// without access: git reports neither to helpers. What is left to go on is
/// whether any helper is configured for the URL.
fn inferred(settings: Option<&Path>, url: &str) -> CredentialSource {
    let mut command = git_command();
    if let Some(dir) = settings.filter(|dir| dir.join(".git").exists()) {
        command.arg("-C").arg(dir);
    }
    let helper_configured = command
        .args(["config", "--get-urlmatch", "credential.helper", url])
        .output()
        .is_ok_and(|output| {
            output.status.success() && !String::from_utf8_lossy(&output.stdout).trim().is_empty()
        });
    if helper_configured {
        CredentialSource::CredentialHelper
    } else {
        CredentialSource::None
    }
}

fn persist(dir: &Path, url: &str, source: CredentialSource, succeeded: bool) -> Result<()> {
    let Some(mut conn) = backup_health::connection(dir, OpenFlags::SQLITE_OPEN_READ_WRITE)? else {
        return Ok(());
    };
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let remote = backup_health::sanitize(url);
    let mut contacts = stored(&tx)?;
    contacts.retain(|contact| contact.remote != remote);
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
