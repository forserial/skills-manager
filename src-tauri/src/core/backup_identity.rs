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
//! A source is recorded only when it was seen answering, through git's own
//! credential protocol: the app's askpass script was asked for the stored
//! token, or git reported a credential's outcome to the helpers after one of
//! them (or an askpass program set up for git) answered. For SSH, OpenSSH's
//! debug log, read in memory, must show a key accepted. Anything else, from a
//! name lookup that failed to a header the user configured, records `none`.
//! Nothing a request carries is written to disk to find this out.

use super::{
    backup_health, central_repo,
    git_backup::{self, GitBackupStatus},
    git_command::git_command,
    git_credentials,
};
use anyhow::Result;
use chrono::Utc;
use regex::Regex;
use rusqlite::{Connection, OpenFlags, TransactionBehavior};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

const SETTING: &str = "backup_remote_contacts";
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
        Transport::Http => with_helper_fallback(|offer| traced(url, offer, &run)),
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
            |offer| traced(url, offer, &check),
            |offer| traced(url, offer, &run),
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
pub(crate) fn note_source_contact(url: &str, observer: &CredentialObserver, succeeded: bool) {
    let Some(dir) = source_contacts_library() else {
        return;
    };
    if let Err(error) = persist(&dir, url, Scope::Source, observer.source(), succeeded) {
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
    status.last_remote_contact = stored(&conn)?
        .into_iter()
        .find(|kept| {
            endpoints
                .iter()
                .any(|(endpoint, remote)| kept.is_for(Scope::Backup, endpoint, remote))
        })
        .map(|kept| kept.contact);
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
        return run(true);
    }
    let helper_check = check(false);
    if helper_check.result.is_ok() {
        return run(false).after(stored_check);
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
    } = attempt;
    if let Some((cred, _)) = git_credentials::split_credentials_from_url(url) {
        secrets.extend(git_credentials::credential_secrets(&cred.username, &cred.password));
    }
    let result = result.map_err(|error| explain(scrub(error, &secrets), &used));
    if let Some(dir) = settings {
        if let Err(error) = persist(dir, url, scope, source, result.is_ok()) {
            log::warn!(
                "Could not record which credential reached the backup remote: {}",
                backup_health::sanitize(&format!("{error:#}"))
            );
        }
    }
    result
}

/// `error` without any offered secret, URL user part, query or header value.
fn scrub(error: anyhow::Error, secrets: &[String]) -> anyhow::Error {
    let message = format!("{error:#}");
    let scrubbed = backup_health::sanitize(&git_credentials::scrub_secrets(&message, secrets));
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
    let mut command = git_command();
    if let Some(dir) = settings.filter(|dir| dir.join(".git").exists()) {
        command.arg("-C").arg(dir);
    }
    let configured = command
        .args(["config", "--get-regexp", r"^(core\.sshcommand|ssh\.variant)$"])
        .output();
    match configured {
        // `--get-regexp` exits 1 when nothing matches.
        Ok(output) => {
            output.status.success() && !String::from_utf8_lossy(&output.stdout).trim().is_empty()
        }
        Err(_) => true,
    }
}

/// `stderr` of a git command run with [`SSH_TRACE_COMMAND`], without
/// OpenSSH's debug log. Whether the log shows a key accepted is noted for
/// [`ssh_contact`] in the trace file `env` names. Other commands' stderr is
/// returned as it is.
pub(crate) fn take_ssh_log(env: &[(String, String)], stderr: &str) -> String {
    let traced = env
        .iter()
        .any(|(key, value)| key == "GIT_SSH_COMMAND" && value == SSH_TRACE_COMMAND);
    if !traced {
        return stderr.to_string();
    }
    let mut accepted = false;
    let mut kept = Vec::new();
    for line in stderr.lines() {
        let text = line.trim_start();
        accepted |= text.starts_with("debug1: Authentication succeeded (publickey)")
            || (text.starts_with("Authenticated to ") && text.contains("using \"publickey\""));
        let is_log = text.starts_with("debug1: ")
            || text.starts_with("debug2: ")
            || text.starts_with("debug3: ")
            || text.starts_with("OpenSSH_")
            || text.starts_with("Authenticated to ")
            || text.starts_with("Transferred: ")
            || text.starts_with("Bytes per second");
        if !is_log {
            kept.push(line);
        }
    }
    if accepted {
        let trace = env
            .iter()
            .rev()
            .find(|(key, _)| key == git_credentials::ENV_CREDENTIAL_TRACE);
        if let Some((_, path)) = trace {
            use std::io::Write as _;
            let noted = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .and_then(|mut file| writeln!(file, "{SSH_KEY_ACCEPTED}"));
            if let Err(error) = noted {
                log::warn!("Cannot note which credential answered this git command: {error}");
            }
        }
    }
    let mut kept = kept.join("\n");
    if stderr.ends_with('\n') && !kept.is_empty() {
        kept.push('\n');
    }
    kept
}

/// One run with the askpass script and [`TRACE_HELPER`] noting their calls.
fn traced<T>(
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
    }
    let result = run(&env);
    let embedded_password = git_credentials::split_credentials_from_url(url)
        .is_some_and(|(cred, _)| !cred.password.is_empty());
    let source = trace.map_or(CredentialSource::None, |trace| {
        trace.read().source(embedded_password)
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
    /// Git told the helpers a credential worked or was refused.
    outcome_reported: bool,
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
                "helper-store" | "helper-erase" => trace.outcome_reported = true,
                SSH_KEY_ACCEPTED => trace.ssh_key_accepted = true,
                _ => {}
            }
        }
        trace
    }

    /// The HTTP source seen answering, `None` when none was. A password in
    /// the URL is sent before anyone is asked, and git then reports its
    /// outcome to the helpers as if one had answered: it counts as none.
    fn source(&self, embedded_password: bool) -> CredentialSource {
        if self.askpass {
            return CredentialSource::StoredToken;
        }
        if self.outcome_reported && !embedded_password {
            // A helper before the trace answered, or after every helper an
            // askpass program set up for git: both outside this app.
            return CredentialSource::CredentialHelper;
        }
        CredentialSource::None
    }
}

fn persist(
    dir: &Path,
    url: &str,
    scope: Scope,
    source: CredentialSource,
    succeeded: bool,
) -> Result<()> {
    let Some(mut conn) = backup_health::connection(dir, OpenFlags::SQLITE_OPEN_READ_WRITE)? else {
        return Ok(());
    };
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let remote = backup_health::sanitize(url.trim());
    let endpoint = backup_health::endpoint_key(url);
    let mut kept = stored(&tx)?;
    kept.retain(|record| !record.is_for(scope, &endpoint, &remote));
    kept.insert(
        0,
        Kept {
            contact: RemoteContact {
                remote,
                credential_source: source,
                at: Utc::now().to_rfc3339(),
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
