//! Credential handling for the git backup remote.
//!
//! Policy (backup redesign §3.7): tokens must never live in URLs on disk
//! (`.git/config`, SQLite settings). Credentials embedded in a remote URL are
//! extracted into the OS keychain and injected into git at call time through
//! a static askpass script that only echoes environment variables.

use anyhow::{Context, Result};
use std::path::PathBuf;

use super::backup_identity::{CredentialObserver, CredentialSource};
use super::central_repo;

const KEYRING_SERVICE: &str = "skills-manager-git-backup";

/// Environment variable names consumed by the askpass script. The script
/// itself contains no secrets — it just echoes these back to git.
const ENV_USERNAME: &str = "SKILLS_MANAGER_ASKPASS_USERNAME";
const ENV_PASSWORD: &str = "SKILLS_MANAGER_ASKPASS_PASSWORD";
/// File the askpass script and the trace helper note their calls in, when set
/// (see `backup_identity`). Only the word for each call is written.
pub(crate) const ENV_CREDENTIAL_TRACE: &str = "SKILLS_MANAGER_CREDENTIAL_TRACE";

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct RemoteCredential {
    pub username: String,
    pub password: String,
}

/// Split userinfo credentials out of an http(s) URL.
///
/// Returns the extracted credential plus the sanitized URL (no userinfo).
/// `None` when the URL is not http(s) or carries no userinfo. A token-only
/// form (`https://TOKEN@host/...`) is kept faithful: username = token,
/// password = empty — exactly what git derived from the embedded URL.
pub fn split_credentials_from_url(url: &str) -> Option<(RemoteCredential, String)> {
    let trimmed = url.trim();
    let lower = trimmed.to_lowercase();
    if !lower.starts_with("https://") && !lower.starts_with("http://") {
        return None;
    }
    let scheme_end = trimmed.find("://")? + 3;
    let rest = &trimmed[scheme_end..];
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];

    let at_pos = authority.rfind('@')?;
    let userinfo = &authority[..at_pos];
    let host_part = &authority[at_pos + 1..];

    let (raw_user, raw_pass) = match userinfo.split_once(':') {
        Some((u, p)) => (u, p),
        None => (userinfo, ""),
    };
    let decode = |s: &str| {
        urlencoding::decode(s)
            .map(|c| c.into_owned())
            .unwrap_or_else(|_| s.to_string())
    };

    let sanitized = format!(
        "{}{}{}",
        &trimmed[..scheme_end],
        host_part,
        &rest[authority_end..]
    );
    Some((
        RemoteCredential {
            username: decode(raw_user),
            password: decode(raw_pass),
        },
        sanitized,
    ))
}

/// Host (including port, if any) of an http(s) URL with userinfo stripped.
/// Used as the keychain account key.
pub fn https_host(url: &str) -> Option<String> {
    let trimmed = url.trim();
    let lower = trimmed.to_lowercase();
    if !lower.starts_with("https://") && !lower.starts_with("http://") {
        return None;
    }
    let scheme_end = trimmed.find("://")? + 3;
    let rest = &trimmed[scheme_end..];
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let host = match authority.rfind('@') {
        Some(at) => &authority[at + 1..],
        None => authority,
    };
    if host.is_empty() {
        return None;
    }
    Some(host.to_ascii_lowercase())
}

/// Move credentials embedded in a remote `url` into the OS keychain and
/// return the URL to save, use and show, which carries none.
///
/// Every way a remote URL is set up (the desktop app, the CLI's `git
/// set-remote` and `git clone`) passes through here, so no `.git/config`
/// receives a secret (sm-2eo.6). The CLI's commands come through
/// `commands::git_backup::with_url_credentials`, which also puts the host's
/// previous credential back when the command fails (24f74cd). A URL whose
/// secret cannot be taken out is refused instead of being saved as it is: a
/// fragment, a query parameter that names a credential, a password in a URL
/// other than http(s), a `file://` URI with a user name, a query or a
/// fragment, or an http(s) credential the keychain cannot take (e.g. Linux
/// without a secret service). An SSH user name and a query that
/// only routes the request stay: the transport needs them, and they are left
/// out wherever the URL is shown.
pub fn move_url_credentials_to_keychain(url: &str) -> Result<String> {
    move_url_credentials_with(url, store_credential)
}

pub(crate) fn move_url_credentials_with(
    url: &str,
    store: impl FnOnce(&str, &RemoteCredential) -> Result<()>,
) -> Result<String> {
    let url = url.trim();
    let lower = url.to_ascii_lowercase();
    if lower.starts_with("file://") {
        refuse_file_uri_extras(url)?;
        return Ok(url.to_string());
    }
    if lower.contains("://") {
        if url.contains('#') {
            anyhow::bail!(
                "Remote URLs with a fragment (#...) are not supported: it can carry a secret \
                 that would be saved in plain text. Remove that part."
            );
        }
        if let Some((_, query)) = url.split_once('?') {
            if query.split('&').any(query_part_carries_secret) {
                anyhow::bail!(
                    "This remote URL's query carries what looks like a credential, which \
                     would be saved in plain text. Remove it and sign in with a token or a \
                     git credential helper instead."
                );
            }
        }
        let authority = url
            .split_once("://")
            .map_or("", |(_, rest)| rest.split(['/', '?']).next().unwrap_or_default());
        let embeds_password = authority
            .rsplit_once('@')
            .is_some_and(|(userinfo, _)| userinfo.contains(':'));
        if embeds_password && !lower.starts_with("https://") && !lower.starts_with("http://") {
            anyhow::bail!(
                "This remote URL carries a password, which Skills Manager can keep only for \
                 https:// remotes. Remove it and sign in with an SSH key instead."
            );
        }
    }
    let Some((cred, sanitized)) = split_credentials_from_url(url) else {
        return Ok(url.to_string());
    };
    let Some(host) = https_host(&sanitized) else {
        anyhow::bail!("This remote URL carries a credential but names no host.");
    };
    store(&host, &cred).map_err(|e| {
        anyhow::anyhow!(
            "Could not keep the credential from this remote URL in the system keychain \
             ({e:#}). Make a keychain available, or remove the credential from the URL and \
             sign in with a git credential helper."
        )
    })?;
    Ok(sanitized)
}

/// Refuses a `file://` URI with a user name, a query or a fragment. Git reads
/// the folder it names directly and has no use for any of them, so each can
/// only be a secret that `.git/config` and the settings would keep in plain
/// text (sm-1pg.3 A4). `file:///C:/...`, `file:///tmp/...`,
/// `file://localhost/...` and `file://server/share/...` stay as they are.
fn refuse_file_uri_extras(url: &str) -> Result<()> {
    let rest = &url["file://".len()..];
    let authority = rest.split('/').next().unwrap_or_default();
    if authority.contains('@') {
        anyhow::bail!(
            "This file:// remote URL names a user or a password, which would be saved in plain \
             text. Remove the part before '@'."
        );
    }
    if url.contains('?') {
        anyhow::bail!(
            "file:// remote URLs with a query (?...) are not supported: it can carry a secret \
             that would be saved in plain text. Remove that part."
        );
    }
    if url.contains('#') {
        anyhow::bail!(
            "file:// remote URLs with a fragment (#...) are not supported: it can carry a \
             secret that would be saved in plain text. Remove that part."
        );
    }
    Ok(())
}

/// Whether one `name=value` part of a URL query looks like it carries a
/// credential rather than routing the request (`?repo=skills` does not).
/// A part without a name is refused too: it can only be a bare token.
fn query_part_carries_secret(part: &str) -> bool {
    if part.is_empty() {
        return false;
    }
    let Some((name, _)) = part.split_once('=') else {
        return true;
    };
    let name = urlencoding::decode(name)
        .map(|name| name.into_owned())
        .unwrap_or_else(|_| name.to_string())
        .to_ascii_lowercase();
    const NAMES: [&str; 6] = ["key", "sig", "pass", "pwd", "code", "jwt"];
    const PARTS: [&str; 11] = [
        "token", "secret", "passw", "signature", "auth", "credential", "apikey", "api_key",
        "api-key", "access_key", "session",
    ];
    const PREFIXES: [&str; 3] = ["x-amz-", "x-goog-", "x-ms-"];
    name.is_empty()
        || NAMES.contains(&name.as_str())
        || PARTS.iter().any(|part| name.contains(part))
        || PREFIXES.iter().any(|prefix| name.starts_with(prefix))
}

fn keyring_entry(host: &str) -> Result<keyring::Entry> {
    // Tests get the mock even when they never ask for it: a test such as
    // `clone_into_unlocked_failure_redacts_credentials_in_url` stores a token,
    // and under nextest no earlier test in its process has installed the mock,
    // so the token would land in the developer's real keychain.
    #[cfg(test)]
    use_mock_keyring();
    keyring::Entry::new(KEYRING_SERVICE, host).context("Failed to open keychain entry")
}

pub fn store_credential(host: &str, cred: &RemoteCredential) -> Result<()> {
    let payload = serde_json::to_string(cred)?;
    keyring_entry(host)?
        .set_password(&payload)
        .with_context(|| format!("Failed to store git credential for {host} in OS keychain"))?;
    log::info!("git credentials: stored credential for {host} in OS keychain");
    Ok(())
}

pub fn load_credential(host: &str) -> Result<Option<RemoteCredential>> {
    #[cfg(test)]
    if let Some(cred) = test_credential(host) {
        return Ok(Some(cred));
    }
    match keyring_entry(host)?.get_password() {
        Ok(payload) => Ok(Some(serde_json::from_str(&payload).with_context(|| {
            format!("Corrupted keychain entry for {host}")
        })?)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(e) => Err(e).with_context(|| format!("Failed to read git credential for {host}")),
    }
}

pub fn delete_credential(host: &str) -> Result<()> {
    match keyring_entry(host)?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => {
            log::info!("git credentials: removed credential for {host}");
            Ok(())
        }
        Err(e) => Err(e).with_context(|| format!("Failed to delete git credential for {host}")),
    }
}

/// The keychain calls that moving a URL's credential makes and undoes. A
/// trait so a test can see what was stored and put back: keyring's mock
/// keeps nothing between entries.
pub(crate) trait Keychain {
    fn load(&self, host: &str) -> Result<Option<RemoteCredential>>;
    fn store(&self, host: &str, cred: &RemoteCredential) -> Result<()>;
    fn delete(&self, host: &str) -> Result<()>;
}

/// The OS keychain, through [`load_credential`], [`store_credential`] and
/// [`delete_credential`].
pub(crate) struct SystemKeychain;

impl Keychain for SystemKeychain {
    fn load(&self, host: &str) -> Result<Option<RemoteCredential>> {
        load_credential(host)
    }

    fn store(&self, host: &str, cred: &RemoteCredential) -> Result<()> {
        store_credential(host, cred)
    }

    fn delete(&self, host: &str) -> Result<()> {
        delete_credential(host)
    }
}

/// Attach a credentials callback to libgit2 network operations against `url`.
///
/// Sources, in order: the credential this app stored in the OS keychain for the
/// host, then the user's git credential helper (osxkeychain, Git Credential
/// Manager, libsecret) — the same place system git would have looked — then an
/// ssh-agent key for ssh remotes.
///
/// The helper fallback is the one that matters for skill sources. The keychain
/// only holds hosts this app connected itself, which in practice means the
/// backup remote; a skill living on a private GitLab or Gitea has no entry
/// there and would still fail with a keychain-only callback.
///
/// Without any callback libgit2 reports "no callback set" (#379). A desktop
/// launch hits that whenever the system-git attempt fails first: a GUI process
/// has a leaner PATH than a shell and cannot prompt, so it falls through to
/// libgit2 — which is why the same skill checks fine from the CLI.
///
/// Each source is offered once. libgit2 re-invokes this callback after every
/// rejection, so a source that answers unconditionally would spin forever.
/// The observer names the source offered last once the operation ends.
pub fn install_git2_credentials(callbacks: &mut git2::RemoteCallbacks<'_>) -> CredentialObserver {
    install_observed_git2_credentials(callbacks, Git2Auth::new("check for updates again"))
}

/// What a libgit2 credentials callback may offer, and how it talks to the user.
pub struct Git2Auth {
    /// The repository whose own config may name a credential helper, as
    /// system git would read it there.
    pub repo_dir: Option<PathBuf>,
    /// Offer this app's stored token first. Off for the one retry made after
    /// the host refused it, so only the user's own sources answer.
    pub offer_stored: bool,
    /// Ends the message shown when no source has an answer.
    pub retry: &'static str,
}

impl Git2Auth {
    pub fn new(retry: &'static str) -> Self {
        Self {
            repo_dir: None,
            offer_stored: true,
            retry,
        }
    }
}

/// [`install_git2_credentials`] with `auth`. The observer reports `none` if
/// the remote never asked.
pub fn install_observed_git2_credentials(
    callbacks: &mut git2::RemoteCallbacks<'_>,
    auth: Git2Auth,
) -> CredentialObserver {
    let Git2Auth {
        repo_dir,
        offer_stored,
        retry,
    } = auth;
    let mut offers = Git2Offers {
        tried_stored: !offer_stored,
        ..Git2Offers::default()
    };
    let mut tried_default = false;
    let observer = CredentialObserver::default();
    let observed = observer.clone();

    callbacks.credentials(move |url, username_from_url, allowed| {
        // The keychain is read only here, for the URL libgit2 is talking to:
        // libgit2 asks solely when the remote demands credentials, and almost
        // every skill source is a public repository that never will. Reading
        // eagerly would touch the keychain on every update check for nothing,
        // and on macOS each unsigned build that does so raises a prompt.
        let host = https_host(url);
        let stored = || {
            let cred = load_credential(host.as_deref()?).ok().flatten()?;
            for secret in credential_secrets(&cred.username, &cred.password) {
                observed.offered_secret(&secret);
            }
            Some(git2::Cred::userpass_plaintext(&cred.username, &cred.password))
        };
        let helper = || {
            let config = git2_helper_config(repo_dir.as_deref())?;
            let (username, password) = git2::CredentialHelper::new(url)
                .config(&config)
                .username(username_from_url)
                .execute()?;
            for secret in credential_secrets(&username, &password) {
                observed.offered_secret(&secret);
            }
            git2::Cred::userpass_plaintext(&username, &password).ok()
        };
        if let Some((source, cred)) = offers.next(allowed, username_from_url, stored, helper) {
            observed.offered(source);
            return cred;
        }
        // Offered once, like every other source: libgit2 asks again after a refusal.
        if allowed.contains(git2::CredentialType::DEFAULT) && !tried_default {
            tried_default = true;
            // The system's own sign-in (Negotiate/NTLM): outside this app.
            observed.offered(CredentialSource::CredentialHelper);
            return git2::Cred::default();
        }
        let host_label = host.unwrap_or_else(|| "this remote".to_string());
        // Phrased for the user, not for libgit2: this string reaches the UI.
        Err(git2::Error::from_str(&format!(
            "Authentication failed: no credentials available for {host_label}. \
             Sign in to that host with git (for example `gh auth setup-git` for \
             GitHub), then {retry}."
        )))
    });
    observer
}

/// The git configuration libgit2 reads credential helpers from: the
/// repository's, which includes the user's and the system's, as system git
/// reads it there.
#[cfg(not(test))]
fn git2_helper_config(repo_dir: Option<&std::path::Path>) -> Option<git2::Config> {
    repo_dir
        .and_then(|dir| git2::Repository::open(dir).ok())
        .and_then(|repo| repo.config().ok())
        .or_else(|| git2::Config::open_default().ok())
}

/// Tests see only a configuration they name and the repository's own file,
/// never the developer's helpers.
#[cfg(test)]
fn git2_helper_config(repo_dir: Option<&std::path::Path>) -> Option<git2::Config> {
    let named = TEST_GIT2_HELPER_CONFIG
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let local = repo_dir
        .and_then(|dir| git2::Repository::open(dir).ok())
        .map(|repo| repo.path().join("config"))
        .filter(|path| path.exists());
    if named.is_none() && local.is_none() {
        return None;
    }
    let mut config = git2::Config::new().ok()?;
    if let Some(path) = named {
        config.add_file(&path, git2::ConfigLevel::Global, false).ok()?;
    }
    if let Some(path) = local {
        config.add_file(&path, git2::ConfigLevel::Local, false).ok()?;
    }
    Some(config)
}

#[cfg(test)]
static TEST_GIT2_HELPER_CONFIG: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

#[cfg(test)]
pub(crate) fn set_test_git2_helper_config(path: Option<PathBuf>) {
    *TEST_GIT2_HELPER_CONFIG
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = path;
}

/// The sources libgit2 is offered, in order: the credential this app stored,
/// the git credential helper, then an SSH agent key. Each is offered once.
#[derive(Default)]
struct Git2Offers {
    tried_stored: bool,
    tried_helper: bool,
    tried_agent: bool,
}

impl Git2Offers {
    /// The next untried source that has an answer, or `None` when none is left.
    fn next(
        &mut self,
        allowed: git2::CredentialType,
        username_from_url: Option<&str>,
        stored: impl FnOnce() -> Option<Result<git2::Cred, git2::Error>>,
        helper: impl FnOnce() -> Option<git2::Cred>,
    ) -> Option<(CredentialSource, Result<git2::Cred, git2::Error>)> {
        if allowed.contains(git2::CredentialType::USER_PASS_PLAINTEXT) {
            if !self.tried_stored {
                self.tried_stored = true;
                if let Some(cred) = stored() {
                    return Some((CredentialSource::StoredToken, cred));
                }
            }
            if !self.tried_helper {
                self.tried_helper = true;
                if let Some(cred) = helper() {
                    return Some((CredentialSource::CredentialHelper, Ok(cred)));
                }
            }
        }
        if allowed.contains(git2::CredentialType::SSH_KEY) && !self.tried_agent {
            self.tried_agent = true;
            if let Some(user) = username_from_url {
                return Some((
                    CredentialSource::SshAgent,
                    git2::Cred::ssh_key_from_agent(user),
                ));
            }
        }
        None
    }
}

/// The askpass script git invokes for username/password prompts. Static
/// content, no secrets — safe on disk. Git for Windows executes shebang
/// scripts through its bundled sh, so a single POSIX script covers all
/// platforms. The trace line notes only that it was asked, never the answer.
const ASKPASS_SCRIPT: &str = "#!/bin/sh\n\
# Managed by Skills Manager. Supplies git credentials from the environment.\n\
[ -z \"${SKILLS_MANAGER_CREDENTIAL_TRACE}\" ] || printf 'askpass\\n' >> \"${SKILLS_MANAGER_CREDENTIAL_TRACE}\" 2>/dev/null\n\
case \"$1\" in\n\
  *[Uu]sername*) printf '%s\\n' \"${SKILLS_MANAGER_ASKPASS_USERNAME}\" ;;\n\
  *) printf '%s\\n' \"${SKILLS_MANAGER_ASKPASS_PASSWORD}\" ;;\n\
esac\n";

fn askpass_script_path() -> PathBuf {
    central_repo::base_dir().join("git-askpass.sh")
}

fn ensure_askpass_script() -> Result<PathBuf> {
    let path = askpass_script_path();
    let up_to_date = std::fs::read_to_string(&path)
        .map(|current| current == ASKPASS_SCRIPT)
        .unwrap_or(false);
    if !up_to_date {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&path, ASKPASS_SCRIPT).context("Failed to write askpass script")?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(path)
}

/// What one system git command against a remote is given to authenticate.
pub(crate) struct SystemGitAuth {
    pub env: Vec<(String, String)>,
    /// The values offered, to keep out of anything written or shown.
    pub secrets: Vec<String>,
}

/// Environment for one system git command against `url`.
///
/// When `offer_stored` and the host has a stored credential, git gets it
/// through askpass and every configured credential helper is cleared for this
/// command only, so the stored token outranks them as it does in libgit2
/// (owner decision, 2026-12-09). An empty `credential.helper` clears the list
/// built so far, and git reads command-scope config after every file, so
/// helpers set for a URL are cleared too. No git config file is written.
/// `extra_helpers` go after the clearing, so they are asked last.
pub(crate) fn system_git_auth(
    url: &str,
    offer_stored: bool,
    extra_helpers: &[&str],
) -> SystemGitAuth {
    let mut env = if offer_stored {
        stored_credential_env(url)
    } else {
        Vec::new()
    };
    let offers_stored = !env.is_empty();
    let secrets = offered_secrets(&env);
    let mut config = Vec::new();
    if offers_stored {
        config.push(("credential.helper", ""));
    }
    config.extend(
        extra_helpers
            .iter()
            .map(|helper| ("credential.helper", *helper)),
    );
    let scoped = command_scope_config(&env, &config);
    env.extend(scoped);
    SystemGitAuth { env, secrets }
}

/// The credential values an environment built here hands to askpass.
pub(crate) fn offered_secrets(env: &[(String, String)]) -> Vec<String> {
    let value = |name: &str| {
        env.iter()
            .rev()
            .find(|(key, _)| key == name)
            .map_or("", |(_, value)| value.as_str())
    };
    credential_secrets(value(ENV_USERNAME), value(ENV_PASSWORD))
}

/// A login shorter than this stays in messages: it is not a secret, and it
/// cannot be told apart from the words around it.
const MIN_SCRUBBED_LOGIN_LEN: usize = 4;

/// The values of a credential to keep out of anything written or shown: the
/// password whatever its length, and the username when it is the token
/// itself (no password) or long enough to tell apart from ordinary words.
pub(crate) fn credential_secrets(username: &str, password: &str) -> Vec<String> {
    let mut secrets = Vec::new();
    if !password.is_empty() {
        secrets.push(password.to_string());
    }
    if password.is_empty() || username.chars().count() >= MIN_SCRUBBED_LOGIN_LEN {
        secrets.push(username.to_string());
    }
    secrets.retain(|secret| !secret.is_empty());
    secrets
}

/// `text` with each of `secrets`, plain or percent-encoded, replaced by `***`.
pub(crate) fn scrub_secrets(text: &str, secrets: &[String]) -> String {
    let mut secrets: Vec<&str> = secrets
        .iter()
        .map(String::as_str)
        .filter(|secret| !secret.is_empty())
        .collect();
    // A longer secret first, so one that contains another goes whole.
    secrets.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
    let mut scrubbed = text.to_string();
    for secret in secrets {
        scrubbed = scrubbed.replace(secret, "***");
        let encoded = urlencoding::encode(secret);
        if encoded != secret {
            scrubbed = scrubbed.replace(encoded.as_ref(), "***");
        }
    }
    scrubbed
}

/// `GIT_CONFIG_COUNT` entries for a child git, which reads them after every
/// config file. They follow the entries the command already carries: those
/// in `command_env`, or else those this process passes down. A count git
/// would refuse (not a number, or naming a key or value that is missing) is
/// replaced, since git ignores no part of it and would fail the command.
pub(crate) fn command_scope_config(
    command_env: &[(String, String)],
    entries: &[(&str, &str)],
) -> Vec<(String, String)> {
    if entries.is_empty() {
        return Vec::new();
    }
    let lookup = |key: &str| {
        command_env
            .iter()
            .rev()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.clone())
            .or_else(|| std::env::var(key).ok())
    };
    let carried = lookup("GIT_CONFIG_COUNT")
        .and_then(|count| count.trim().parse::<usize>().ok())
        .filter(|&count| {
            (0..count).all(|i| {
                lookup(&format!("GIT_CONFIG_KEY_{i}")).is_some()
                    && lookup(&format!("GIT_CONFIG_VALUE_{i}")).is_some()
            })
        })
        .filter(|count| count.checked_add(entries.len()).is_some())
        .unwrap_or(0);
    let mut env = vec![(
        "GIT_CONFIG_COUNT".to_string(),
        (carried + entries.len()).to_string(),
    )];
    for (offset, (key, value)) in entries.iter().enumerate() {
        let index = carried + offset;
        env.push((format!("GIT_CONFIG_KEY_{index}"), key.to_string()));
        env.push((format!("GIT_CONFIG_VALUE_{index}"), value.to_string()));
    }
    env
}

/// Whether this app holds a credential for `url`'s host. A URL that embeds
/// its own is sent with that one, so the stored token is not offered.
pub(crate) fn has_stored_credential(url: &str) -> bool {
    if split_credentials_from_url(url).is_some() {
        return false;
    }
    https_host(url).is_some_and(|host| matches!(load_credential(&host), Ok(Some(_))))
}

/// The askpass environment carrying the stored credential for `url`'s host.
fn stored_credential_env(url: &str) -> Vec<(String, String)> {
    let Some(host) = https_host(url) else {
        return Vec::new();
    };
    if split_credentials_from_url(url).is_some() {
        return Vec::new();
    }
    let cred = match load_credential(&host) {
        Ok(Some(cred)) => cred,
        Ok(None) => return Vec::new(),
        Err(e) => {
            log::warn!("git credentials: keychain lookup failed for {host}: {e:#}");
            return Vec::new();
        }
    };
    let script = match ensure_askpass_script() {
        Ok(path) => path,
        Err(e) => {
            log::warn!("git credentials: could not prepare askpass script: {e:#}");
            return Vec::new();
        }
    };
    vec![
        (
            "GIT_ASKPASS".to_string(),
            script.to_string_lossy().to_string(),
        ),
        (ENV_USERNAME.to_string(), cred.username),
        (ENV_PASSWORD.to_string(), cred.password),
        ("GIT_TERMINAL_PROMPT".to_string(), "0".to_string()),
    ]
}

/// Route all keyring access in this test process to keyring's in-memory mock
/// store, so tests never touch the developer's real OS keychain.
#[cfg(test)]
pub(crate) fn use_mock_keyring() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        keyring::set_default_credential_builder(keyring::mock::default_credential_builder());
    });
}

/// Stored credentials for tests, keyed by host. The keyring mock keeps nothing
/// between entries, so a test that needs a stored credential sets one here.
#[cfg(test)]
static TEST_CREDENTIALS: std::sync::Mutex<std::collections::BTreeMap<String, RemoteCredential>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

#[cfg(test)]
pub(crate) fn set_test_credential(host: &str, cred: Option<RemoteCredential>) {
    let mut credentials = TEST_CREDENTIALS.lock().unwrap_or_else(|e| e.into_inner());
    match cred {
        Some(cred) => credentials.insert(host.to_string(), cred),
        None => credentials.remove(host),
    };
}

#[cfg(test)]
fn test_credential(host: &str) -> Option<RemoteCredential> {
    TEST_CREDENTIALS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(host)
        .cloned()
}

#[cfg(test)]
mod tests {
    /// The regression #379 reports: libgit2 got `None` for callbacks and
    /// answered "no callback set", which reached the user verbatim.
    ///
    /// Uses a host this app never stores credentials for, so it exercises the
    /// helper fallback and the final message without reading the app's own
    /// keychain entry — a test binary is unsigned and reading that entry would
    /// block on a macOS authorization prompt.
    #[test]
    #[ignore = "hits the network"]
    fn libgit2_is_given_a_credentials_callback() {
        let dir = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init_bare(dir.path()).unwrap();
        let url = "https://gitlab.com/skills-manager-no-such-owner/nope.git";
        let mut remote = repo.remote_anonymous(url).unwrap();
        let mut callbacks = git2::RemoteCallbacks::new();
        install_git2_credentials(&mut callbacks);

        // RemoteConnection is not Debug, so unwrap the error by hand.
        let msg = match remote.connect_auth(git2::Direction::Fetch, Some(callbacks), None) {
            Ok(_) => panic!("a private remote must not connect anonymously"),
            Err(e) => e.to_string(),
        };

        assert!(
            !msg.contains("no callback set"),
            "libgit2 still has no credentials callback: {msg}"
        );
    }

    use super::*;

    #[test]
    fn split_extracts_user_and_password() {
        let (cred, sanitized) =
            split_credentials_from_url("https://alice:s3cret@github.com/acme/repo.git").unwrap();
        assert_eq!(cred.username, "alice");
        assert_eq!(cred.password, "s3cret");
        assert_eq!(sanitized, "https://github.com/acme/repo.git");
    }

    #[test]
    fn split_extracts_token_only_form() {
        let (cred, sanitized) =
            split_credentials_from_url("https://ghp_token123@github.com/acme/repo.git").unwrap();
        assert_eq!(cred.username, "ghp_token123");
        assert_eq!(cred.password, "");
        assert_eq!(sanitized, "https://github.com/acme/repo.git");
    }

    #[test]
    fn split_decodes_percent_encoding() {
        let (cred, _) =
            split_credentials_from_url("https://user:p%40ss%2Fword@example.com/r.git").unwrap();
        assert_eq!(cred.password, "p@ss/word");
    }

    #[test]
    fn split_none_without_userinfo() {
        assert!(split_credentials_from_url("https://github.com/acme/repo.git").is_none());
    }

    #[test]
    fn split_none_for_ssh() {
        assert!(split_credentials_from_url("git@github.com:acme/repo.git").is_none());
        assert!(split_credentials_from_url("ssh://git@github.com/acme/repo.git").is_none());
    }

    #[test]
    fn split_keeps_port_and_path() {
        let (_, sanitized) =
            split_credentials_from_url("https://u:p@gitlab.example.com:8443/g/r.git").unwrap();
        assert_eq!(sanitized, "https://gitlab.example.com:8443/g/r.git");
    }

    #[test]
    fn https_host_strips_userinfo_and_lowercases() {
        assert_eq!(
            https_host("https://u:p@GitHub.com/acme/repo.git").as_deref(),
            Some("github.com")
        );
        assert_eq!(
            https_host("https://gitlab.example.com:8443/g/r.git").as_deref(),
            Some("gitlab.example.com:8443")
        );
        assert_eq!(https_host("git@github.com:acme/repo.git"), None);
    }

    #[test]
    fn askpass_script_answers_by_prompt() {
        // Verify the script routes "Username"/"Password" prompts to the right
        // environment variable — the contract git relies on.
        assert!(ASKPASS_SCRIPT.contains("*[Uu]sername*"));
        assert!(ASKPASS_SCRIPT.contains(ENV_USERNAME));
        assert!(ASKPASS_SCRIPT.contains(ENV_PASSWORD));
        // No secrets baked into the script itself.
        assert!(!ASKPASS_SCRIPT.contains("token"));
        // It notes its calls where backup_identity reads them, and only the word.
        assert!(ASKPASS_SCRIPT.contains(&format!("\"${{{ENV_CREDENTIAL_TRACE}}}\"")));
        assert!(ASKPASS_SCRIPT.contains("printf 'askpass\\n' >>"));
    }

    fn config_entries(env: &[(String, String)]) -> Vec<(String, String)> {
        let value = |key: &str| {
            env.iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.clone())
                .unwrap_or_default()
        };
        let count: usize = value("GIT_CONFIG_COUNT").parse().unwrap_or(0);
        (0..count)
            .filter(|i| env.iter().any(|(k, _)| *k == format!("GIT_CONFIG_KEY_{i}")))
            .map(|i| {
                (
                    value(&format!("GIT_CONFIG_KEY_{i}")),
                    value(&format!("GIT_CONFIG_VALUE_{i}")),
                )
            })
            .collect()
    }

    #[test]
    fn a_stored_credential_clears_every_helper_for_that_command_only() {
        use_mock_keyring();
        let _lock = central_repo::test_base_dir_lock();
        let base = tempfile::tempdir().unwrap();
        central_repo::set_test_base_dir_override(Some(base.path().to_path_buf()));
        let host = "stored-precedence.invalid";
        set_test_credential(
            host,
            Some(RemoteCredential {
                username: "app-user".into(),
                password: "app-pass".into(),
            }),
        );
        let url = format!("https://{host}/owner/repo.git");

        let auth = system_git_auth(&url, true, &["!trace"]);
        assert_eq!(
            config_entries(&auth.env),
            vec![
                ("credential.helper".to_string(), String::new()),
                ("credential.helper".to_string(), "!trace".to_string()),
            ],
            "the reset must come before the appended helper"
        );
        assert!(auth.env.iter().any(|(k, _)| k == "GIT_ASKPASS"));
        assert_eq!(
            config_entries(&system_git_auth(&url, true, &[]).env).len(),
            1
        );

        // Without the offer, the user's helpers stay in charge.
        let helpers_only = system_git_auth(&url, false, &["!trace"]);
        assert_eq!(
            config_entries(&helpers_only.env),
            vec![("credential.helper".to_string(), "!trace".to_string())]
        );
        assert!(!helpers_only.env.iter().any(|(k, _)| k == "GIT_ASKPASS"));

        // No stored credential: nothing changes for git.
        assert!(
            system_git_auth("https://no-stored.invalid/r.git", true, &[])
                .env
                .is_empty()
        );
        set_test_credential(host, None);
        central_repo::set_test_base_dir_override(None);
    }

    #[test]
    fn libgit2_is_offered_the_stored_token_then_the_helper_then_the_agent() {
        use git2::CredentialType as Allowed;
        let userpass = || Some(git2::Cred::userpass_plaintext("u", "p"));
        let mut offers = Git2Offers::default();

        let first = offers.next(Allowed::USER_PASS_PLAINTEXT, None, userpass, || None);
        assert_eq!(first.map(|(s, _)| s), Some(CredentialSource::StoredToken));
        // libgit2 asks again after a rejection: the helper is next.
        let second = offers.next(Allowed::USER_PASS_PLAINTEXT, None, userpass, || {
            git2::Cred::userpass_plaintext("h", "p").ok()
        });
        assert_eq!(
            second.map(|(s, _)| s),
            Some(CredentialSource::CredentialHelper)
        );
        let third = offers.next(
            Allowed::USER_PASS_PLAINTEXT | Allowed::SSH_KEY,
            Some("git"),
            userpass,
            || None,
        );
        let (source, cred) = third.expect("the agent key is offered last");
        assert_eq!(source, CredentialSource::SshAgent);
        assert!(
            cred.is_ok(),
            "an agent credential is built without contacting the agent"
        );
        assert!(offers
            .next(Allowed::all(), Some("git"), userpass, || None)
            .is_none());

        // Sources with no answer are skipped, and an SSH-only remote goes to the agent.
        let mut ssh = Git2Offers::default();
        let offered = ssh.next(Allowed::SSH_KEY, Some("git"), userpass, || None);
        assert_eq!(offered.map(|(s, _)| s), Some(CredentialSource::SshAgent));
        let mut nothing = Git2Offers::default();
        assert!(nothing
            .next(Allowed::USER_PASS_PLAINTEXT, None, || None, || None)
            .is_none());
    }

    #[test]
    fn command_scope_config_follows_entries_the_parent_already_passes() {
        // The probe child processes run with this variable set by their parent;
        // this test only reads the current value.
        let inherited: usize = std::env::var("GIT_CONFIG_COUNT")
            .ok()
            .and_then(|n| n.parse().ok())
            .filter(|&count| {
                (0..count).all(|i| {
                    std::env::var_os(format!("GIT_CONFIG_KEY_{i}")).is_some()
                        && std::env::var_os(format!("GIT_CONFIG_VALUE_{i}")).is_some()
                })
            })
            .unwrap_or(0);
        let env = command_scope_config(&[], &[("a.b", "1"), ("c.d", "")]);
        assert_eq!(
            env[0],
            ("GIT_CONFIG_COUNT".to_string(), (inherited + 2).to_string())
        );
        assert_eq!(
            env[1],
            (format!("GIT_CONFIG_KEY_{inherited}"), "a.b".to_string())
        );
        assert_eq!(
            env[4],
            (format!("GIT_CONFIG_VALUE_{}", inherited + 1), String::new())
        );
        assert!(command_scope_config(&[], &[]).is_empty());
    }

    #[test]
    fn command_scope_config_follows_the_command_own_entries_and_replaces_a_bad_count() {
        let pair = |key: &str, value: &str| (key.to_string(), value.to_string());
        let command = [
            pair("GIT_CONFIG_COUNT", "2"),
            pair("GIT_CONFIG_KEY_0", "core.fileMode"),
            pair("GIT_CONFIG_VALUE_0", "false"),
            pair("GIT_CONFIG_KEY_1", "http.sslVerify"),
            pair("GIT_CONFIG_VALUE_1", "true"),
        ];
        let env = command_scope_config(&command, &[("credential.helper", "")]);
        assert_eq!(
            env,
            vec![
                pair("GIT_CONFIG_COUNT", "3"),
                pair("GIT_CONFIG_KEY_2", "credential.helper"),
                pair("GIT_CONFIG_VALUE_2", ""),
            ]
        );

        // Git refuses these counts outright; the command gets a count it accepts.
        for count in ["two", "", "-1", "3", "18446744073709551615"] {
            let command = [
                pair("GIT_CONFIG_COUNT", count),
                pair("GIT_CONFIG_KEY_0", "core.fileMode"),
                pair("GIT_CONFIG_VALUE_0", "false"),
            ];
            let env = command_scope_config(&command, &[("credential.helper", "")]);
            assert_eq!(env[0], pair("GIT_CONFIG_COUNT", "1"), "count {count:?}");
            assert_eq!(env[1], pair("GIT_CONFIG_KEY_0", "credential.helper"));
        }
    }

    #[test]
    fn a_child_git_accepts_the_composed_config() {
        let dir = tempfile::tempdir().unwrap();
        let pair = |key: &str, value: &str| (key.to_string(), value.to_string());
        let command = vec![
            pair("GIT_CONFIG_COUNT", "1"),
            pair("GIT_CONFIG_KEY_0", "sm.first"),
            pair("GIT_CONFIG_VALUE_0", "one"),
        ];
        let mut env = command.clone();
        env.extend(command_scope_config(&command, &[("sm.second", "two")]));
        let output = super::super::git_command::git_command()
            .arg("-C")
            .arg(dir.path())
            .args(["config", "--get-regexp", "^sm\\."])
            .env_remove("GIT_CONFIG_PARAMETERS")
            .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "sm.first one\nsm.second two\n"
        );
    }

    #[test]
    fn offered_secrets_are_scrubbed_plain_and_encoded_whatever_their_length() {
        let secrets = vec![
            "sm-token-91c2".to_string(),
            "p@ss/word".to_string(),
            "q7".to_string(),
            String::new(),
        ];
        let text = "remote: bad token sm-token-91c2 for p%40ss%2Fword (q7) and p@ss/word";
        assert_eq!(
            scrub_secrets(text, &secrets),
            "remote: bad token *** for *** (***) and ***"
        );
        assert_eq!(scrub_secrets("nothing here", &secrets), "nothing here");
        let env = vec![
            (ENV_USERNAME.to_string(), "login".to_string()),
            (ENV_PASSWORD.to_string(), "s3".to_string()),
            ("GIT_ASKPASS".to_string(), "/x".to_string()),
        ];
        assert_eq!(offered_secrets(&env), vec!["s3", "login"]);
        // A short login is not a secret; a token offered as the user name is.
        assert_eq!(credential_secrets("al", "tok"), vec!["tok"]);
        assert_eq!(credential_secrets("t9", ""), vec!["t9"]);
        assert!(credential_secrets("", "").is_empty());
    }

    #[test]
    fn an_inherited_count_without_its_value_is_replaced() {
        let pair = |key: &str, value: &str| (key.to_string(), value.to_string());
        let command = [
            pair("GIT_CONFIG_COUNT", "1"),
            pair("GIT_CONFIG_KEY_0", "core.fileMode"),
        ];
        let env = command_scope_config(&command, &[("credential.helper", "")]);
        assert_eq!(env[0], pair("GIT_CONFIG_COUNT", "1"));
        assert_eq!(env[1], pair("GIT_CONFIG_KEY_0", "credential.helper"));
    }

    #[test]
    fn a_remote_url_is_saved_without_any_secret_or_refused() {
        let kept = std::cell::RefCell::new(Vec::new());
        let keep = |host: &str, cred: &RemoteCredential| {
            kept.borrow_mut().push((host.to_string(), cred.password.clone()));
            Ok(())
        };
        assert_eq!(
            move_url_credentials_with("https://alice:sm-tok-1@host.invalid/o/r.git", keep)
                .unwrap(),
            "https://host.invalid/o/r.git"
        );
        assert_eq!(
            kept.borrow().as_slice(),
            [("host.invalid".to_string(), "sm-tok-1".to_string())]
        );
        // A gateway that routes by query keeps its route, and its credential
        // still goes to the keychain.
        assert_eq!(
            move_url_credentials_with("https://alice:sm-tok-5@gw.invalid/git?repo=a", keep)
                .unwrap(),
            "https://gw.invalid/git?repo=a"
        );
        for kept_as_is in [
            "https://host.invalid/o/r.git",
            "https://gw.invalid/git?repo=a",
            "https://gw.invalid/git?repo=b&branch=main",
            "alice@example.com:org/repo.git",
            "ssh://git@host.invalid/o/r.git",
            "ssh://alice@host.invalid/repo.git",
            "/srv/backups/c#/r.git",
        ] {
            assert_eq!(move_url_credentials_with(kept_as_is, keep).unwrap(), kept_as_is);
        }

        for refused in [
            "https://host.invalid/o/r.git?sig=sm-sig-1",
            "https://host.invalid/o/r.git#sm-frag-1",
            "https://alice:sm-tok-2@host.invalid/o/r.git?sig=sm-sig-2",
            "ssh://git:sm-tok-3@host.invalid/o/r.git",
            "https://gw.invalid/git?repo=a&access_token=sm-tok-6",
            "https://gw.invalid/git?private_token=sm-tok-7",
            "https://gw.invalid/git?X-Amz-Signature=sm-sig-3",
            "https://gw.invalid/git?api_key=sm-tok-8",
            "https://gw.invalid/git?sm-tok-9",
        ] {
            let message =
                format!("{:#}", move_url_credentials_with(refused, keep).unwrap_err());
            for secret in ["sm-sig", "sm-frag", "sm-tok", "alice"] {
                assert!(!message.contains(secret), "{secret} in {message}");
            }
        }

        // Without a keychain the URL is refused, never handed back with its token.
        let error = move_url_credentials_with(
            "https://alice:sm-tok-4@host.invalid/o/r.git",
            |_, _| anyhow::bail!("no secret service"),
        )
        .unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("no secret service"), "{message}");
        assert!(!message.contains("sm-tok-4") && !message.contains("alice"), "{message}");
        assert_eq!(kept.borrow().len(), 2);
    }
}
