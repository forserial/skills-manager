use super::http_auth_server::{HttpAuthServer, HIDDEN_REPO, PUBLIC_REPO};
use super::*;
use crate::core::{
    central_repo, git2_engine, git_backup,
    git_credentials::{self, RemoteCredential},
    skill_store::SkillStore,
};
use serde_json::{json, Value};
use std::cell::Cell;
use std::fs;
use std::io::Write as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use CredentialSource as Source;

#[path = "../../cli/backup_status.rs"]
mod backup_status;

const ALL_SOURCES: [Source; 4] = [
    Source::StoredToken,
    Source::CredentialHelper,
    Source::SshAgent,
    Source::None,
];

/// Status fields that existed before this record; JSON output keeps them.
const LEGACY_FIELDS: [&str; 13] = [
    "is_repo",
    "remote_url",
    "branch",
    "has_changes",
    "changed_skill_count",
    "ahead",
    "behind",
    "last_commit",
    "last_commit_time",
    "current_snapshot_tag",
    "restored_from_tag",
    "upstream_health",
    "consecutive_push_failures",
];

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

struct ResetLibrary;

impl Drop for ResetLibrary {
    fn drop(&mut self) {
        central_repo::set_test_base_dir_override(None);
        central_repo::set_test_home_dir_override(None);
        central_repo::set_test_config_path_override(None);
    }
}

/// A library at `base` with one commit, the current one for every path
/// lookup until the next. The caller holds the base-dir lock.
fn library_at(base: &Path) -> PathBuf {
    central_repo::set_test_home_dir_override(Some(base.join("home")));
    central_repo::set_test_config_path_override(Some(base.join("config.json")));
    central_repo::set_test_base_dir_override(Some(base.to_path_buf()));
    let dir = central_repo::skills_dir();
    fs::create_dir_all(&dir).unwrap();
    SkillStore::new(&central_repo::db_path()).unwrap();
    git(&dir, &["init", "-q", "-b", "main"]);
    git(&dir, &["config", "user.name", "Tester"]);
    git(&dir, &["config", "user.email", "test@example.com"]);
    git(&dir, &["commit", "-q", "--allow-empty", "-m", "first"]);
    dir
}

fn with_library(test: impl FnOnce(&Path)) {
    git_credentials::use_mock_keyring();
    let _lock = central_repo::test_base_dir_lock();
    let base = tempfile::tempdir().unwrap();
    let _reset = ResetLibrary;
    test(&library_at(base.path()));
}

fn newest(dir: &Path) -> (Source, bool) {
    let contact = remote_contacts(dir).unwrap().remove(0);
    (contact.credential_source, contact.succeeded)
}

fn settings_text(dir: &Path) -> String {
    let conn = backup_health::connection(dir, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .unwrap()
        .unwrap();
    let mut statement = conn.prepare("SELECT key, value FROM settings").unwrap();
    let rows = statement
        .query_map([], |row| {
            Ok(format!(
                "{}={}",
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?
            ))
        })
        .unwrap();
    rows.map(Result::unwrap).collect::<Vec<_>>().join("\n")
}

// ── unit level ──

#[test]
fn sources_keep_their_names_in_json_and_text() {
    for (source, name) in
        ALL_SOURCES
            .into_iter()
            .zip(["stored_token", "credential_helper", "ssh_agent", "none"])
    {
        assert_eq!(source.as_str(), name);
        assert_eq!(serde_json::to_value(source).unwrap(), json!(name));
        assert_eq!(
            serde_json::from_value::<Source>(json!(name)).unwrap(),
            source
        );
    }
}

#[test]
fn the_trace_names_the_source_that_answered() {
    let source = |text: &str, offers_stored: bool, succeeded: bool| {
        Trace::parse(text).source(offers_stored, succeeded)
    };
    assert_eq!(
        source("askpass\nhelper-store\n", true, true),
        Some(Source::StoredToken)
    );
    assert_eq!(
        source("askpass\nhelper-erase\n", true, false),
        Some(Source::StoredToken)
    );
    // Helpers were cleared and askpass was never asked.
    assert_eq!(source("", true, true), Some(Source::None));
    assert_eq!(source("", true, false), Some(Source::None));
    // A helper before the trace answered, and git reported the outcome.
    assert_eq!(
        source("helper-store\n", false, true),
        Some(Source::CredentialHelper)
    );
    assert_eq!(
        source("helper-erase\n", false, false),
        Some(Source::CredentialHelper)
    );
    // An askpass program set outside the app answered after every helper.
    assert_eq!(
        source("helper-get\nhelper-store\n", false, true),
        Some(Source::CredentialHelper)
    );
    // Every helper was asked and none answered.
    assert_eq!(source("helper-get\n", false, false), Some(Source::None));
    // The remote never asked.
    assert_eq!(source("", false, true), Some(Source::None));
    // A failure that left no trace cannot be told apart.
    assert_eq!(source("", false, false), None);
    assert_eq!(source("username=someone\n", false, false), None);
}

#[test]
fn transports_are_told_apart_by_url() {
    for url in ["https://github.com/o/r.git", "HTTP://host.invalid/r"] {
        assert!(matches!(Transport::of(url), Transport::Http), "{url}");
    }
    for url in [
        "ssh://git@host.invalid/o/r.git",
        "git+ssh://host.invalid/r",
        "git@github.com:o/r.git",
        "host.invalid:r.git",
    ] {
        assert!(matches!(Transport::of(url), Transport::Ssh), "{url}");
    }
    for url in [
        "/srv/r.git",
        "../remote.git",
        r"C:\Users\me\r.git",
        "C:/Users/me/r.git",
        "file:///srv/r.git",
        "./dir:name",
    ] {
        assert!(matches!(Transport::of(url), Transport::Local), "{url}");
    }
}

#[test]
fn repository_not_found_is_explained_with_the_source_used() {
    for message in [
        "fatal: repository 'https://github.com/o/r.git/' not found",
        "remote: Repository not found.\nfatal: unable to access the remote",
        "remote: The project you were looking for could not be found or you don't have permission to view it.",
        "unexpected http status code: 404",
        "fatal: unable to access 'https://h.invalid/r.git/': The requested URL returned error: 404",
    ] {
        let explained = format!("{:#}", explain_not_found(anyhow::anyhow!(message), Source::StoredToken));
        assert!(explained.starts_with(message), "{explained}");
        assert!(explained.contains(NOT_FOUND_HINT), "{explained}");
        assert!(
            explained.ends_with("Credential used: the token stored in Skills Manager."),
            "{explained}"
        );
    }

    let once = explain_not_found(
        anyhow::anyhow!("fatal: repository 'x' not found"),
        Source::CredentialHelper,
    );
    let twice = format!("{:#}", explain_not_found(once, Source::StoredToken));
    assert_eq!(twice.matches(NOT_FOUND_HINT).count(), 1, "{twice}");
    assert!(twice.ends_with("Credential used: the system git credential helper."));

    for message in [
        "fatal: Authentication failed for 'https://h.invalid/r.git/'",
        "fatal: unable to access 'https://h.invalid/': Could not resolve host: h.invalid",
        "error: failed to push some refs to 'https://h.invalid/r.git'",
    ] {
        let unchanged = format!(
            "{:#}",
            explain_not_found(anyhow::anyhow!(message), Source::None)
        );
        assert_eq!(unchanged, message);
    }

    // The desktop shows the explanation as detail; it must not read as
    // another failure kind there (src/lib/gitErrors.ts).
    for source in ALL_SOURCES {
        let explained = format!(
            "{:#}",
            explain_not_found(anyhow::anyhow!("fatal: repository 'x' not found"), source)
        );
        assert!(explained.contains(source.description()));
        for phrase in [
            "Authentication failed",
            "Permission denied",
            "could not read Username",
            "Could not resolve host",
            "Failed to connect",
            "failed to push some refs",
            "no upstream",
            "conflict",
            "not a git repository",
            "kept at",
        ] {
            assert!(!explained.contains(phrase), "{phrase} in {explained}");
        }
    }
}

#[test]
fn contacts_are_kept_per_remote_newest_first_and_capped() {
    with_library(|dir| {
        for n in 0..MAX_REMOTES + 4 {
            persist(
                dir,
                &format!("https://host.invalid/r{n}.git"),
                Source::CredentialHelper,
                true,
            )
            .unwrap();
        }
        persist(
            dir,
            "https://sm-login:sm-secret@host.invalid/r5.git",
            Source::StoredToken,
            false,
        )
        .unwrap();

        let contacts = remote_contacts(dir).unwrap();
        assert_eq!(contacts.len(), MAX_REMOTES);
        assert_eq!(contacts[0].remote, "https://host.invalid/r5.git");
        assert_eq!(newest(dir), (Source::StoredToken, false));
        assert_eq!(
            contacts
                .iter()
                .filter(|c| c.remote.ends_with("/r5.git"))
                .count(),
            1
        );
        assert_eq!(
            contacts[1].remote,
            format!("https://host.invalid/r{}.git", MAX_REMOTES + 3)
        );
        assert!(!contacts.iter().any(|c| c.remote.ends_with("/r0.git")));
        assert!(chrono::DateTime::parse_from_rfc3339(&contacts[0].at).is_ok());
        let settings = settings_text(dir);
        assert!(!settings.contains("sm-secret") && !settings.contains("sm-login"));
    });
}

#[test]
fn a_damaged_record_is_replaced_without_blocking_status() {
    with_library(|dir| {
        git(dir, &["remote", "add", "origin", "../remote.git"]);
        let store = SkillStore::new(&central_repo::db_path()).unwrap();
        store.set_setting(SETTING, "{not json").unwrap();
        assert!(remote_contacts(dir).unwrap().is_empty());
        assert_eq!(
            git_backup::get_status(dir).unwrap().last_remote_contact,
            None
        );

        persist(dir, "../remote.git", Source::None, true).unwrap();
        assert_eq!(remote_contacts(dir).unwrap().len(), 1);
    });
}

#[test]
fn status_shows_the_contact_through_the_fetch_or_a_push_url() {
    with_library(|dir| {
        assert_eq!(
            git_backup::get_status(dir).unwrap().last_remote_contact,
            None
        );
        git(dir, &["remote", "add", "origin", "../fetch.git"]);
        persist(dir, "../elsewhere.git", Source::CredentialHelper, true).unwrap();
        assert_eq!(
            git_backup::get_status(dir).unwrap().last_remote_contact,
            None
        );
        assert!(backup_status::render(dir, false)
            .unwrap()
            .contains("\nLast contact credential: unknown"));

        git(
            dir,
            &["remote", "set-url", "--push", "origin", "../push.git"],
        );
        persist(dir, "../push.git", Source::StoredToken, true).unwrap();
        let shown = git_backup::get_status(dir)
            .unwrap()
            .last_remote_contact
            .unwrap();
        assert_eq!(
            (shown.remote.as_str(), shown.credential_source),
            ("../push.git", Source::StoredToken)
        );

        persist(dir, "../fetch.git", Source::CredentialHelper, false).unwrap();
        let shown = git_backup::get_status(dir)
            .unwrap()
            .last_remote_contact
            .unwrap();
        assert_eq!(shown.remote, "../fetch.git");
        let plain = backup_status::render(dir, false).unwrap();
        assert!(
            plain.contains(&format!(
                "\nLast contact credential: credential_helper (failed, {})",
                shown.at
            )),
            "{plain}"
        );
        let status: Value =
            serde_json::from_str(&backup_status::render(dir, true).unwrap()).unwrap();
        assert_eq!(
            status["last_remote_contact"]["credential_source"],
            "credential_helper"
        );
        assert_eq!(status["last_remote_contact"]["succeeded"], false);
        for key in LEGACY_FIELDS {
            assert!(status.get(key).is_some(), "missing legacy field {key}");
        }
    });
}

#[test]
fn ssh_local_and_embedded_remotes_are_recorded_without_the_askpass_script() {
    with_library(|dir| {
        let env = contact(Some(dir), "git@ssh.invalid:o/r.git", |env| Ok(env.to_vec())).unwrap();
        assert!(env.is_empty());
        assert_eq!(newest(dir), (Source::SshAgent, true));

        let failed = contact(
            Some(dir),
            "ssh://git@ssh.invalid/o/r.git",
            |_| -> Result<()> {
                anyhow::bail!(
                    "ERROR: Repository not found.\nfatal: Could not read from remote repository."
                )
            },
        );
        let message = format!("{:#}", failed.unwrap_err());
        assert!(
            message.ends_with("Credential used: an SSH key."),
            "{message}"
        );
        assert_eq!(newest(dir), (Source::SshAgent, false));

        contact(Some(dir), "../remote.git", |env| {
            assert!(env.is_empty());
            Ok(())
        })
        .unwrap();
        assert_eq!(newest(dir), (Source::None, true));

        // Git sends a URL's own credential, so nothing is added for it.
        let env = contact(
            Some(dir),
            "https://sm-login:sm-secret@embedded.invalid/r.git",
            |env| Ok(env.to_vec()),
        )
        .unwrap();
        assert!(env.is_empty());
        let contacts = remote_contacts(dir).unwrap();
        assert_eq!(contacts[0].remote, "https://embedded.invalid/r.git");
        assert_eq!(contacts[0].credential_source, Source::StoredToken);

        // Without a library the failure is still explained, and nothing is kept.
        let before = remote_contacts(dir).unwrap();
        let unrecorded = finish::<()>(
            None,
            "https://elsewhere.invalid/r.git",
            Source::None,
            Err(anyhow::anyhow!(
                "fatal: repository 'https://elsewhere.invalid/r.git/' not found"
            )),
        );
        assert!(format!("{:#}", unrecorded.unwrap_err()).contains(NOT_FOUND_HINT));
        assert_eq!(remote_contacts(dir).unwrap(), before);
    });
}

fn trace_path(env: &[(String, String)]) -> PathBuf {
    env.iter()
        .find(|(key, _)| key == git_credentials::ENV_CREDENTIAL_TRACE)
        .map(|(_, path)| PathBuf::from(path))
        .expect("every https contact is traced")
}

/// Stand in for git asking the askpass script or the trace helper.
fn note(env: &[(String, String)], calls: &str) {
    fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(trace_path(env))
        .unwrap()
        .write_all(calls.as_bytes())
        .unwrap();
}

fn offers_askpass(env: &[(String, String)]) -> bool {
    env.iter().any(|(key, _)| key == "GIT_ASKPASS")
}

#[test]
fn https_contacts_take_their_source_from_what_git_asked_for() {
    with_library(|dir| {
        let host = "traced.invalid";
        let url = "https://traced.invalid/o/r.git";
        let refused = || anyhow::anyhow!("fatal: Authentication failed for '{url}/'");

        let trace = std::cell::RefCell::new(PathBuf::new());
        contact(Some(dir), url, |env| {
            assert!(!offers_askpass(env));
            trace.replace(trace_path(env));
            note(env, "helper-store\n");
            Ok(())
        })
        .unwrap();
        assert_eq!(newest(dir), (Source::CredentialHelper, true));
        assert!(
            !trace.borrow().exists(),
            "the trace file goes with its directory"
        );

        contact(Some(dir), url, |_| Ok(())).unwrap();
        assert_eq!(newest(dir), (Source::None, true));

        contact(Some(dir), url, |env| -> Result<()> {
            note(env, "helper-get\n");
            anyhow::bail!("fatal: could not read Username for '{url}': terminal prompts disabled")
        })
        .unwrap_err();
        assert_eq!(newest(dir), (Source::None, false));

        git_credentials::set_test_credential(
            host,
            Some(RemoteCredential {
                username: "sm-login".into(),
                password: "sm-secret".into(),
            }),
        );
        contact(Some(dir), url, |env| {
            assert!(offers_askpass(env));
            note(env, "askpass\nhelper-store\n");
            Ok(())
        })
        .unwrap();
        assert_eq!(newest(dir), (Source::StoredToken, true));

        // The host refuses the token: git runs again with the user's helpers.
        let runs = Cell::new(0);
        contact(Some(dir), url, |env| {
            runs.set(runs.get() + 1);
            if offers_askpass(env) {
                note(env, "askpass\nhelper-erase\n");
                return Err(refused());
            }
            note(env, "helper-store\n");
            Ok(())
        })
        .unwrap();
        assert_eq!(runs.get(), 2);
        assert_eq!(newest(dir), (Source::CredentialHelper, true));

        // No helper has an answer either: the refused token is the failure.
        let error = contact(Some(dir), url, |env| -> Result<()> {
            note(
                env,
                if offers_askpass(env) {
                    "askpass\n"
                } else {
                    "helper-get\n"
                },
            );
            Err(refused())
        })
        .unwrap_err();
        assert!(format!("{error:#}").contains("Authentication failed"));
        assert_eq!(newest(dir), (Source::StoredToken, false));

        // Any other failure with the token is not retried.
        let runs = Cell::new(0);
        contact(Some(dir), url, |env| -> Result<()> {
            runs.set(runs.get() + 1);
            note(env, "askpass\n");
            anyhow::bail!("fatal: repository '{url}/' not found")
        })
        .unwrap_err();
        assert_eq!(runs.get(), 1);
        git_credentials::set_test_credential(host, None);
        assert!(!settings_text(dir).contains("sm-secret"));
    });
}

// ── end to end against a local HTTP host ──

const PROBE_ENV: &str = "SKILLS_MANAGER_IDENTITY_PROBE";
const APP_LOGIN: &str = "sm-app-login";
const APP_TOKEN: &str = "sm-app-token-7f3a";
const STALE_TOKEN: &str = "sm-stale-token-0d4e";
const HELPER_LOGIN: &str = "sm-helper-login";
const HELPER_PASSWORD: &str = "sm-helper-pass-91c2";
const CREDENTIALS: [&str; 5] = [
    APP_LOGIN,
    APP_TOKEN,
    STALE_TOKEN,
    HELPER_LOGIN,
    HELPER_PASSWORD,
];

/// A path a git-run shell script can write to on every platform.
fn shell_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// The credentials found in `text`, by position in [`CREDENTIALS`], plus a
/// URL that carries a user part.
fn leaks(text: &str) -> Vec<usize> {
    let mut found: Vec<usize> = (0..CREDENTIALS.len())
        .filter(|&i| text.contains(CREDENTIALS[i]))
        .collect();
    if text.contains("@127.0.0.1") {
        found.push(CREDENTIALS.len());
    }
    found
}

#[test]
fn credential_sources_against_a_local_http_host() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let temp = root.path().join("tmp");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&temp).unwrap();
    let name = concat!(module_path!(), "::http_probe")
        .split_once("::")
        .unwrap()
        .1;
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--exact",
            name,
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(PROBE_ENV, root.path())
        // The developer's own git configuration may hold live helpers: the
        // child sees only the one it writes.
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.path().join("gitconfig"))
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("TMPDIR", &temp)
        .env("TMP", &temp)
        .env("TEMP", &temp)
        .env("GCM_INTERACTIVE", "never")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env(
            "FAKE_HELPER_LOG",
            shell_path(&root.path().join("helper.log")),
        )
        .env("FAKE_HELPER_LOGIN", HELPER_LOGIN)
        .env("FAKE_HELPER_PASSWORD", HELPER_PASSWORD);
    for inherited in [
        "GIT_ASKPASS",
        "SSH_ASKPASS",
        "GIT_CONFIG_COUNT",
        "GIT_CONFIG_PARAMETERS",
        "GIT_DIR",
        "GIT_WORK_TREE",
        "SKILLS_MANAGER_CREDENTIAL_TRACE",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
    ] {
        command.env_remove(inherited);
    }
    let output = command.output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}{stderr}"
    );
    assert_eq!(
        leaks(&stdout),
        Vec::<usize>::new(),
        "a credential reached the probe's stdout"
    );
    assert_eq!(
        leaks(&stderr),
        Vec::<usize>::new(),
        "a credential reached the probe's stderr"
    );
}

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

/// Helpers in the user's place: one for every URL and one for this host's,
/// each noting its calls and answering with the helper account.
fn fake_helpers(server: &HttpAuthServer) -> String {
    let helper = |tag: &str| {
        let script = format!(
            "!f() {{ while read -r line; do :; done; echo {tag}-$1 >> \"$FAKE_HELPER_LOG\"; \
             if [ \"$1\" = get ]; then echo \"username=$FAKE_HELPER_LOGIN\"; \
             echo \"password=$FAKE_HELPER_PASSWORD\"; fi; }}; f"
        );
        format!("\"{}\"", script.replace('"', "\\\""))
    };
    format!(
        "[credential]\n\thelper = {}\n[credential \"http://{}\"]\n\thelper = {}\n",
        helper("plain"),
        server.host(),
        helper("scoped")
    )
}

struct Backup {
    dir: PathBuf,
    pushed: Result<()>,
}

impl Backup {
    /// A new library at `root/name` backed up to `url`.
    fn to(root: &Path, name: &str, url: &str) -> Self {
        let dir = library_at(&root.join(name));
        git_backup::set_remote(&dir, url).unwrap();
        let pushed = git_backup::push(&dir);
        Self { dir, pushed }
    }

    fn contact(&self) -> RemoteContact {
        git_backup::get_status(&self.dir)
            .unwrap()
            .last_remote_contact
            .expect("a contact was recorded")
    }

    fn plain(&self) -> String {
        backup_status::render(&self.dir, false).unwrap()
    }

    fn json(&self) -> Value {
        serde_json::from_str(&backup_status::render(&self.dir, true).unwrap()).unwrap()
    }
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_default()
}

fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            files.extend(files_under(&path));
        } else {
            files.push(path);
        }
    }
    files
}

#[test]
#[ignore = "run by credential_sources_against_a_local_http_host in a child process"]
fn http_probe() {
    let Some(root) = std::env::var_os(PROBE_ENV).map(PathBuf::from) else {
        return;
    };
    log::set_logger(&LOGS).expect("only this test runs in the probe process");
    log::set_max_level(log::LevelFilter::Trace);
    git_credentials::use_mock_keyring();
    let _lock = central_repo::test_base_dir_lock();
    let _reset = ResetLibrary;

    let served = root.join("served");
    fs::create_dir_all(&served).unwrap();
    for repo in [
        "stored.git",
        "helper.git",
        PUBLIC_REPO,
        HIDDEN_REPO,
        "stale.git",
        "libgit2.git",
    ] {
        git(&served, &["init", "-q", "--bare", "-b", "main", repo]);
    }
    let server = HttpAuthServer::start(
        &served,
        &[(APP_LOGIN, APP_TOKEN), (HELPER_LOGIN, HELPER_PASSWORD)],
    );
    let host = server.host();
    let gitconfig = root.join("gitconfig");
    fs::write(&gitconfig, fake_helpers(&server)).unwrap();
    let gitconfig_before = fs::read(&gitconfig).unwrap();
    let helper_log = root.join("helper.log");
    let app_token = RemoteCredential {
        username: APP_LOGIN.into(),
        password: APP_TOKEN.into(),
    };
    let mut backups = Vec::new();

    // The stored token outranks both helpers, and no git config is written.
    git_credentials::set_test_credential(&host, Some(app_token.clone()));
    let stored = Backup::to(&root, "stored", &server.url("stored.git"));
    stored.pushed.as_ref().unwrap();
    let contact = stored.contact();
    assert_eq!(
        (contact.credential_source, contact.succeeded),
        (Source::StoredToken, true)
    );
    assert_eq!(contact.remote, server.url("stored.git"));
    let logins = server.logins();
    assert!(!logins.is_empty() && logins.iter().all(|login| login == APP_LOGIN));
    assert_eq!(
        read(&helper_log),
        "",
        "no helper may be asked while a token is stored"
    );
    assert_eq!(fs::read(&gitconfig).unwrap(), gitconfig_before);
    assert!(!read(&stored.dir.join(".git/config")).contains("credential"));
    assert!(stored
        .plain()
        .contains("\nLast contact credential: stored_token (succeeded, "));
    let status = stored.json();
    assert_eq!(
        status["last_remote_contact"]["credential_source"],
        "stored_token"
    );
    for key in LEGACY_FIELDS {
        assert!(status.get(key).is_some(), "missing legacy field {key}");
    }
    backups.push(stored);

    // Without a stored token the user's helpers answer as before.
    server.forget_logins();
    git_credentials::set_test_credential(&host, None);
    let helper = Backup::to(&root, "helper", &server.url("helper.git"));
    helper.pushed.as_ref().unwrap();
    let contact = helper.contact();
    assert_eq!(
        (contact.credential_source, contact.succeeded),
        (Source::CredentialHelper, true)
    );
    assert!(server.logins().iter().all(|login| login == HELPER_LOGIN));
    let calls = read(&helper_log);
    assert!(
        calls.contains("plain-get") && calls.contains("plain-store"),
        "{calls}"
    );
    assert!(helper
        .plain()
        .contains("\nLast contact credential: credential_helper (succeeded, "));
    assert_eq!(
        helper.json()["last_remote_contact"]["credential_source"],
        "credential_helper"
    );
    backups.push(helper);

    // A remote that never asks gets nothing.
    server.forget_logins();
    let calls_before = read(&helper_log);
    let public = Backup::to(&root, "public", &server.url(PUBLIC_REPO));
    public.pushed.as_ref().unwrap();
    let contact = public.contact();
    assert_eq!(
        (contact.credential_source, contact.succeeded),
        (Source::None, true)
    );
    assert!(server.logins().is_empty());
    assert_eq!(read(&helper_log), calls_before);
    assert_eq!(
        public.json()["last_remote_contact"]["credential_source"],
        "none"
    );
    backups.push(public);

    // "Repository not found" with the stored token names the token.
    git_credentials::set_test_credential(&host, Some(app_token.clone()));
    let hidden = Backup::to(&root, "hidden-stored", &server.url(HIDDEN_REPO));
    let error = format!("{:#}", hidden.pushed.as_ref().unwrap_err());
    assert!(error.contains(NOT_FOUND_HINT), "{error}");
    assert!(
        error.ends_with("Credential used: the token stored in Skills Manager."),
        "{error}"
    );
    let contact = hidden.contact();
    assert_eq!(
        (contact.credential_source, contact.succeeded),
        (Source::StoredToken, false)
    );
    let status = hidden.json();
    assert!(status["last_push_error"]
        .as_str()
        .unwrap()
        .contains(NOT_FOUND_HINT));
    assert!(hidden
        .plain()
        .contains("\nLast contact credential: stored_token (failed, "));
    backups.push(hidden);

    // With a helper's account, the hint names the helper.
    git_credentials::set_test_credential(&host, None);
    let hidden = Backup::to(&root, "hidden-helper", &server.url(HIDDEN_REPO));
    let error = format!("{:#}", hidden.pushed.as_ref().unwrap_err());
    assert!(
        error.ends_with("Credential used: the system git credential helper."),
        "{error}"
    );
    let contact = hidden.contact();
    assert_eq!(
        (contact.credential_source, contact.succeeded),
        (Source::CredentialHelper, false)
    );
    backups.push(hidden);

    // A stored token the host refuses gives way to the helpers, as in libgit2.
    server.forget_logins();
    git_credentials::set_test_credential(
        &host,
        Some(RemoteCredential {
            username: APP_LOGIN.into(),
            password: STALE_TOKEN.into(),
        }),
    );
    let stale = Backup::to(&root, "stale", &server.url("stale.git"));
    stale.pushed.as_ref().unwrap();
    let contact = stale.contact();
    assert_eq!(
        (contact.credential_source, contact.succeeded),
        (Source::CredentialHelper, true)
    );
    let logins = server.logins();
    assert!(logins.contains(&APP_LOGIN.to_string()) && logins.contains(&HELPER_LOGIN.to_string()));
    assert_eq!(stale.json()["upstream_health"], "healthy");
    backups.push(stale);

    // libgit2 records the token it offered.
    git_credentials::set_test_credential(&host, Some(app_token));
    git2_engine::set_preference(true, None);
    let dir = library_at(&root.join("libgit2"));
    git_backup::set_remote(&dir, &server.url("libgit2.git")).unwrap();
    git2_engine::set_preference(false, None);
    let libgit2 = Backup {
        dir,
        pushed: Ok(()),
    };
    let contact = libgit2.contact();
    assert_eq!(
        (contact.credential_source, contact.succeeded),
        (Source::StoredToken, true)
    );
    backups.push(libgit2);
    git_credentials::set_test_credential(&host, None);

    // The trace helper writes only the word for each call, whatever git sends it.
    let trace = root.join("tmp").join("trace-check");
    let mut approve = Command::new("git")
        .args([
            "-c",
            "credential.helper=",
            "-c",
            &format!("credential.helper={TRACE_HELPER}"),
        ])
        .args(["credential", "approve"])
        .env(git_credentials::ENV_CREDENTIAL_TRACE, shell_path(&trace))
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    approve
        .stdin
        .take()
        .unwrap()
        .write_all(
            format!("protocol=http\nhost={host}\nusername={APP_LOGIN}\npassword={APP_TOKEN}\n\n")
                .as_bytes(),
        )
        .unwrap();
    assert!(approve.wait().unwrap().success());
    assert_eq!(read(&trace), "helper-store\n");
    fs::remove_file(&trace).unwrap();

    // Nothing kept or shown anywhere carries a credential.
    drop(server);
    assert_eq!(fs::read(&gitconfig).unwrap(), gitconfig_before);
    for backup in &backups {
        let shown = format!(
            "{}\n{}\n{}",
            backup.plain(),
            backup.json(),
            settings_text(&backup.dir)
        );
        assert_eq!(
            leaks(&shown),
            Vec::<usize>::new(),
            "{}",
            backup.dir.display()
        );
    }
    // Everything but the fake host's own repositories: the app's libraries,
    // askpass scripts and settings, the helper log, home and temp.
    for file in files_under(&root)
        .into_iter()
        .filter(|file| !file.starts_with(&served))
    {
        let text = String::from_utf8_lossy(&fs::read(&file).unwrap()).into_owned();
        assert_eq!(leaks(&text), Vec::<usize>::new(), "{}", file.display());
    }
    let leftovers = files_under(&root.join("tmp"));
    assert!(
        leftovers.is_empty(),
        "temporary files left behind: {leftovers:?}"
    );
    assert!(!root.join("home/.git-credentials").exists());
    let logs = LOGS.0.lock().unwrap().clone();
    assert!(logs.contains("git push"), "the logger captured nothing");
    assert_eq!(
        leaks(&logs),
        Vec::<usize>::new(),
        "a credential reached the logs"
    );
}
