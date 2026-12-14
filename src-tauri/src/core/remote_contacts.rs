//! When each remote last answered (sm-2eo.7), for the Health view. Fork-only.
//!
//! A remote is the library's backup remote or a Git repository skills are
//! installed from. Each successful contact is noted where it happens: a
//! backup push, fetch or check through `backup_identity`, and every remote
//! read `git_fetcher` makes for a skill source, which it reports to
//! `auto_round_state` and `backup_identity`. A failed contact changes
//! nothing here, so the time of the last success survives the failures after
//! it.
//!
//! Whether a remote can be reached depends on this device's network and
//! credentials, so the record lives beside the database, in
//! `fork-remote-contacts.json`, not in the synced library. No migration. It
//! names each remote as it may be shown (no credentials, user, query or
//! fragment) and tells them apart by the hash `auto_round_state` uses for
//! repositories. It also keeps the credential source last seen answering a
//! successful contact, when the contact could tell; a contact that could not
//! (system git reading a skill source) leaves the one on record.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use chrono::Utc;
use fs2::FileExt;
use serde::{Deserialize, Serialize};

use super::auto_round_state::repository_for_url;
use super::backup_identity::CredentialSource;
use super::central_repo;

const CONTACTS_FILE: &str = "fork-remote-contacts.json";
/// Locked while the desktop app or the CLI changes [`CONTACTS_FILE`].
const CONTACTS_LOCK_FILE: &str = "fork-remote-contacts.lock";
/// The most remotes kept, the most recently contacted first.
const MAX_REMOTES: usize = 256;

/// What the remote is to the library.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContactScope {
    Backup,
    Source,
}

/// The last successful contact with one remote.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SuccessfulContact {
    pub scope: ContactScope,
    /// The repository's key, as `auto_round_state` tells repositories apart.
    pub key: String,
    /// The remote's URL as it may be shown.
    pub url: String,
    /// When the contact ended (RFC 3339).
    pub at: String,
    /// The credential source last seen answering a successful contact.
    /// `None` when no contact could tell.
    #[serde(default)]
    pub credential_source: Option<CredentialSource>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct ContactsFile {
    #[serde(default)]
    remotes: Vec<SuccessfulContact>,
}

/// Note a successful read of the skill source at `url`, with the credential
/// source seen answering it if the read could tell.
pub(crate) fn note_source_success(url: &str, credential_source: Option<CredentialSource>) {
    if !may_record_sources() {
        return;
    }
    note_success(
        &central_repo::base_dir(),
        ContactScope::Source,
        url,
        credential_source,
    );
}

/// Note a successful contact with the backup remote at `url` from the library
/// whose skills folder is `skills_dir`. A folder that is no library's (a
/// repository on its own) has nowhere to keep it.
pub(crate) fn note_backup_success(
    skills_dir: &Path,
    url: &str,
    credential_source: CredentialSource,
) {
    let Some(base) = library_base(skills_dir) else {
        return;
    };
    note_success(&base, ContactScope::Backup, url, Some(credential_source));
}

/// Every remote's last successful contact on record beside the database in
/// `base`, the most recent first. An unreadable record reads as empty.
pub fn successful_contacts(base: &Path) -> Vec<SuccessfulContact> {
    load(base).remotes
}

/// The last successful contact with the remote at `url` in `scope`, if any.
pub fn last_success(base: &Path, scope: ContactScope, url: &str) -> Option<SuccessfulContact> {
    let key = repository_for_url(url).key;
    successful_contacts(base)
        .into_iter()
        .find(|contact| contact.scope == scope && contact.key == key)
}

/// The base folder of the library whose skills folder is `skills_dir`, when
/// its database exists: the record lives beside it.
fn library_base(skills_dir: &Path) -> Option<PathBuf> {
    let db = central_repo::backup_settings_path(skills_dir)?;
    if !db.is_file() {
        return None;
    }
    db.parent().map(Path::to_path_buf)
}

/// Tests record a skill source only into a library they set up, never the
/// developer's own.
fn may_record_sources() -> bool {
    #[cfg(test)]
    if !central_repo::base_dir_override_active() {
        return false;
    }
    true
}

fn note_success(
    base: &Path,
    scope: ContactScope,
    url: &str,
    credential_source: Option<CredentialSource>,
) {
    let repository = repository_for_url(url);
    let at = Utc::now().to_rfc3339();
    let changed = change(base, |file| {
        let kept_source = file
            .remotes
            .iter()
            .find(|contact| contact.scope == scope && contact.key == repository.key)
            .and_then(|contact| contact.credential_source);
        file.remotes
            .retain(|contact| !(contact.scope == scope && contact.key == repository.key));
        file.remotes.insert(
            0,
            SuccessfulContact {
                scope,
                key: repository.key,
                url: repository.display_url,
                at,
                credential_source: credential_source.or(kept_source),
            },
        );
        file.remotes.truncate(MAX_REMOTES);
    });
    if let Err(err) = changed {
        log::warn!("could not record a successful remote contact: {err:#}");
    }
}

/// Serializes this process's changes to the file; [`ContactsFileLock`]
/// serializes them with the other process's.
static CONTACTS_LOCK: Mutex<()> = Mutex::new(());

/// Load the record in `base`, let `apply` change it, and save it. Nothing
/// slow may run in `apply`: both locks are held.
fn change(base: &Path, apply: impl FnOnce(&mut ContactsFile)) -> anyhow::Result<()> {
    let _guard = CONTACTS_LOCK.lock().unwrap_or_else(|err| err.into_inner());
    let _file_lock = ContactsFileLock::acquire(base)?;
    let mut file = load(base);
    apply(&mut file);
    save(base, &file)
}

/// An exclusive lock on [`CONTACTS_LOCK_FILE`], held from reading the record
/// to replacing it.
struct ContactsFileLock(fs::File);

impl ContactsFileLock {
    fn acquire(base: &Path) -> io::Result<Self> {
        fs::create_dir_all(base)?;
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(base.join(CONTACTS_LOCK_FILE))?;
        file.lock_exclusive()?;
        Ok(Self(file))
    }
}

impl Drop for ContactsFileLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

fn load(base: &Path) -> ContactsFile {
    let path = base.join(CONTACTS_FILE);
    let raw = match fs::read(&path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return ContactsFile::default(),
        Err(err) => {
            log::warn!("could not read {}: {err}", path.display());
            return ContactsFile::default();
        }
    };
    serde_json::from_slice(&raw).unwrap_or_else(|err| {
        log::warn!("unreadable {}: {err}", path.display());
        ContactsFile::default()
    })
}

/// Written to a temporary file and renamed into place, so a reader never
/// sees half of it.
fn save(base: &Path, file: &ContactsFile) -> anyhow::Result<()> {
    let path = base.join(CONTACTS_FILE);
    let tmp = path.with_extension(format!("json.tmp.{}", uuid::Uuid::now_v7()));
    fs::write(&tmp, serde_json::to_vec_pretty(file)?)?;
    if let Err(err) = fs::rename(&tmp, &path) {
        let _ = fs::remove_file(&tmp);
        return Err(err.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_success_is_kept_per_remote_and_scope_with_the_credential_that_answered() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let url = "https://oauth2:secret@git.test/team/skills.git";
        note_success(
            base,
            ContactScope::Source,
            url,
            Some(CredentialSource::StoredToken),
        );
        // A read that could not tell which credential answered keeps the one
        // on record; the same repository spelled without `.git` is the same.
        note_success(
            base,
            ContactScope::Source,
            "https://git.test/team/skills/",
            None,
        );
        let backup_url = "https://git.test/team/backup.git?token=abc";
        note_success(
            base,
            ContactScope::Backup,
            backup_url,
            Some(CredentialSource::CredentialHelper),
        );

        let contacts = successful_contacts(base);
        assert_eq!(contacts.len(), 2);
        let source = last_success(base, ContactScope::Source, url).unwrap();
        assert_eq!(source.url, "https://git.test/team/skills");
        assert_eq!(
            source.credential_source,
            Some(CredentialSource::StoredToken)
        );
        assert!(last_success(base, ContactScope::Backup, url).is_none());
        let backup = last_success(base, ContactScope::Backup, backup_url).unwrap();
        assert_eq!(backup.url, "https://git.test/team/backup");
        assert_eq!(
            backup.credential_source,
            Some(CredentialSource::CredentialHelper)
        );
        let raw = fs::read_to_string(base.join(CONTACTS_FILE)).unwrap();
        assert!(
            !raw.contains("secret") && !raw.contains("token=abc"),
            "{raw}"
        );
    }

    #[test]
    fn an_unreadable_record_reads_as_empty_and_is_replaced_by_the_next_success() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join(CONTACTS_FILE), "not json").unwrap();
        assert!(successful_contacts(tmp.path()).is_empty());
        note_success(
            tmp.path(),
            ContactScope::Source,
            "https://git.test/a.git",
            None,
        );
        assert_eq!(successful_contacts(tmp.path()).len(), 1);
    }

    #[test]
    fn a_folder_that_is_no_library_keeps_no_backup_contact() {
        // Which folder is a library depends on the process-wide overrides.
        let _lock = central_repo::test_base_dir_lock();
        let tmp = tempfile::tempdir().unwrap();
        let skills = tmp.path().join("skills");
        fs::create_dir_all(&skills).unwrap();
        note_backup_success(
            &skills,
            "https://git.test/backup.git",
            CredentialSource::None,
        );
        assert!(!tmp.path().join(CONTACTS_FILE).exists());

        fs::write(tmp.path().join("skills-manager.db"), b"").unwrap();
        note_backup_success(
            &skills,
            "https://git.test/backup.git",
            CredentialSource::SshAgent,
        );
        let contact = last_success(
            tmp.path(),
            ContactScope::Backup,
            "https://git.test/backup.git",
        )
        .unwrap();
        assert_eq!(contact.credential_source, Some(CredentialSource::SshAgent));
    }
}
