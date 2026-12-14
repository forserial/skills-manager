use super::http_auth_server::{HttpAuthServer, ECHO_REPO, HIDDEN_REPO, PUBLIC_REPO};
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

/// An empty library folder at `base`, not yet a repository, the current one
/// for every path lookup until the next. The caller holds the base-dir lock.
fn empty_library_at(base: &Path) -> PathBuf {
    central_repo::set_test_home_dir_override(Some(base.join("home")));
    central_repo::set_test_config_path_override(Some(base.join("config.json")));
    central_repo::set_test_base_dir_override(Some(base.to_path_buf()));
    let dir = central_repo::skills_dir();
    fs::create_dir_all(&dir).unwrap();
    SkillStore::new(&central_repo::db_path()).unwrap();
    dir
}

/// [`empty_library_at`] as a repository with one commit.
fn library_at(base: &Path) -> PathBuf {
    let dir = empty_library_at(base);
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
fn the_trace_names_only_a_source_seen_answering() {
    let source = |calls: &str, other_credential: bool| {
        Trace::parse(calls).source(|| other_credential)
    };
    assert_eq!(source("askpass\nhelper-store\n", false), Source::StoredToken);
    // The host answered "not found" to the token: git reports no outcome.
    assert_eq!(source("askpass\n", false), Source::StoredToken);
    assert_eq!(source("helper-get\naskpass\nauthorization-sent\n", true), Source::StoredToken);
    // A helper before the trace answered, and git told it how that went.
    assert_eq!(source("helper-store\n", false), Source::CredentialHelper);
    assert_eq!(source("helper-erase\n", false), Source::CredentialHelper);
    // Or the host answered "not found" or "forbidden" to what it answered:
    // git sent the credential and reported nothing.
    assert_eq!(source("authorization-sent\n", false), Source::CredentialHelper);
    // An askpass program set outside the app answered after every helper.
    assert_eq!(source("helper-get\nhelper-store\n", false), Source::CredentialHelper);
    // Every helper was asked and none answered; or the remote never asked,
    // or the contact failed first.
    assert_eq!(source("helper-get\n", false), Source::None);
    assert_eq!(source("", false), Source::None);
    // A header went after every helper was asked: not one of theirs.
    assert_eq!(source("helper-get\nauthorization-sent\n", false), Source::None);
    // A password in the URL or a header the user configured is sent unasked,
    // and git reports its outcome to the helpers as if one had answered.
    for calls in ["helper-store\n", "helper-erase\n", "authorization-sent\n"] {
        assert_eq!(source(calls, true), Source::None, "{calls}");
    }
    for noise in [
        "username=someone\n",
        "helper-gets\n",
        "ssh-key-accepted\n",
        "authorization-sent-not\n",
    ] {
        assert_eq!(source(noise, false), Source::None, "{noise}");
    }
    // Whether another credential could be sent is asked only when it matters.
    let asked = Cell::new(false);
    let checked = |calls: &str| {
        asked.set(false);
        Trace::parse(calls).source(|| {
            asked.set(true);
            false
        });
        asked.get()
    };
    assert!(!checked("askpass\n") && !checked("helper-get\n") && !checked(""));
    assert!(checked("authorization-sent\n"));
}

/// What `GIT_TRACE_CURL=2` adds to git's stderr for a request a helper's
/// credential went with, headers only and redacted, around git's own lines.
const CURL_TRACE_SENT: &str = "12:00:00.000001 http.c:845              == Info: Connected to h.invalid\n\
12:00:00.000002 http.c:792              => Send header, 0000000123 bytes (0x0000007b)\n\
12:00:00.000003 http.c:804              => Send header: GET /r.git/info/refs HTTP/1.1\n\
12:00:00.000004 http.c:804              => Send header: authorization: Basic <redacted>\n\
12:00:00.000005 http.c:804              => Send header: Cookie: session=abc\n\
12:00:00.000006 http.c:804              <= Recv header: HTTP/1.1 404 Not Found\n\
remote: Repository not found.\n\
fatal: repository 'https://h.invalid/r.git/' not found\n";

#[test]
fn curl_traces_note_a_credential_sent_and_never_reach_a_message() {
    let trace = TraceFile::create().unwrap();
    let mut env = trace.env();
    env.extend(CURL_TRACE.iter().map(|(key, value)| (key.to_string(), value.to_string())));

    let kept = take_transport_log(&env, CURL_TRACE_SENT);
    assert_eq!(
        kept,
        "remote: Repository not found.\nfatal: repository 'https://h.invalid/r.git/' not found\n"
    );
    assert!(trace.read().authorization_sent);

    // No header with a credential: nothing is noted, and the trace still goes.
    let trace = TraceFile::create().unwrap();
    let mut env = trace.env();
    env.extend(CURL_TRACE.iter().map(|(key, value)| (key.to_string(), value.to_string())));
    let unsent = CURL_TRACE_SENT.replace("authorization: Basic", "Accept: */*");
    let kept = take_transport_log(&env, &unsent);
    assert!(!kept.contains("http.c") && !kept.contains("Cookie"), "{kept}");
    assert!(!trace.read().authorization_sent);
    // A proxy's credential is not the remote's.
    let proxied = CURL_TRACE_SENT.replace("authorization:", "Proxy-Authorization:");
    take_transport_log(&env, &proxied);
    assert!(!trace.read().authorization_sent);

    // A command run without the trace keeps its stderr whole: a line that
    // only looks like one is git's or the user's.
    assert_eq!(take_transport_log(&trace.env(), CURL_TRACE_SENT), CURL_TRACE_SENT);
    assert!(!trace.read().authorization_sent);
}

#[test]
fn an_http_hosts_own_words_are_withheld_and_gits_kept() {
    for (said, shown) in [
        // An error page's text, a run of lines under one note.
        (
            "remote: access denied for sm-helper-pass-91c2\nremote: ask your admin\n\
             fatal: unable to access 'https://h.invalid/r.git/': The requested URL returned error: 403",
            "remote: [message from the host withheld]\n\
             fatal: unable to access 'https://h.invalid/r.git/': The requested URL returned error: 403",
        ),
        // "Not found" stays: it is what the hint explains.
        ("remote: Repository not found", "remote: Repository not found."),
        (
            "fatal: remote error: access denied for token sm-helper-pass-91c2",
            "fatal: remote error: [message from the host withheld]",
        ),
        ("remote error: repository not found", "remote error: Repository not found."),
        // A refused ref keeps git's or a hook's reason, never the host's own.
        (
            " ! [remote rejected] main -> main (pre-receive hook declined)",
            " ! [remote rejected] main -> main (pre-receive hook declined)",
        ),
        (
            "!\trefs/heads/main:refs/heads/main\t[remote rejected] (token sm-x is expired)",
            "!\trefs/heads/main:refs/heads/main\t[remote rejected] (reason withheld)",
        ),
        (
            " ! [rejected]        main -> main (non-fast-forward)",
            " ! [rejected]        main -> main (non-fast-forward)",
        ),
        (
            "error: remote unpack failed: unpack-objects abnormal exit",
            "error: remote unpack failed: unpack-objects abnormal exit",
        ),
        (
            "error: remote unpack failed: quota for sm-x",
            "error: remote unpack failed: [message from the host withheld]",
        ),
        (
            "fatal: invalid server response; got 'sm-x'",
            "fatal: invalid server response; got [message from the host withheld]",
        ),
        (
            "error: failed to push some refs to 'https://h.invalid/r.git'",
            "error: failed to push some refs to 'https://h.invalid/r.git'",
        ),
    ] {
        assert_eq!(without_host_text(said), shown, "{said}");
    }

    // Only an HTTP host's words go: nothing but git answers over SSH or on disk.
    let error = || anyhow::anyhow!("remote: hello sm-x\nfatal: could not read from remote");
    assert_eq!(
        format!("{:#}", scrub(error(), &[], true)),
        "remote: [message from the host withheld]\nfatal: could not read from remote"
    );
    assert_eq!(
        format!("{:#}", scrub(error(), &[], false)),
        "remote: hello sm-x\nfatal: could not read from remote"
    );
    // Whether it said "not found" is read before its words go.
    let hidden = anyhow::anyhow!("remote: The repository could not be found or you don't have permission");
    let recorded = record::<()>(
        None,
        "https://h.invalid/r.git",
        Scope::Backup,
        Attempt::new(Source::CredentialHelper, Err(hidden)),
    );
    let shown = format!("{:#}", recorded.unwrap_err());
    assert!(shown.starts_with("remote: Repository not found.\n"), "{shown}");
    assert!(shown.ends_with("Credential used: the system git credential helper."), "{shown}");
}

/// What `ssh -v` adds to git's stderr around a key the server accepted.
const SSH_LOG_ACCEPTED: &str = "OpenSSH_9.6p1, OpenSSL 3.0.13 30 Jan 2024\n\
debug1: Reading configuration data /etc/ssh/ssh_config\n\
debug1: Offering public key: /home/u/.ssh/id_ed25519 ED25519 SHA256:abc explicit\n\
debug1: Server accepts key: /home/u/.ssh/id_ed25519 ED25519 SHA256:abc explicit\n\
Authenticated to ssh.invalid ([192.0.2.1]:22) using \"publickey\".\n\
debug1: Exit status 0\n\
Transferred: sent 3216, received 3016 bytes, in 0.4 seconds\n\
Bytes per second: sent 8040.2, received 7540.1\n";

/// The same log where every key offered was turned down.
const SSH_LOG_REFUSED: &str = "OpenSSH_9.6p1, OpenSSL 3.0.13 30 Jan 2024\n\
debug1: Offering public key: /home/u/.ssh/id_ed25519 ED25519 SHA256:abc explicit\n\
debug1: Authentications that can continue: publickey\n\
debug1: No more authentication methods to try.\n\
git@ssh.invalid: Permission denied (publickey).\n";

#[test]
fn ssh_contacts_name_a_key_only_when_the_server_accepted_one() {
    let run = |chosen: bool, stderr: &'static str, fails: Option<&'static str>| {
        let attempt = traced_ssh(chosen, &|env| {
            let kept = take_transport_log(env, stderr);
            match fails {
                Some(message) => anyhow::bail!("{kept}{message}"),
                None => Ok((env.to_vec(), kept)),
            }
        });
        (attempt.source, attempt.result)
    };

    let (source, result) = run(false, SSH_LOG_ACCEPTED, None);
    let (env, kept) = result.unwrap();
    assert_eq!(source, Source::SshAgent);
    assert!(env.contains(&("GIT_SSH_COMMAND".to_string(), SSH_TRACE_COMMAND.to_string())));
    assert_eq!(kept, "", "the debug log never reaches a message");
    let succeeded = "debug1: Authentication succeeded (publickey).\nfatal: no such ref\n";
    let (source, result) = run(false, succeeded, None);
    assert_eq!((source, result.unwrap().1.as_str()), (Source::SshAgent, "fatal: no such ref\n"));
    // The server answered after letting the key in.
    let (source, result) = run(false, SSH_LOG_ACCEPTED, Some("ERROR: Repository not found."));
    let shown = format!("{:#}", result.unwrap_err());
    assert_eq!((source, shown.as_str()), (Source::SshAgent, "ERROR: Repository not found."));

    // Turned down, or failed before any key came into it: no key answered.
    for (stderr, message) in [
        (SSH_LOG_REFUSED, "fatal: Could not read from remote repository."),
        ("debug1: Connecting to ssh.invalid port 22.\n", "ssh: Could not resolve hostname ssh.invalid"),
        ("", "error: unable to read askpass response"),
        ("", "fatal: The current branch main has no upstream branch."),
    ] {
        let (source, result) = run(false, stderr, Some(message));
        let shown = format!("{:#}", result.unwrap_err());
        assert_eq!(source, Source::None, "{message}");
        assert!(!shown.contains("debug1") && !shown.contains("OpenSSH_"), "{shown}");
        assert!(shown.ends_with(message), "{shown}");
    }
    let (_, result) = run(false, SSH_LOG_REFUSED, Some(""));
    assert!(format!("{:#}", result.unwrap_err()).contains("Permission denied (publickey)."));

    // The user chose the SSH program: its output is theirs and stays whole,
    // and whatever it says, no key is recorded.
    let (source, result) = run(true, SSH_LOG_ACCEPTED, None);
    let (env, kept) = result.unwrap();
    assert_eq!(source, Source::None);
    assert!(only_locale(&env), "{env:?}");
    assert_eq!(kept, SSH_LOG_ACCEPTED);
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
        "git2 push failed: request failed with status code: 404",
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
        for n in 0..MAX_BACKUP_REMOTES + 4 {
            persist(
                dir,
                &format!("https://host.invalid/r{n}.git"),
                Scope::Backup,
                Source::CredentialHelper,
                true,
            )
            .unwrap();
        }
        persist(
            dir,
            "https://sm-login:sm-secret@host.invalid/r5.git",
            Scope::Backup,
            Source::StoredToken,
            false,
        )
        .unwrap();

        let contacts = remote_contacts(dir).unwrap();
        assert_eq!(contacts.len(), MAX_BACKUP_REMOTES);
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
            format!("https://host.invalid/r{}.git", MAX_BACKUP_REMOTES + 3)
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

        persist(dir, "../remote.git", Scope::Backup, Source::None, true).unwrap();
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
        persist(dir, "../elsewhere.git", Scope::Backup, Source::CredentialHelper, true).unwrap();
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
        persist(dir, "../push.git", Scope::Backup, Source::StoredToken, true).unwrap();
        let shown = git_backup::get_status(dir)
            .unwrap()
            .last_remote_contact
            .unwrap();
        assert_eq!(
            (shown.remote.as_str(), shown.credential_source),
            ("../push.git", Source::StoredToken)
        );

        persist(dir, "../fetch.git", Scope::Backup, Source::CredentialHelper, false).unwrap();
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

/// The environment carries git's locale and nothing that offers a credential.
fn only_locale(env: &[(String, String)]) -> bool {
    env.contains(&("LC_ALL".to_string(), "C".to_string()))
        && env.iter().all(|(key, _)| key == "LC_ALL" || key == "LANGUAGE")
}

#[test]
fn ssh_local_and_embedded_remotes_record_only_what_answered() {
    with_library(|dir| {
        // A library whose git runs an SSH program of the user's choosing.
        git(dir, &["config", "core.sshCommand", "ssh"]);
        assert!(ssh_program_chosen(Some(dir)));
        for url in ["git@ssh.invalid:o/r.git", "ssh://git@ssh.invalid/o/r.git"] {
            let kept = contact(Some(dir), url, |env| {
                assert!(only_locale(env), "{env:?}");
                Ok(take_transport_log(env, SSH_LOG_ACCEPTED))
            })
            .unwrap();
            assert_eq!(kept, SSH_LOG_ACCEPTED);
            assert_eq!(newest(dir), (Source::None, true), "{url}");
            contact(Some(dir), url, |_| -> Result<()> {
                anyhow::bail!("git@ssh.invalid: Permission denied (publickey).")
            })
            .unwrap_err();
            assert_eq!(newest(dir), (Source::None, false), "{url}");
        }

        contact(Some(dir), "../remote.git", |env| {
            assert!(only_locale(env), "{env:?}");
            Ok(())
        })
        .unwrap();
        assert_eq!(newest(dir), (Source::None, true));

        // Git sends a URL's own password unasked and reports its outcome to
        // the helpers as for any credential: none of the sources answered.
        let embedded = "https://sm-login:sm-secret@embedded.invalid/r.git";
        contact(Some(dir), embedded, |env| {
            assert!(!offers_askpass(env));
            note(env, "helper-store\n");
            Ok(())
        })
        .unwrap();
        let contacts = remote_contacts(dir).unwrap();
        assert_eq!(contacts[0].remote, "https://embedded.invalid/r.git");
        assert_eq!(newest(dir), (Source::None, true));

        // A host that repeats the URL's secret back does not get it shown.
        let error = contact(Some(dir), embedded, |env| -> Result<()> {
            note(env, "helper-erase\n");
            anyhow::bail!("fatal: remote error: bad token sm-secret for sm-login")
        })
        .unwrap_err();
        let shown = format!("{error:#}");
        assert!(!shown.contains("sm-secret") && !shown.contains("sm-login"), "{shown}");
        assert_eq!(newest(dir), (Source::None, false));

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

fn env_path(env: &[(String, String)], name: &str) -> PathBuf {
    env.iter()
        .find(|(key, _)| key == name)
        .map(|(_, path)| PathBuf::from(path))
        .expect("every https contact is traced")
}

fn trace_path(env: &[(String, String)]) -> PathBuf {
    env_path(env, git_credentials::ENV_CREDENTIAL_TRACE)
}

fn append(path: PathBuf, text: &str) {
    fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap()
        .write_all(text.as_bytes())
        .unwrap();
}

/// Stand in for git asking the askpass script or the trace helper.
fn note(env: &[(String, String)], calls: &str) {
    append(trace_path(env), calls);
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
            assert!(env.contains(&("LC_ALL".to_string(), "C".to_string())));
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

        // Failed before any credential came into it.
        contact(Some(dir), url, |_| -> Result<()> {
            anyhow::bail!("fatal: unable to access '{url}/': Could not resolve host: {host}")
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

        // A stored token offered to a host that cannot be reached was never sent.
        let runs = Cell::new(0);
        contact(Some(dir), url, |_| -> Result<()> {
            runs.set(runs.get() + 1);
            anyhow::bail!("fatal: unable to access '{url}/': Failed to connect to {host} port 443")
        })
        .unwrap_err();
        assert_eq!((runs.get(), newest(dir)), (1, (Source::None, false)));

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

        // A token the host answers "not found" or "forbidden" to also gives
        // way, and a helper account that gets in is what is recorded.
        for refusal in [
            format!("remote: Repository not found.\nfatal: repository '{url}/' not found"),
            format!("fatal: unable to access '{url}/': The requested URL returned error: 403"),
        ] {
            let runs = Cell::new(0);
            contact(Some(dir), url, |env| {
                runs.set(runs.get() + 1);
                if offers_askpass(env) {
                    note(env, "askpass\n");
                    anyhow::bail!("{refusal}");
                }
                note(env, "helper-store\n");
                Ok(())
            })
            .unwrap();
            assert_eq!(runs.get(), 2, "{refusal}");
            assert_eq!(newest(dir), (Source::CredentialHelper, true));
        }

        // Both accounts are refused: the helper's is the last used, and the
        // explanation names both.
        let not_found = format!("fatal: repository '{url}/' not found");
        let error = contact(Some(dir), url, |env| -> Result<()> {
            note(env, if offers_askpass(env) { "askpass\n" } else { "helper-erase\n" });
            anyhow::bail!("{not_found}")
        })
        .unwrap_err();
        let shown = format!("{error:#}");
        assert!(shown.contains(NOT_FOUND_HINT), "{shown}");
        assert!(
            shown.ends_with(
                "Credential used: the token stored in Skills Manager, then the system git credential helper."
            ),
            "{shown}"
        );
        assert_eq!(newest(dir), (Source::CredentialHelper, false));

        // The helpers have nothing, or the retry fails before reaching the
        // host: the token's own failure and its hint stand.
        for retry_failure in [
            format!("fatal: could not read Username for '{url}': terminal prompts disabled"),
            format!("fatal: unable to access '{url}/': Could not resolve host: {host}"),
        ] {
            let runs = Cell::new(0);
            let error = contact(Some(dir), url, |env| -> Result<()> {
                runs.set(runs.get() + 1);
                if offers_askpass(env) {
                    note(env, "askpass\n");
                    anyhow::bail!("{not_found}");
                }
                note(env, "helper-get\n");
                anyhow::bail!("{retry_failure}")
            })
            .unwrap_err();
            let shown = format!("{error:#}");
            assert_eq!(runs.get(), 2);
            assert!(shown.starts_with(&not_found), "{shown}");
            assert!(
                shown.ends_with("Credential used: the token stored in Skills Manager."),
                "{shown}"
            );
            assert_eq!(newest(dir), (Source::StoredToken, false));
        }

        // Never sent again once refs may have changed, nor for other failures.
        for failure in [
            format!(
                "remote: Repository not found.\n!\trefs/heads/main:refs/heads/main\t[remote rejected] (pre-receive hook declined)"
            ),
            format!(
                "To {url}\n ! [remote rejected] main -> main (permission denied)\nerror: failed to push some refs to '{url}'"
            ),
            "error: RPC failed; HTTP 500 curl 22 The requested URL returned error: 500".to_string(),
        ] {
            let runs = Cell::new(0);
            contact(Some(dir), url, |env| -> Result<()> {
                runs.set(runs.get() + 1);
                note(env, "askpass\n");
                anyhow::bail!("{failure}")
            })
            .unwrap_err();
            assert_eq!(runs.get(), 1, "{failure}");
            assert_eq!(newest(dir), (Source::StoredToken, false));
        }

        // A host that repeats the token back does not get it shown.
        let error = contact(Some(dir), url, |env| -> Result<()> {
            note(env, "askpass\n");
            anyhow::bail!("fatal: remote error: access denied for token sm-secret (sm-login)")
        })
        .unwrap_err();
        let shown = format!("{error:#}");
        assert!(!shown.contains("sm-secret") && !shown.contains("sm-login"), "{shown}");
        git_credentials::set_test_credential(host, None);
        assert!(!settings_text(dir).contains("sm-secret"));
    });
}

#[test]
fn a_push_is_sent_once_by_the_source_its_dry_run_saw_get_in() {
    with_library(|dir| {
        let host = "pushed.invalid";
        let url = "https://pushed.invalid/o/r.git";
        let refused =
            || anyhow::anyhow!("fatal: unable to access '{url}/': The requested URL returned error: 403");
        let (checks, pushes) = (Cell::new(0), Cell::new(0));
        let counted = |checks_seen: i32, pushes_seen: i32| {
            let seen = (checks.replace(0), pushes.replace(0));
            assert_eq!(seen, (checks_seen, pushes_seen));
        };
        let bump = |cell: &Cell<i32>| cell.set(cell.get() + 1);

        // No stored token: no dry run, one push with the user's own sources.
        contact_push(
            Some(dir),
            url,
            |_| {
                bump(&checks);
                Ok(())
            },
            |env| {
                bump(&pushes);
                note(env, "helper-store\n");
                Ok(())
            },
        )
        .unwrap();
        counted(0, 1);
        assert_eq!(newest(dir), (Source::CredentialHelper, true));

        git_credentials::set_test_credential(
            host,
            Some(RemoteCredential {
                username: "sm-login".into(),
                password: "sm-secret".into(),
            }),
        );
        // The token gets in on the dry run: the push follows with it.
        contact_push(
            Some(dir),
            url,
            |env| {
                bump(&checks);
                assert!(offers_askpass(env));
                note(env, "askpass\n");
                Ok(())
            },
            |env| {
                bump(&pushes);
                assert!(offers_askpass(env));
                note(env, "askpass\nhelper-store\n");
                Ok(())
            },
        )
        .unwrap();
        counted(1, 1);
        assert_eq!(newest(dir), (Source::StoredToken, true));

        // Refused on the dry run, the token gives way to a helper that gets
        // in, and the push goes once, with the helper's account.
        contact_push(
            Some(dir),
            url,
            |env| {
                bump(&checks);
                if offers_askpass(env) {
                    note(env, "askpass\n");
                    return Err(refused());
                }
                note(env, "helper-store\n");
                Ok(())
            },
            |env| {
                bump(&pushes);
                assert!(!offers_askpass(env));
                note(env, "helper-store\n");
                Ok(())
            },
        )
        .unwrap();
        counted(2, 1);
        assert_eq!(newest(dir), (Source::CredentialHelper, true));

        // Nobody gets in: nothing is sent.
        let error = contact_push(
            Some(dir),
            url,
            |env| -> Result<()> {
                bump(&checks);
                note(env, if offers_askpass(env) { "askpass\n" } else { "helper-erase\n" });
                Err(refused())
            },
            |_| -> Result<()> {
                bump(&pushes);
                Ok(())
            },
        )
        .unwrap_err();
        counted(2, 0);
        assert!(format!("{error:#}").contains("error: 403"), "{error:#}");
        assert_eq!(newest(dir), (Source::CredentialHelper, false));

        // A push that fails once sent, refused or not, is never sent again.
        for failure in [
            refused().to_string(),
            "error: RPC failed; HTTP 500 curl 22 The requested URL returned error: 500".to_string(),
            format!("To {url}\n ! [remote rejected] main -> main (pre-receive hook declined)"),
        ] {
            contact_push(
                Some(dir),
                url,
                |env| {
                    bump(&checks);
                    note(env, "askpass\n");
                    Ok(())
                },
                |env| -> Result<()> {
                    bump(&pushes);
                    note(env, "askpass\n");
                    anyhow::bail!("{failure}")
                },
            )
            .unwrap_err();
            counted(1, 1);
            assert_eq!(newest(dir), (Source::StoredToken, false), "{failure}");
        }
        git_credentials::set_test_credential(host, None);
    });
}

#[test]
fn endpoints_that_look_alike_when_shown_keep_records_apart() {
    with_library(|dir| {
        let routes = ["https://gw.invalid/git?repo=a", "https://gw.invalid/git?repo=b"];
        let users = ["alice@ssh.invalid:o/r.git", "bob@ssh.invalid:o/r.git"];
        for (url, source) in [
            (routes[0], Source::StoredToken),
            (routes[1], Source::CredentialHelper),
            (users[0], Source::SshAgent),
            (users[1], Source::None),
        ] {
            persist(dir, url, Scope::Backup, source, true).unwrap();
        }
        let contacts = remote_contacts(dir).unwrap();
        assert_eq!(contacts.len(), 4, "{contacts:?}");
        for shown in ["https://gw.invalid/git", "ssh.invalid:o/r.git"] {
            assert_eq!(contacts.iter().filter(|c| c.remote == shown).count(), 2, "{shown}");
        }

        // Status shows origin's own record, not its look-alike's newer one.
        let shown_source = || {
            git_backup::get_status(dir)
                .unwrap()
                .last_remote_contact
                .map(|contact| contact.credential_source)
        };
        git(dir, &["remote", "add", "origin", routes[0]]);
        assert_eq!(shown_source(), Some(Source::StoredToken));
        git(dir, &["remote", "set-url", "origin", users[0]]);
        assert_eq!(shown_source(), Some(Source::SshAgent));

        // So does the push history.
        let failures = || {
            git_backup::get_status(dir)
                .unwrap()
                .push_history
                .consecutive_push_failures
        };
        backup_health::record_push(dir, Err(anyhow::anyhow!("push failed"))).unwrap_err();
        assert_eq!(failures(), 1);
        git(dir, &["remote", "set-url", "origin", users[1]]);
        assert_eq!(failures(), 0);
        git(dir, &["remote", "set-url", "origin", users[0]]);
        assert_eq!(failures(), 1);

        let kept = settings_text(dir);
        for secret in ["alice", "bob", "repo=a", "repo=b"] {
            assert!(!kept.contains(secret), "{secret} in {kept}");
        }
    });
}

#[test]
fn records_kept_by_an_older_version_never_show_or_keep_a_secret() {
    with_library(|dir| {
        git(dir, &["remote", "add", "origin", "https://host.invalid/r.git"]);
        let store = SkillStore::new(&central_repo::db_path()).unwrap();
        store
            .set_setting(
                SETTING,
                r#"[{"remote":"https://sm-login:sm-secret@host.invalid/r.git?X-Amz-Signature=sm-sig","credential_source":"stored_token","at":"2026-12-01T00:00:00+00:00","succeeded":true},
                    {"remote":"https://sm-other:sm-pass@host.invalid/r.git#sm-frag","credential_source":"credential_helper","at":"2026-11-30T00:00:00+00:00","succeeded":false}]"#,
            )
            .unwrap();
        let secrets = ["sm-login", "sm-secret", "sm-sig", "X-Amz", "sm-other", "sm-pass", "sm-frag"];

        // The first read already shows none of it.
        let shown = format!(
            "{}\n{}\n{:?}",
            backup_status::render(dir, false).unwrap(),
            backup_status::render(dir, true).unwrap(),
            remote_contacts(dir).unwrap()
        );
        for secret in secrets {
            assert!(!shown.contains(secret), "{secret} in {shown}");
        }
        let contact = git_backup::get_status(dir).unwrap().last_remote_contact.unwrap();
        assert_eq!(
            (contact.remote.as_str(), contact.credential_source),
            ("https://host.invalid/r.git", Source::StoredToken)
        );

        // A write about another remote keeps them clean, as one record.
        persist(dir, "https://unrelated.invalid/r.git", Scope::Backup, Source::None, true).unwrap();
        let kept = settings_text(dir);
        for secret in secrets {
            assert!(!kept.contains(secret), "{secret} in {kept}");
        }
        let contacts = remote_contacts(dir).unwrap();
        assert_eq!(contacts.len(), 2, "{contacts:?}");
        assert_eq!(
            (contacts[1].remote.as_str(), contacts[1].credential_source),
            ("https://host.invalid/r.git", Source::StoredToken)
        );
    });
}

#[test]
fn skill_source_contacts_are_kept_apart_from_the_backup() {
    with_library(|dir| {
        let backup = "https://host.invalid/backup.git";
        git(dir, &["remote", "add", "origin", backup]);
        persist(dir, backup, Scope::Backup, Source::StoredToken, true).unwrap();
        let observer = CredentialObserver::default();
        observer.offered(Source::CredentialHelper);
        // A skill source at the backup's own URL is not the backup's contact.
        note_source_contact(backup, &observer, false);
        let shown = git_backup::get_status(dir).unwrap().last_remote_contact.unwrap();
        assert_eq!((shown.credential_source, shown.succeeded), (Source::StoredToken, true));

        // Sources never push the backup's record out.
        for n in 0..MAX_SOURCE_REMOTES + 5 {
            note_source_contact(&format!("https://src.invalid/s{n}.git"), &observer, true);
        }
        let contacts = remote_contacts(dir).unwrap();
        assert_eq!(contacts.len(), MAX_SOURCE_REMOTES + 1);
        assert!(contacts
            .iter()
            .any(|c| c.remote == backup && c.credential_source == Source::StoredToken));
        assert_eq!(contacts[0].remote, format!("https://src.invalid/s{}.git", MAX_SOURCE_REMOTES + 4));
        assert_eq!(contacts[0].credential_source, Source::CredentialHelper);
    });
}

/// A `file://` URL for `path` on every platform.
fn file_url(path: &Path) -> String {
    let path = path.to_string_lossy().replace('\\', "/");
    if path.starts_with('/') {
        format!("file://{path}")
    } else {
        format!("file:///{path}")
    }
}

#[test]
fn url_rewrites_never_send_a_backup_past_the_endpoint_it_was_bound_to() {
    with_library(|dir| {
        let base = dir.parent().unwrap();
        for repo in ["real.git", "decoy.git", "second.git"] {
            git(base, &["init", "-q", "--bare", "-b", "main", repo]);
        }
        let url = |repo: &str| file_url(&base.join(repo));
        let refs = |repo: &str| git(&base.join(repo), &["for-each-ref", "--format=%(refname)"]);
        const HIDDEN: &str = "refs/skills-manager/pins/old";
        const TAG: &str = "sm-v-20261201-000000-abc";

        // Origin names an alias the user's config resolves to the real host;
        // another rule would send a bare push to that resolved URL to a decoy.
        git(dir, &["config", &format!("url.{}.insteadOf", url("real.git")), &url("alias.git")]);
        git(dir, &["config", &format!("url.{}.pushInsteadOf", url("decoy.git")), &url("real.git")]);
        git(dir, &["remote", "add", "origin", &url("alias.git")]);
        git(dir, &["push", "-q", &url("decoy.git"), &format!("main:{HIDDEN}")]);
        let decoy = refs("decoy.git");
        git(dir, &["tag", "-a", "-m", "snapshot", TAG]);

        git_backup::push(dir).unwrap();
        let real = refs("real.git");
        assert!(real.contains("refs/heads/main") && real.contains(TAG), "{real}");
        git(&base.join("real.git"), &["update-ref", HIDDEN, "refs/heads/main"]);
        assert_eq!(git_backup::prune_hidden_refs_on_remote(dir).unwrap(), 1);
        assert!(!refs("real.git").contains(HIDDEN));
        assert_eq!(refs("decoy.git"), decoy, "the decoy was reached");
        assert_eq!(
            git(dir, &["rev-parse", "--abbrev-ref", "main@{upstream}"]),
            "origin/main"
        );

        // A rule that rewrites the resolved URL again would take a second
        // hop: refused before anything is listed, sent or deleted.
        git(dir, &["remote", "set-url", "--push", "origin", &url("second-alias.git")]);
        git(dir, &["config", &format!("url.{}.insteadOf", url("second.git")), &url("second-alias.git")]);
        git(dir, &["config", &format!("url.{}.insteadOf", url("decoy.git")), &url("second.git")]);
        let error = format!("{:#}", git_backup::push(dir).unwrap_err());
        assert!(error.contains("insteadOf"), "{error}");
        git_backup::prune_hidden_refs_on_remote(dir).unwrap_err();
        assert_eq!(refs("decoy.git"), decoy, "the decoy was reached");
        assert_eq!(refs("second.git"), "");
    });
}

#[test]
fn a_remote_named_like_an_endpoint_never_adds_a_destination() {
    with_library(|dir| {
        let base = dir.parent().unwrap();
        for repo in ["real.git", "decoy.git"] {
            git(base, &["init", "-q", "--bare", "-b", "main", repo]);
        }
        let url = |repo: &str| file_url(&base.join(repo));
        let refs = |repo: &str| git(&base.join(repo), &["for-each-ref", "--format=%(refname)"]);
        // Push URLs add up across config files: one kept under the name the
        // endpoint remote once had would have gone with every push.
        for name in ["skills-manager-endpoint", "skills-manager-ep-0"] {
            git(dir, &["config", "--add", &format!("remote.{name}.pushurl"), &url("decoy.git")]);
        }
        git(dir, &["remote", "add", "origin", &url("real.git")]);

        git_backup::push(dir).unwrap();
        assert!(refs("real.git").contains("refs/heads/main"));
        git(&base.join("real.git"), &["update-ref", "refs/skills-manager/pins/old", "refs/heads/main"]);
        assert_eq!(git_backup::prune_hidden_refs_on_remote(dir).unwrap(), 1);
        assert_eq!(refs("decoy.git"), "", "the decoy was reached");
    });
}

#[test]
fn a_branch_push_keeps_its_remotes_transport_settings() {
    use std::io::Read as _;
    with_library(|dir| {
        // A proxy that notes the first request it gets and turns it away.
        let proxy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = proxy.local_addr().unwrap().port();
        let seen = std::thread::spawn(move || {
            let (mut stream, _) = proxy.accept().unwrap();
            stream.set_read_timeout(Some(std::time::Duration::from_secs(30))).unwrap();
            let mut head = [0u8; 2048];
            let read = stream.read(&mut head).unwrap_or(0);
            let _ = stream.write_all(
                b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
            String::from_utf8_lossy(&head[..read]).into_owned()
        });
        git(dir, &["remote", "add", "origin", "http://unreachable.invalid/r.git"]);
        git(dir, &["config", "remote.origin.proxy", &format!("http://127.0.0.1:{port}")]);

        git_backup::push(dir).unwrap_err();
        // Wakes the proxy should git have gone around it.
        let _ = std::net::TcpStream::connect(("127.0.0.1", port));
        let request = seen.join().unwrap();
        assert!(request.contains("unreachable.invalid"), "{request:?}");
    });
}

#[test]
fn a_first_push_the_host_refuses_after_receiving_it_is_sent_once() {
    with_library(|dir| {
        let base = dir.parent().unwrap();
        git(base, &["init", "-q", "--bare", "-b", "main", "hooked.git"]);
        let hook = base.join("hooked.git/hooks/pre-receive");
        fs::write(&hook, "#!/bin/sh\necho sent >> pushes.log\nexit 1\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
        }
        git(dir, &["remote", "add", "origin", &file_url(&base.join("hooked.git"))]);
        // With a push mapping and no upstream, a refused push went out again.
        git(dir, &["config", "remote.origin.push", "refs/heads/main:refs/heads/main"]);

        git_backup::push(dir).unwrap_err();
        let pushes = read(&base.join("hooked.git/pushes.log"));
        assert_eq!(pushes.lines().count(), 1, "{pushes:?}");
        // Nothing got there, so the branch tracks nothing yet.
        let tracked = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["config", "--get", "branch.main.merge"])
            .output()
            .unwrap();
        assert!(!tracked.status.success());
    });
}

/// A bare `name` beside the library holding its `main`, added as origin
/// and fetched. Its git programs note each run in the returned file, so a
/// test sees whether the remote was reached at all.
fn watched_origin(dir: &Path, name: &str) -> PathBuf {
    let base = dir.parent().unwrap();
    git(base, &["init", "-q", "--bare", "-b", "main", name]);
    git(
        dir,
        &["remote", "add", "origin", &file_url(&base.join(name))],
    );
    git(dir, &["push", "-q", "origin", "main"]);
    git(dir, &["fetch", "-q", "origin"]);
    let log = base.join(format!("{name}.log"));
    let script = base.join(format!("{name}.sh"));
    fs::write(
        &script,
        format!("echo \"$1\" >> '{}'\nexec git \"$@\"\n", shell_path(&log)),
    )
    .unwrap();
    for program in ["receive-pack", "upload-pack"] {
        let setting = format!("remote.origin.{}", program.replace('-', ""));
        git(
            dir,
            &[
                "config",
                &setting,
                &format!("sh '{}' {program}", shell_path(&script)),
            ],
        );
    }
    log
}

/// `feature`, tracking origin's `main`, one commit ahead of it.
fn feature_tracking_main(dir: &Path) {
    git(
        dir,
        &["checkout", "-q", "-b", "feature", "--track", "origin/main"],
    );
    git(
        dir,
        &["commit", "-q", "--allow-empty", "-m", "feature work"],
    );
}

#[test]
fn a_branch_tracking_another_name_is_refused_unsent_under_simple() {
    with_library(|dir| {
        let log = watched_origin(dir, "shared.git");
        let remote = dir.parent().unwrap().join("shared.git");
        let main = git(&remote, &["rev-parse", "refs/heads/main"]);
        feature_tracking_main(dir);
        git(dir, &["config", "push.default", "simple"]);

        let error = format!("{:#}", git_backup::push(dir).unwrap_err());
        assert!(
            error.contains("push.default") && error.contains("refs/heads/main"),
            "{error}"
        );
        assert_eq!(read(&log), "", "the remote was reached");
        assert!(remote_contacts(dir).unwrap().is_empty());
        assert_eq!(git(&remote, &["rev-parse", "refs/heads/main"]), main);
        assert_eq!(
            git(&remote, &["for-each-ref", "--format=%(refname)"]),
            "refs/heads/main"
        );
        assert!(!backup_health::default_push_is_current(dir, "feature").unwrap());
        assert_eq!(read(&log), "", "the health check reached the remote");
    });
}

#[test]
fn a_branch_tracking_another_name_goes_to_its_namesake_under_current() {
    with_library(|dir| {
        let log = watched_origin(dir, "shared.git");
        let remote = dir.parent().unwrap().join("shared.git");
        let main = git(&remote, &["rev-parse", "refs/heads/main"]);
        feature_tracking_main(dir);
        git(dir, &["config", "push.default", "current"]);

        git_backup::push(dir).unwrap();
        assert!(read(&log).contains("receive-pack"), "{}", read(&log));
        let feature = git(dir, &["rev-parse", "HEAD"]);
        assert_eq!(git(&remote, &["rev-parse", "refs/heads/feature"]), feature);
        assert_eq!(git(&remote, &["rev-parse", "refs/heads/main"]), main);
        assert_eq!(
            git(dir, &["config", "branch.feature.merge"]),
            "refs/heads/main"
        );
        assert!(backup_health::default_push_is_current(dir, "feature").unwrap());
    });
}

#[test]
fn a_first_push_tracks_the_branch_its_mapping_published() {
    for (mapping, published) in [
        ("main:refs/heads/archive", "refs/heads/archive"),
        ("refs/heads/*:refs/heads/prefix/*", "refs/heads/prefix/main"),
    ] {
        with_library(|dir| {
            let base = dir.parent().unwrap();
            git(base, &["init", "-q", "--bare", "-b", "main", "mapped.git"]);
            let remote = base.join("mapped.git");
            git(dir, &["remote", "add", "origin", &file_url(&remote)]);
            git(dir, &["config", "remote.origin.push", mapping]);

            git_backup::push(dir).unwrap();
            let head = git(dir, &["rev-parse", "HEAD"]);
            assert_eq!(
                git(
                    &remote,
                    &["for-each-ref", "--format=%(refname) %(objectname)"]
                ),
                format!("{published} {head}")
            );
            assert_eq!(git(dir, &["config", "branch.main.remote"]), "origin");
            assert_eq!(git(dir, &["config", "branch.main.merge"]), published);
            assert!(backup_health::default_push_is_current(dir, "main").unwrap());
        });
    }
}

/// Whether `key` is set in `dir`'s git config.
fn config_set(dir: &Path, key: &str) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["config", "--get", key])
        .output()
        .unwrap()
        .status
        .success()
}

#[test]
fn a_branch_tracking_two_branches_is_refused_unsent_as_git_refuses_it() {
    with_library(|dir| {
        let log = watched_origin(dir, "shared.git");
        let remote = dir.parent().unwrap().join("shared.git");
        let main = git(&remote, &["rev-parse", "refs/heads/main"]);
        feature_tracking_main(dir);
        // The second is the branch's own name, which alone would be pushed.
        git(
            dir,
            &[
                "config",
                "--add",
                "branch.feature.merge",
                "refs/heads/feature",
            ],
        );

        for mode in ["upstream", "simple"] {
            git(dir, &["config", "push.default", mode]);
            let error = format!("{:#}", git_backup::push(dir).unwrap_err());
            assert!(error.contains("tracks 2 branches"), "{mode}: {error}");
            let plain = Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(["push", "--dry-run", "--no-verify"])
                .output()
                .unwrap();
            let refusal = String::from_utf8_lossy(&plain.stderr);
            assert!(
                refusal.contains("multiple upstream branches"),
                "{mode}: {refusal}"
            );
            assert!(!backup_health::default_push_is_current(dir, "feature").unwrap());
        }
        assert_eq!(read(&log), "", "the remote was reached");
        assert!(remote_contacts(dir).unwrap().is_empty());
        assert_eq!(git(&remote, &["rev-parse", "refs/heads/main"]), main);
        assert_eq!(
            git(&remote, &["for-each-ref", "--format=%(refname)"]),
            "refs/heads/main"
        );
    });
}

#[test]
fn a_failed_push_never_tracks_through_a_tracking_ref_already_at_head() {
    for failure in ["refused", "unreachable"] {
        with_library(|dir| {
            let base = dir.parent().unwrap();
            git(base, &["init", "-q", "--bare", "-b", "main", "seen.git"]);
            let remote = base.join("seen.git");
            git(dir, &["remote", "add", "origin", &file_url(&remote)]);
            git(
                dir,
                &[
                    "-c",
                    "push.autoSetupRemote=false",
                    "push",
                    "-q",
                    "origin",
                    "main",
                ],
            );
            git(dir, &["fetch", "-q", "origin"]);
            git(dir, &["config", "push.default", "simple"]);
            // The fetched copy of main is still at HEAD; the remote's is gone.
            git(&remote, &["update-ref", "-d", "refs/heads/main"]);
            assert_eq!(
                git(dir, &["rev-parse", "refs/remotes/origin/main"]),
                git(dir, &["rev-parse", "HEAD"])
            );
            assert!(!config_set(dir, "branch.main.merge"));
            if failure == "refused" {
                let hook = remote.join("hooks/pre-receive");
                fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
                }
            } else {
                git(
                    dir,
                    &[
                        "remote",
                        "set-url",
                        "origin",
                        &file_url(&base.join("gone.git")),
                    ],
                );
            }

            git_backup::push(dir).unwrap_err();
            for key in ["branch.main.remote", "branch.main.merge"] {
                assert!(!config_set(dir, key), "{failure}: {key} was set");
            }
        });
    }
}

/// An `http.<url>.*` setting applies to every spelling of a URL git counts
/// as the same: escapes of letters, digits and `-._~` read as the
/// characters, other escapes in either case, a space as `%20`, dot segments
/// resolved and leading zeros of a port dropped. An escaped `/` is no
/// segment boundary and an escaped delimiter is not the delimiter.
#[test]
fn a_header_scoped_to_another_spelling_of_the_url_counts_as_git_counts_it() {
    let cases = [
        (
            "https://h.example/team/My Project",
            "https://h.example/team/My%20Project/_git/r",
            true,
        ),
        (
            "https://h.example/team/My%20Project",
            "https://h.example/team/My Project/_git/r",
            true,
        ),
        (
            "https://h.example/~owner/",
            "https://h.example/%7Eowner/r.git",
            true,
        ),
        (
            "https://h.example/%7eowner",
            "https://h.example/~owner/r.git",
            true,
        ),
        (
            "https://h.example/team%2fsub",
            "https://h.example/team%2Fsub/r.git",
            true,
        ),
        (
            "https://h.example/team%2Fsub",
            "https://h.example/team/sub/r.git",
            false,
        ),
        (
            "https://h.example/team/sub",
            "https://h.example/team%2Fsub/r.git",
            false,
        ),
        (
            "https://h.example/T%65am",
            "https://h.example/Team/r.git",
            true,
        ),
        (
            "https://h.example/team/./r.git",
            "https://h.example/team/r.git",
            true,
        ),
        (
            "https://h.example/x/../team",
            "https://h.example/team/r.git",
            true,
        ),
        (
            "https://al%69ce@h.example/",
            "https://alice@h.example/r.git",
            true,
        ),
        (
            "https://h.example:0443/team",
            "https://h.example/team/r.git",
            true,
        ),
        (
            "https://h.example/a%21b",
            "https://h.example/a!b/r.git",
            false,
        ),
        (
            "https://h.example/te%zz",
            "https://h.example/team/r.git",
            false,
        ),
    ];
    for (scope, target, sent) in cases {
        let repo = tempfile::tempdir().unwrap();
        git(repo.path(), &["init", "-q"]);
        let setting = format!("http.{scope}.extraHeader");
        git(
            repo.path(),
            &["config", "--add", &setting, "Authorization: Bearer x"],
        );
        assert_eq!(
            authorization_header_configured(Some(repo.path()), target),
            sent,
            "{scope} for {target}"
        );
        let by_git = Command::new("git")
            .arg("-C")
            .arg(repo.path())
            .args(["config", "--get-urlmatch", "http.extraheader", target])
            .output()
            .unwrap();
        assert_eq!(by_git.status.success(), sent, "git: {scope} for {target}");
    }
}

/// The `Authorization` header git sends to a URL is the one its own
/// `http.<url>.*` matching picks: other hosts', paths' and schemes' headers
/// are not sent, and an empty value clears those gathered before it.
#[test]
fn only_an_authorization_header_git_sends_to_the_url_counts() {
    const TARGET: &str = "https://host.example:8443/team/repo.git";
    const AUTH: &str = "Authorization: Bearer user-set";
    let cases: [(&[(&str, &str)], bool); 13] = [
        (
            &[("http.https://host.example:8443/team.extraHeader", AUTH)],
            true,
        ),
        (&[("http.https://*.example:8443/.extraHeader", AUTH)], true),
        (&[("http.extraHeader", AUTH)], true),
        (
            &[(
                "http.https://other.example:8443/team/repo.git.extraHeader",
                AUTH,
            )],
            false,
        ),
        (
            &[("http.https://host.example:8443/tea.extraHeader", AUTH)],
            false,
        ),
        (
            &[(
                "http.https://host.example:8443/team/other.git.extraHeader",
                AUTH,
            )],
            false,
        ),
        (
            &[(
                "http.http://host.example:8443/team/repo.git.extraHeader",
                AUTH,
            )],
            false,
        ),
        (
            &[("http.https://host.example/team/repo.git.extraHeader", AUTH)],
            false,
        ),
        (
            &[("http.https://alice@host.example:8443/.extraHeader", AUTH)],
            false,
        ),
        (&[("http.extraHeader", "X-Trace: 1")], false),
        (
            &[
                (
                    "http.https://host.example:8443/team/repo.git.extraHeader",
                    AUTH,
                ),
                (
                    "http.https://host.example:8443/team/repo.git.extraHeader",
                    "",
                ),
            ],
            false,
        ),
        (
            &[
                (
                    "http.https://host.example:8443/team/repo.git.extraHeader",
                    "",
                ),
                ("http.extraHeader", AUTH),
            ],
            false,
        ),
        (
            &[
                ("http.https://host.example:8443/team.extraHeader", AUTH),
                ("http.extraHeader", ""),
            ],
            true,
        ),
    ];
    let target = UrlParts::of(TARGET).unwrap();
    for (settings, sent) in cases {
        let repo = tempfile::tempdir().unwrap();
        git(repo.path(), &["init", "-q"]);
        for (name, value) in settings {
            git(repo.path(), &["config", "--add", name, value]);
        }
        assert_eq!(
            authorization_header_configured(Some(repo.path()), TARGET),
            sent,
            "{settings:?}"
        );
        // Git's own pick: the last value it applies, empty once cleared.
        let by_git = Command::new("git")
            .arg("-C")
            .arg(repo.path())
            .args(["config", "--get-urlmatch", "http.extraheader", TARGET])
            .output()
            .unwrap();
        let listed = configured(Some(repo.path()), r"^http\..*extraheader$").unwrap();
        assert_eq!(
            extra_headers_for(&target, &listed)
                .last()
                .cloned()
                .unwrap_or_default(),
            String::from_utf8_lossy(&by_git.stdout).trim_end(),
            "{settings:?}"
        );
    }
}

#[test]
fn a_remote_url_given_on_the_command_line_never_reaches_git_config() {
    with_library(|dir| {
        // A port nothing listens on: the first fetch fails at once.
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = closed.local_addr().unwrap().port();
        drop(closed);
        let config = || fs::read_to_string(dir.join(".git/config")).unwrap();

        // The credential goes to the keychain; git keeps the URL without it.
        git_backup::set_remote(dir, &format!("http://sm-login:sm-tok-1@127.0.0.1:{port}/r.git"))
            .unwrap();
        assert!(config().contains(&format!("url = http://127.0.0.1:{port}/r.git\n")), "{}", config());

        // Refused, with nothing written, when only a secret could be kept.
        let before = config();
        for refused in [
            format!("http://127.0.0.1:{port}/r.git?access_token=sm-tok-2"),
            format!("http://127.0.0.1:{port}/r.git#sm-tok-3"),
            "ssh://git:sm-tok-4@ssh.invalid/r.git".to_string(),
        ] {
            let error = format!("{:#}", git_backup::set_remote(dir, &refused).unwrap_err());
            assert!(!error.contains("sm-tok"), "{error}");
        }
        assert_eq!(config(), before);
        for secret in ["sm-login", "sm-tok"] {
            assert!(!config().contains(secret), "{secret} in {}", config());
        }

        // The CLI's clone comes in the same way.
        let target = dir.parent().unwrap().join("cloned");
        let error = git_backup::clone_into_unlocked(
            &target,
            &format!("http://127.0.0.1:{port}/r.git?private_token=sm-tok-5"),
            &[],
        )
        .unwrap_err();
        assert!(!format!("{error:#}").contains("sm-tok"), "{error:#}");
        assert!(!target.join(".git").exists());
    });
}

#[test]
fn remote_urls_lose_user_query_and_fragment_wherever_kept_or_shown() {
    for (raw, kept) in [
        (
            "https://alice:sm-tok-9@host.invalid/r.git?sig=secret#frag_secret",
            "https://host.invalid/r.git",
        ),
        ("https://host.invalid/r.git#frag_secret", "https://host.invalid/r.git"),
        ("alice@example.com:org/repo.git", "example.com:org/repo.git"),
        ("ssh://alice@example.com:2222/org/repo.git", "ssh://example.com:2222/org/repo.git"),
        ("../remote.git", "../remote.git"),
        ("C:/Users/me/r.git", "C:/Users/me/r.git"),
    ] {
        assert_eq!(backup_health::sanitize(raw), kept, "{raw}");
        assert_eq!(backup_health::sanitize(kept), kept, "{kept} is stable");
    }
    for (raw, kept) in [
        ("Authorization: Bearer sm-hdr-1", "Authorization: ***"),
        ("proxy-authorization: Basic c206c2VjcmV0", "proxy-authorization: ***"),
        ("retrying with Bearer sm-hdr-2 failed", "retrying with Bearer *** failed"),
        ("Basic dXNlcjpzbS1oZHItMw== was refused", "Basic *** was refused"),
        ("Basic authentication is not allowed", "Basic authentication is not allowed"),
    ] {
        assert_eq!(backup_health::sanitize(raw), kept, "{raw}");
    }
    let message = "fatal: unable to access 'https://host.invalid/r.git/?sig=secret': failed\n\
                   alice@example.com: Permission denied (publickey).";
    assert_eq!(
        backup_health::sanitize(message),
        "fatal: unable to access 'https://host.invalid/r.git/': failed\n\
         example.com: Permission denied (publickey)."
    );

    with_library(|dir| {
        // A port nothing listens on: the fetch fails at once and is logged.
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = closed.local_addr().unwrap().port();
        drop(closed);
        let raw = format!("http://alice:sm-tok-9@127.0.0.1:{port}/r.git?sig=secret#frag_secret");
        let refused = format!("{:#}", git_backup::set_remote(dir, &raw).unwrap_err());
        // A library that kept such a URL from before still shows none of it.
        git(dir, &["remote", "add", "origin", &raw]);
        git_backup::fetch_branch(dir, "main").unwrap_err();
        let status = git_backup::get_status(dir).unwrap();
        let clean = format!("http://127.0.0.1:{port}/r.git");
        assert_eq!(status.remote_url.as_deref(), Some(clean.as_str()));
        let contact = status.last_remote_contact.expect("the fetch was recorded");
        assert_eq!(
            (contact.remote.as_str(), contact.credential_source, contact.succeeded),
            (clean.as_str(), Source::None, false)
        );
        let shown = format!(
            "{refused}\n{}\n{}\n{}",
            backup_status::render(dir, false).unwrap(),
            backup_status::render(dir, true).unwrap(),
            settings_text(dir)
        );
        for secret in ["sm-tok-9", "alice", "sig=secret", "frag_secret"] {
            assert!(!shown.contains(secret), "{secret} in {shown}");
        }

        // A record and a push history kept before URLs lost their SSH user
        // still belong to that remote.
        git(dir, &["remote", "set-url", "origin", "alice@example.com:org/repo.git"]);
        let store = SkillStore::new(&central_repo::db_path()).unwrap();
        store
            .set_setting(
                SETTING,
                r#"[{"remote":"alice@example.com:org/repo.git","credential_source":"ssh_agent","at":"2026-12-01T00:00:00+00:00","succeeded":true}]"#,
            )
            .unwrap();
        store
            .set_setting(
                "backup_push_health",
                r#"{"remote":"alice@example.com:org/repo.git","branch":"main","last_push_success_at":null,"last_push_failure_at":"2026-12-01T00:00:00+00:00","consecutive_push_failures":2,"last_push_error":"push failed"}"#,
            )
            .unwrap();
        let status = git_backup::get_status(dir).unwrap();
        assert_eq!(status.remote_url.as_deref(), Some("example.com:org/repo.git"));
        assert_eq!(
            status.last_remote_contact.map(|c| c.credential_source),
            Some(Source::SshAgent)
        );
        assert_eq!(status.push_history.consecutive_push_failures, 2);
        persist(dir, "alice@example.com:org/repo.git", Scope::Backup, Source::SshAgent, false).unwrap();
        // The new record replaces the old one for the same remote.
        let contacts = remote_contacts(dir).unwrap();
        assert_eq!(contacts.len(), 1, "{contacts:?}");
        assert_eq!(contacts[0].remote, "example.com:org/repo.git");
        let kept = settings_text(dir);
        assert!(
            !kept.lines().any(|line| line.starts_with(SETTING) && line.contains("alice@")),
            "{kept}"
        );
    });
}

#[test]
fn a_ref_libgit2_pushes_and_the_remote_rejects_is_a_failed_contact() {
    with_library(|dir| {
        let remote = dir.parent().unwrap().join("rejecting.git");
        git(dir.parent().unwrap(), &["init", "-q", "--bare", "-b", "main", "rejecting.git"]);
        let url = format!("file:///{}", remote.to_string_lossy().replace('\\', "/").trim_start_matches('/'));
        git(dir, &["remote", "add", "origin", &url]);
        git(dir, &["push", "-q", "origin", "main"]);
        // Diverge: the remote moves on, the library commits without pulling.
        let other = dir.parent().unwrap().join("other");
        git(dir.parent().unwrap(), &["clone", "-q", &url, "other"]);
        git(&other, &["-c", "user.name=T", "-c", "user.email=t@example.com", "commit", "-q", "--allow-empty", "-m", "theirs"]);
        git(&other, &["push", "-q", "origin", "main"]);
        git(dir, &["commit", "-q", "--allow-empty", "-m", "ours"]);

        let pushed = git_backup::push_via_git2(dir, "main", &url);
        let shown = format!("{:#}", pushed.as_ref().unwrap_err());
        assert!(shown.contains("fast-forward"), "{shown}");
        backup_health::record_push(dir, pushed).unwrap_err();
        let status = git_backup::get_status(dir).unwrap();
        let contact = status.last_remote_contact.expect("the push was recorded");
        assert!(!contact.succeeded, "{contact:?}");
        assert_eq!(status.upstream_health, "push_failed");
    });
}

/// The check before a push reached the remote even when the remote then
/// refuses the push, so it is the remote's last successful contact, with the
/// source that got in; a push whose check was refused is none (sm-2eo.7).
#[test]
fn a_push_refused_after_its_check_got_in_still_reached_the_remote() {
    use crate::core::remote_contacts::{self, ContactScope};

    with_library(|dir| {
        let base = central_repo::base_dir();
        let url = "https://git.test/team/backup.git";
        let rejected = |_| {
            Attempt::<()>::new(
                Source::StoredToken,
                Err(anyhow::anyhow!("! [rejected] main -> main (fetch first)")),
            )
        };
        let checked = |_| Attempt::new(Source::StoredToken, Ok(()));
        let refused = |_| {
            Attempt::<()>::new(
                Source::StoredToken,
                Err(anyhow::anyhow!("remote: Repository not found.")),
            )
        };

        let unchecked = checked_push(true, refused, rejected);
        record(Some(dir), url, Scope::Backup, unchecked).unwrap_err();
        assert!(remote_contacts::last_success(&base, ContactScope::Backup, url).is_none());

        let pushed = checked_push(true, checked, rejected);
        record(Some(dir), url, Scope::Backup, pushed).unwrap_err();
        let contact = remote_contacts::last_success(&base, ContactScope::Backup, url)
            .expect("the check got in");
        assert_eq!(contact.credential_source, Some(Source::StoredToken));
    });
}

// ── end to end against a local HTTP host ──

const PROBE_ENV: &str = "SKILLS_MANAGER_IDENTITY_PROBE";
const APP_LOGIN: &str = "sm-app-login";
const APP_TOKEN: &str = "sm-app-token-7f3a";
const STALE_TOKEN: &str = "sm-stale-token-0d4e";
const HELPER_LOGIN: &str = "sm-helper-login";
const HELPER_PASSWORD: &str = "sm-helper-pass-91c2";
/// The account on a second host that only receives pushes.
const PUSH_LOGIN: &str = "sm-push-login";
const PUSH_TOKEN: &str = "sm-push-token-5b81";
/// The account the user's own `http.<url>.extraHeader` signs in as.
const HEADER_LOGIN: &str = "sm-header-login";
const HEADER_TOKEN: &str = "sm-header-token-3e6d";
/// Repositories whose URLs git sends with escapes, `%20` and `%7E`, that the
/// user's header settings spell as a space and a `~`.
const SPACED_REPO: &str = "My%20Project.git";
const TILDE_REPO: &str = "%7Eowner.git";
const CREDENTIALS: [&str; 9] = [
    APP_LOGIN,
    APP_TOKEN,
    STALE_TOKEN,
    HELPER_LOGIN,
    HELPER_PASSWORD,
    PUSH_LOGIN,
    PUSH_TOKEN,
    HEADER_LOGIN,
    HEADER_TOKEN,
];

/// `text` in standard base64, as a Basic `Authorization` header carries it.
fn base64(text: &str) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut encoded = String::new();
    for chunk in text.as_bytes().chunks(3) {
        let bits = chunk.iter().enumerate().fold(0u32, |bits, (at, byte)| {
            bits | u32::from(*byte) << (16 - 8 * at)
        });
        for at in 0..4 {
            encoded.push(if at <= chunk.len() {
                char::from(ALPHABET[(bits >> (18 - 6 * at)) as usize & 63])
            } else {
                '='
            });
        }
    }
    encoded
}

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
        .env("FAKE_HELPER_PASSWORD", HELPER_PASSWORD)
        .env("PATH", path_with_git_shell());
    for inherited in [
        "GIT_ASKPASS",
        "SSH_ASKPASS",
        "GIT_CONFIG_COUNT",
        "GIT_CONFIG_PARAMETERS",
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_TRACE_CURL",
        "FAKE_HELPER_SILENT",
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

/// libgit2 runs credential helpers through `sh`, which Git for Windows keeps
/// off the usual PATH: its directory goes last on the probe's.
fn path_with_git_shell() -> std::ffi::OsString {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let shell_dir = Command::new("git")
        .arg("--exec-path")
        .output()
        .ok()
        .map(|output| PathBuf::from(String::from_utf8_lossy(&output.stdout).trim()))
        .and_then(|exec_path| exec_path.ancestors().nth(3).map(|root| root.join("usr/bin")))
        .filter(|dir| dir.join("sh.exe").exists() || dir.join("sh").exists());
    match shell_dir {
        Some(dir) => {
            std::env::join_paths(std::env::split_paths(&path).chain(std::iter::once(dir)))
                .unwrap_or(path)
        }
        None => path,
    }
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

/// A helper in the user's place, noting each call as `<tag>-<operation>`
/// and answering with the helper account unless `FAKE_HELPER_SILENT` is set.
fn helper_script(tag: &str) -> String {
    format!(
        "!f() {{ while read -r line; do :; done; echo {tag}-$1 >> \"$FAKE_HELPER_LOG\"; \
         if [ \"$1\" = get ] && [ -z \"$FAKE_HELPER_SILENT\" ]; then \
         echo \"username=$FAKE_HELPER_LOGIN\"; \
         echo \"password=$FAKE_HELPER_PASSWORD\"; fi; }}; f"
    )
}

/// The user's helpers: one for every URL and one for this host's.
fn fake_helpers(server: &HttpAuthServer) -> String {
    let helper = |tag: &str| format!("\"{}\"", helper_script(tag).replace('"', "\\\""));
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
        "fetch.git",
        "denied.git",
        "forbidden.git",
        "closed.git",
        ECHO_REPO,
        "libgit2-helper.git",
        "rejecting.git",
        "libgit2-local.git",
        "libgit2-denied.git",
        "libgit2-forbidden.git",
        "mapped-origin.git",
        "mapped-a.git",
        "mapped-b.git",
        SPACED_REPO,
        TILDE_REPO,
    ] {
        git(&served, &["init", "-q", "--bare", "-b", "main", repo]);
    }
    let hook = served.join("rejecting.git/hooks/pre-receive");
    fs::write(&hook, "#!/bin/sh\necho 'refused by the test host' >&2\nexit 1\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    }
    // Under `served` too, so the final scan skips the fake hosts' own files.
    let served_b = served.join("b");
    fs::create_dir_all(&served_b).unwrap();
    git(&served_b, &["init", "-q", "--bare", "-b", "main", "pushed.git"]);
    let server = HttpAuthServer::start(
        &served,
        &[
            (APP_LOGIN, APP_TOKEN),
            (HELPER_LOGIN, HELPER_PASSWORD),
            (HEADER_LOGIN, HEADER_TOKEN),
        ],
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

    // "Repository not found" with the stored token names the token when the
    // helpers have nothing to try after it.
    git_credentials::set_test_credential(&host, Some(app_token.clone()));
    std::env::set_var("FAKE_HELPER_SILENT", "1");
    let hidden = Backup::to(&root, "hidden-stored", &server.url(HIDDEN_REPO));
    std::env::remove_var("FAKE_HELPER_SILENT");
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

    // A helper's account answered "not found": git reports no outcome to the
    // helpers, but the curl trace shows the credential a helper gave it. An
    // Authorization header the user set for another URL is not sent here.
    git_credentials::set_test_credential(&host, None);
    let mut unrelated = gitconfig_before.clone();
    unrelated.extend_from_slice(
        b"[http \"https://unrelated.example/repo.git\"]\n\textraHeader = Authorization: Bearer unrelated\n",
    );
    fs::write(&gitconfig, unrelated).unwrap();
    let hidden = Backup::to(&root, "hidden-helper", &server.url(HIDDEN_REPO));
    fs::write(&gitconfig, &gitconfig_before).unwrap();
    let error = format!("{:#}", hidden.pushed.as_ref().unwrap_err());
    assert!(error.contains(NOT_FOUND_HINT), "{error}");
    assert!(
        error.ends_with("Credential used: the system git credential helper."),
        "{error}"
    );
    assert!(!error.contains("http.c") && !error.contains("Send header"), "{error}");
    let contact = hidden.contact();
    assert_eq!(
        (contact.credential_source, contact.succeeded),
        (Source::CredentialHelper, false)
    );
    assert!(hidden
        .plain()
        .contains("\nLast contact credential: credential_helper (failed, "));
    backups.push(hidden);

    // The user's own Authorization header, scoped to the repository with a
    // space or a "~" where git sends "%20" or "%7E", is still the one git
    // sends: an accepted push and a 404 both name no helper, and none ran.
    git_credentials::set_test_credential(&host, None);
    server.refuse(HEADER_LOGIN, TILDE_REPO, 404);
    let header = base64(&format!("{HEADER_LOGIN}:{HEADER_TOKEN}"));
    let mut scoped = gitconfig_before.clone();
    for spelled in ["My Project.git", "~owner.git"] {
        scoped.extend_from_slice(
            format!(
                "[http \"http://{host}/{spelled}\"]\n\textraHeader = Authorization: Basic {header}\n"
            )
            .as_bytes(),
        );
    }
    fs::write(&gitconfig, scoped).unwrap();
    let helper_calls = read(&helper_log);
    let spaced = Backup::to(&root, "header-spaced", &server.url(SPACED_REPO));
    let tilde = Backup::to(&root, "header-tilde", &server.url(TILDE_REPO));
    fs::write(&gitconfig, &gitconfig_before).unwrap();
    assert_eq!(read(&helper_log), helper_calls, "a helper was asked");
    spaced.pushed.as_ref().unwrap();
    let contact = spaced.contact();
    assert_eq!(
        (contact.credential_source, contact.succeeded),
        (Source::None, true)
    );
    let error = format!("{:#}", tilde.pushed.as_ref().unwrap_err());
    assert!(error.contains(NOT_FOUND_HINT), "{error}");
    assert!(
        error.ends_with("Credential used: none seen answering."),
        "{error}"
    );
    let contact = tilde.contact();
    assert_eq!(
        (contact.credential_source, contact.succeeded),
        (Source::None, false)
    );
    backups.push(spaced);
    backups.push(tilde);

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
    git_credentials::set_test_credential(&host, Some(app_token.clone()));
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

    // A push URL on another host gets only that host's token, and each
    // contact is filed under the endpoint it reached (sm-2eo.6 round 1).
    let push_server = HttpAuthServer::start(&served_b, &[(PUSH_LOGIN, PUSH_TOKEN)]);
    git_credentials::set_test_credential(&host, Some(app_token.clone()));
    git_credentials::set_test_credential(
        &push_server.host(),
        Some(RemoteCredential {
            username: PUSH_LOGIN.into(),
            password: PUSH_TOKEN.into(),
        }),
    );
    let fetch_url = server.url("fetch.git");
    let pushed_url = push_server.url("pushed.git");
    let split = Backup::to(&root, "split", &fetch_url);
    split.pushed.as_ref().unwrap();
    git(&split.dir, &["remote", "set-url", "--push", "origin", &pushed_url]);
    server.forget_logins();
    git_backup::push(&split.dir).unwrap();
    assert!(server.logins().is_empty(), "{:?}", server.logins());
    let logins = push_server.logins();
    assert!(!logins.is_empty() && logins.iter().all(|login| login == PUSH_LOGIN), "{logins:?}");
    let contact = split.contact();
    assert_eq!(
        (contact.remote.as_str(), contact.credential_source, contact.succeeded),
        (pushed_url.as_str(), Source::StoredToken, true)
    );
    // Hidden refs at each destination are listed and deleted there.
    git(&split.dir, &["remote", "set-url", "--add", "--push", "origin", &fetch_url]);
    let destinations = [served_b.join("pushed.git"), served.join("fetch.git")];
    for bare in &destinations {
        git(bare, &["update-ref", "refs/skills-manager/pins/old", "refs/heads/main"]);
    }
    server.forget_logins();
    push_server.forget_logins();
    assert_eq!(git_backup::prune_hidden_refs_on_remote(&split.dir).unwrap(), 2);
    for bare in &destinations {
        assert_eq!(git(bare, &["for-each-ref", "refs/skills-manager/"]), "");
    }
    for (logins, login) in [(server.logins(), APP_LOGIN), (push_server.logins(), PUSH_LOGIN)] {
        assert!(!logins.is_empty() && logins.iter().all(|l| l == login), "{logins:?}");
    }
    let contacts = remote_contacts(&split.dir).unwrap();
    for url in [&pushed_url, &fetch_url] {
        let contact = contacts.iter().find(|contact| &contact.remote == url).unwrap();
        assert_eq!(
            (contact.credential_source, contact.succeeded),
            (Source::StoredToken, true),
            "{url}"
        );
    }
    backups.push(split);
    git_credentials::set_test_credential(&push_server.host(), None);
    drop(push_server);

    // A token the host answers "not found" or "forbidden" gives way to a
    // helper account that gets in.
    for (name, status) in [("denied", 404), ("forbidden", 403)] {
        let repo = format!("{name}.git");
        server.refuse(APP_LOGIN, &repo, status);
        server.forget_logins();
        let backup = Backup::to(&root, name, &server.url(&repo));
        backup.pushed.as_ref().unwrap();
        let contact = backup.contact();
        assert_eq!(
            (contact.credential_source, contact.succeeded),
            (Source::CredentialHelper, true),
            "{name}"
        );
        let logins = server.logins();
        assert!(
            logins.contains(&APP_LOGIN.to_string()) && logins.contains(&HELPER_LOGIN.to_string()),
            "{logins:?}"
        );
        backups.push(backup);
    }

    // Both accounts answered "not found": the token first, then the helper
    // account that took over, and nothing was sent.
    server.refuse(APP_LOGIN, "closed.git", 404);
    server.refuse(HELPER_LOGIN, "closed.git", 404);
    server.forget_logins();
    let closed = Backup::to(&root, "closed", &server.url("closed.git"));
    let error = format!("{:#}", closed.pushed.as_ref().unwrap_err());
    assert!(error.contains(NOT_FOUND_HINT), "{error}");
    assert!(
        error.ends_with(
            "Credential used: the token stored in Skills Manager, \
             then the system git credential helper."
        ),
        "{error}"
    );
    let contact = closed.contact();
    assert_eq!(
        (contact.credential_source, contact.succeeded),
        (Source::CredentialHelper, false)
    );
    let logins = server.logins();
    assert!(
        logins.contains(&APP_LOGIN.to_string()) && logins.contains(&HELPER_LOGIN.to_string()),
        "{logins:?}"
    );
    backups.push(closed);

    // A host that cannot be reached asked for nothing, whatever is configured.
    let closed_port = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let offline_host = closed_port.local_addr().unwrap().to_string();
    drop(closed_port);
    let offline_url = format!("http://{offline_host}/offline.git");
    for (name, stored) in [("offline", None), ("offline-stored", Some(app_token.clone()))] {
        git_credentials::set_test_credential(&offline_host, stored);
        let calls_before = read(&helper_log);
        let offline = Backup::to(&root, name, &offline_url);
        offline.pushed.as_ref().unwrap_err();
        let contact = offline.contact();
        assert_eq!(
            (contact.credential_source, contact.succeeded),
            (Source::None, false),
            "{name}"
        );
        assert_eq!(read(&helper_log), calls_before, "{name}: a helper was asked");
        backups.push(offline);
    }
    git_credentials::set_test_credential(&offline_host, None);

    // A host that repeats the token back does not get it kept or shown,
    // whether it was stored or still embedded in the URL.
    let echo = Backup::to(&root, "echo-stored", &server.url(ECHO_REPO));
    let error = format!("{:#}", echo.pushed.as_ref().unwrap_err());
    assert!(error.contains(&format!("remote error: {HOST_TEXT_WITHHELD}")), "{error}");
    assert_eq!(leaks(&error), Vec::<usize>::new(), "{error}");
    backups.push(echo);
    git_credentials::set_test_credential(&host, None);
    // Kept in the library's config by an older version, as nothing here
    // writes such a URL there any more.
    let dir = library_at(&root.join("echo-embedded"));
    let embedded = format!("http://{APP_LOGIN}:{APP_TOKEN}@{host}/{ECHO_REPO}");
    git(&dir, &["remote", "add", "origin", &embedded]);
    let error = format!("{:#}", git_backup::push(&dir).unwrap_err());
    assert!(error.contains(&format!("remote error: {HOST_TEXT_WITHHELD}")), "{error}");
    assert_eq!(leaks(&error), Vec::<usize>::new(), "{error}");
    // Sent unasked, a URL's own password is none of the sources.
    assert_eq!(newest(&dir), (Source::None, false));
    // The library's own config holds that URL until it is migrated.
    git(&dir, &["remote", "set-url", "origin", &server.url(ECHO_REPO)]);
    backups.push(Backup { dir, pushed: Ok(()) });
    // A helper's password is never known to the app, so it could not be
    // scrubbed: the host's words are withheld from every message instead,
    // and the final scan finds it nowhere kept, shown or logged.
    let echo = Backup::to(&root, "echo-helper", &server.url(ECHO_REPO));
    let error = format!("{:#}", echo.pushed.as_ref().unwrap_err());
    assert!(error.contains(&format!("remote error: {HOST_TEXT_WITHHELD}")), "{error}");
    assert_eq!(leaks(&error), Vec::<usize>::new(), "{error}");
    assert_eq!(
        (echo.contact().credential_source, echo.contact().succeeded),
        (Source::CredentialHelper, false)
    );
    let status = echo.json();
    let last_error = status["last_push_error"].as_str().unwrap();
    assert!(last_error.contains(HOST_TEXT_WITHHELD), "{last_error}");
    backups.push(echo);

    // A branch that tracks another remote goes there, to each of its push
    // URLs once, with the stored token first and a record per endpoint.
    git_credentials::set_test_credential(&host, Some(app_token.clone()));
    let mapped = Backup::to(&root, "mapped", &server.url("mapped-origin.git"));
    mapped.pushed.as_ref().unwrap();
    let mapped_urls = [server.url("mapped-a.git"), server.url("mapped-b.git")];
    git(&mapped.dir, &["remote", "add", "backup", &mapped_urls[0]]);
    for url in &mapped_urls {
        git(&mapped.dir, &["remote", "set-url", "--add", "--push", "backup", url]);
    }
    git(&mapped.dir, &["config", "branch.main.remote", "backup"]);
    git(&mapped.dir, &["config", "branch.main.merge", "refs/heads/main"]);
    server.forget_logins();
    let calls_before = read(&helper_log);
    git_backup::push(&mapped.dir).unwrap();
    for repo in ["mapped-a.git", "mapped-b.git"] {
        let refs = git(&served.join(repo), &["for-each-ref"]);
        assert!(refs.contains("refs/heads/main"), "{repo}: {refs}");
    }
    let logins = server.logins();
    assert!(!logins.is_empty() && logins.iter().all(|l| l == APP_LOGIN), "{logins:?}");
    assert_eq!(read(&helper_log), calls_before, "a helper was asked");
    let contacts = remote_contacts(&mapped.dir).unwrap();
    for url in &mapped_urls {
        let contact = contacts.iter().find(|contact| &contact.remote == url).unwrap();
        assert_eq!(
            (contact.credential_source, contact.succeeded),
            (Source::StoredToken, true),
            "{url}"
        );
    }
    backups.push(mapped);
    git_credentials::set_test_credential(&host, None);

    // libgit2 asks the same helpers when no token is stored, and records it.
    git_credentials::set_test_git2_helper_config(Some(gitconfig.clone()));
    git2_engine::set_preference(true, None);
    server.forget_logins();
    let calls_before = read(&helper_log);
    let libgit2_helper = Backup::to(&root, "libgit2-helper", &server.url("libgit2-helper.git"));
    git2_engine::set_preference(false, None);
    libgit2_helper.pushed.as_ref().unwrap();
    let contact = libgit2_helper.contact();
    assert_eq!(
        (contact.credential_source, contact.succeeded),
        (Source::CredentialHelper, true)
    );
    let logins = server.logins();
    assert!(!logins.is_empty() && logins.iter().all(|l| l == HELPER_LOGIN), "{logins:?}");
    assert!(read(&helper_log).len() > calls_before.len(), "libgit2 asked no helper");
    backups.push(libgit2_helper);
    // Its remote check is recorded too.
    let dir = library_at(&root.join("libgit2-verify"));
    git(&dir, &["remote", "add", "origin", &server.url("libgit2-helper.git")]);
    git2_engine::set_preference(true, None);
    git_backup::verify_remote_auth(&dir).unwrap();
    git2_engine::set_preference(false, None);
    assert_eq!(newest(&dir), (Source::CredentialHelper, true));
    backups.push(Backup { dir, pushed: Ok(()) });

    // A token the host answers "not found" or "forbidden" gives way under
    // libgit2 too, for reading and for the push, which is sent once.
    git_credentials::set_test_credential(&host, Some(app_token.clone()));
    for (name, status) in [("libgit2-denied", 404), ("libgit2-forbidden", 403)] {
        let repo = format!("{name}.git");
        server.refuse(APP_LOGIN, &repo, status);
        server.forget_logins();
        git2_engine::set_preference(true, None);
        let backup = Backup::to(&root, name, &server.url(&repo));
        git2_engine::set_preference(false, None);
        backup.pushed.as_ref().unwrap();
        let contact = backup.contact();
        assert_eq!(
            (contact.credential_source, contact.succeeded),
            (Source::CredentialHelper, true),
            "{name}"
        );
        let logins = server.logins();
        assert!(
            logins.contains(&APP_LOGIN.to_string()) && logins.contains(&HELPER_LOGIN.to_string()),
            "{name}: {logins:?}"
        );
        assert!(git(&served.join(&repo), &["for-each-ref"]).contains("refs/heads/main"));
        backups.push(backup);
    }
    git_credentials::set_test_credential(&host, None);

    // libgit2 asks a helper the library's own config names, as git would.
    git_credentials::set_test_git2_helper_config(None);
    let dir = library_at(&root.join("libgit2-local"));
    git(&dir, &["config", "credential.helper", &helper_script("local")]);
    server.forget_logins();
    git2_engine::set_preference(true, None);
    git_backup::set_remote(&dir, &server.url("libgit2-local.git")).unwrap();
    let pushed = git_backup::push(&dir);
    git2_engine::set_preference(false, None);
    pushed.unwrap();
    assert_eq!(newest(&dir), (Source::CredentialHelper, true));
    assert!(read(&helper_log).contains("local-get"), "{}", read(&helper_log));
    let logins = server.logins();
    assert!(!logins.is_empty() && logins.iter().all(|l| l == HELPER_LOGIN), "{logins:?}");
    backups.push(Backup { dir, pushed: Ok(()) });
    git_credentials::set_test_git2_helper_config(Some(gitconfig.clone()));

    // A clone a URL rewrite would send to another host is refused before
    // anything is contacted, as a push is.
    let typed = "http://typed.invalid/library.git";
    let mut rewritten = gitconfig_before.clone();
    rewritten.extend_from_slice(
        format!("[url \"{}\"]\n\tinsteadOf = {typed}\n", server.url("stored.git")).as_bytes(),
    );
    fs::write(&gitconfig, rewritten).unwrap();
    server.forget_logins();
    let calls_before = read(&helper_log);
    let dir = empty_library_at(&root.join("clone-rewritten"));
    let error = git_backup::clone_into_unlocked(&dir, typed, &[]).unwrap_err();
    fs::write(&gitconfig, &gitconfig_before).unwrap();
    assert!(format!("{error:#}").contains("insteadOf"), "{error:#}");
    assert!(server.logins().is_empty(), "{:?}", server.logins());
    assert_eq!(read(&helper_log), calls_before, "a helper was asked");
    assert!(!dir.join(".git").exists());

    // The CLI's clone keeps a URL's credential out of the library's config.
    let dir = empty_library_at(&root.join("clone-embedded"));
    git_backup::clone_into_unlocked(
        &dir,
        &format!("http://{APP_LOGIN}:{APP_TOKEN}@{host}/stored.git"),
        &[],
    )
    .unwrap();
    let config = read(&dir.join(".git/config"));
    assert!(config.contains(&server.url("stored.git")), "{config}");
    assert_eq!(leaks(&config), Vec::<usize>::new(), "{config}");
    backups.push(Backup { dir, pushed: Ok(()) });

    // A ref the host rejects under libgit2 is a failed contact and push.
    git_credentials::set_test_credential(&host, Some(app_token.clone()));
    git2_engine::set_preference(true, None);
    let rejected = Backup::to(&root, "libgit2-rejected", &server.url("rejecting.git"));
    git2_engine::set_preference(false, None);
    let error = format!("{:#}", rejected.pushed.as_ref().unwrap_err());
    assert!(error.contains("failed to push some refs"), "{error}");
    let contact = rejected.contact();
    assert_eq!(
        (contact.credential_source, contact.succeeded),
        (Source::StoredToken, false)
    );
    assert_eq!(rejected.json()["upstream_health"], "push_failed");
    backups.push(rejected);
    git_credentials::set_test_git2_helper_config(None);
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

/// A refused push counts as a contact from when its check got in, not from
/// when the refusal came: a success meanwhile stays the last (sm-2eo.7).
#[test]
fn a_slow_refused_push_never_outdates_a_success_since_its_check() {
    use crate::core::remote_contacts::{self, ContactScope};
    use std::time::Duration;

    with_library(|dir| {
        let base = central_repo::base_dir();
        let url = "https://git.test/team/backup.git";
        let checked = |_| Attempt::new(Source::StoredToken, Ok(()));
        let refused_after_a_success = |_| {
            std::thread::sleep(Duration::from_millis(5));
            remote_contacts::note_backup_success(dir, url, Source::CredentialHelper);
            std::thread::sleep(Duration::from_millis(5));
            Attempt::<()>::new(
                Source::StoredToken,
                Err(anyhow::anyhow!("! [rejected] main -> main (fetch first)")),
            )
        };

        let pushed = checked_push(true, checked, refused_after_a_success);
        record(Some(dir), url, Scope::Backup, pushed).unwrap_err();

        let contact = remote_contacts::last_success(&base, ContactScope::Backup, url).unwrap();
        assert_eq!(contact.credential_source, Some(Source::CredentialHelper));
    });
}
