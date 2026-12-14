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
//! repositories. With the time it keeps the credential source seen answering
//! that very contact, when the contact could tell (system git reading a
//! skill source cannot): a time and a credential are one contact's, never
//! two. A contact that ends before the one on record changes nothing.
//!
//! The record keeps [`MAX_REMOTES`] remotes. Past that, the oldest contacts
//! with sources no installed skill comes from make room; the backup remote's
//! and an installed skill's source stay.

use std::cell::RefCell;
use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use chrono::{DateTime, TimeDelta, Utc};
use fs2::FileExt;
use serde::{Deserialize, Serialize};

use super::auto_round_state::{repository_for_url, repository_of};
use super::backup_identity::CredentialSource;
use super::{central_repo, skill_store};

const CONTACTS_FILE: &str = "fork-remote-contacts.json";
/// Locked while the desktop app or the CLI changes [`CONTACTS_FILE`].
const CONTACTS_LOCK_FILE: &str = "fork-remote-contacts.lock";
/// The most remotes kept, unless installed skills come from more.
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
    /// The credential source seen answering this contact. `None` when it
    /// could not tell.
    #[serde(default)]
    pub credential_source: Option<CredentialSource>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct ContactsFile {
    #[serde(default)]
    remotes: Vec<SuccessfulContact>,
}

thread_local! {
    /// The repository whose read this thread noted last, and when: the
    /// round-state note that follows for the same read is no second contact.
    static JUST_NOTED: RefCell<Option<(String, DateTime<Utc>)>> = const { RefCell::new(None) };
}

/// How soon after a read's own note a round-state note of the same
/// repository is that read's: long enough for a clone to be checked out.
const SAME_READ: TimeDelta = TimeDelta::minutes(5);

/// Note a successful read of the skill source at `url`, with the credential
/// source seen answering it if the read could tell.
pub(crate) fn note_source_success(url: &str, credential_source: Option<CredentialSource>) {
    if !may_record_sources() {
        return;
    }
    let at = Utc::now();
    record_success(
        &central_repo::base_dir(),
        ContactScope::Source,
        url,
        credential_source,
        at,
    );
    JUST_NOTED.set(Some((repository_for_url(url).key, at)));
}

/// Note that a read of the skill source at `url` reached it, for the
/// automatic rounds. A read that noted itself just before, with what
/// answered it, is that one contact; any other is a contact of its own,
/// whose credential source cannot be told.
pub(crate) fn note_source_reached(url: &str) {
    let key = repository_for_url(url).key;
    let noted_by_the_read = JUST_NOTED
        .take()
        .is_some_and(|(noted, at)| noted == key && Utc::now() - at < SAME_READ);
    if !noted_by_the_read {
        note_source_success(url, None);
    }
}

/// A contact with the backup remote that ends now.
#[cfg(test)]
pub(crate) fn note_backup_success(
    skills_dir: &Path,
    url: &str,
    credential_source: CredentialSource,
) {
    note_backup_success_at(skills_dir, url, credential_source, Utc::now());
}

/// Note a successful contact with the backup remote at `url`, which ended
/// `at`, from the library whose skills folder is `skills_dir`. A folder that
/// is no library's (a repository on its own) has nowhere to keep it.
pub(crate) fn note_backup_success_at(
    skills_dir: &Path,
    url: &str,
    credential_source: CredentialSource,
    at: DateTime<Utc>,
) {
    let Some(base) = library_base(skills_dir) else {
        return;
    };
    record_success(
        &base,
        ContactScope::Backup,
        url,
        Some(credential_source),
        at,
    );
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

/// Keep the contact with `url` that ended `at` as its last successful one,
/// unless a later one is on record already.
fn record_success(
    base: &Path,
    scope: ContactScope,
    url: &str,
    credential_source: Option<CredentialSource>,
    at: DateTime<Utc>,
) {
    let repository = repository_for_url(url);
    // Read off both locks, and only when the record is full: the library
    // may be slow to answer, and every writer waits on the locks.
    let installed = (load(base).remotes.len() >= MAX_REMOTES).then(|| installed_sources(base));
    let changed = change(base, |file| {
        let kept = file
            .remotes
            .iter()
            .position(|contact| contact.scope == scope && contact.key == repository.key);
        if let Some(index) = kept {
            if ended(&file.remotes[index]).is_some_and(|kept_at| kept_at > at) {
                return false;
            }
            file.remotes.remove(index);
        }
        file.remotes.insert(
            0,
            SuccessfulContact {
                scope,
                key: repository.key,
                url: repository.display_url,
                at: at.to_rfc3339(),
                credential_source,
            },
        );
        make_room(&mut file.remotes, installed.as_ref());
        true
    });
    if let Err(err) = changed {
        log::warn!("could not record a successful remote contact: {err:#}");
    }
}

fn ended(contact: &SuccessfulContact) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(&contact.at)
        .ok()
        .map(|at| at.with_timezone(&Utc))
}

/// Cut `remotes` to [`MAX_REMOTES`]: the oldest contacts with sources no
/// skill comes from, by `installed`, go. Without a reading of the library's
/// skills nothing goes: the record stays over the cap until a later contact
/// can tell which sources are installed.
fn make_room(
    remotes: &mut Vec<SuccessfulContact>,
    installed: Option<&anyhow::Result<HashSet<String>>>,
) {
    let excess = remotes.len().saturating_sub(MAX_REMOTES);
    if excess == 0 {
        return;
    }
    let Some(Ok(installed)) = installed else {
        return;
    };
    let mut removable: Vec<(Option<DateTime<Utc>>, String)> = remotes
        .iter()
        .filter(|contact| {
            contact.scope == ContactScope::Source && !installed.contains(&contact.key)
        })
        .map(|contact| (ended(contact), contact.key.clone()))
        .collect();
    removable.sort();
    let gone: HashSet<String> = removable
        .into_iter()
        .take(excess)
        .map(|(_, key)| key)
        .collect();
    remotes.retain(|contact| contact.scope != ContactScope::Source || !gone.contains(&contact.key));
}

/// The repositories skills of the library in `base` are installed from.
fn installed_sources(base: &Path) -> anyhow::Result<HashSet<String>> {
    let skills =
        skill_store::skills_in(&base.join(central_repo::DB_FILE_NAME)).inspect_err(|err| {
            log::warn!("could not read which sources skills come from, so none makes way: {err:#}");
        })?;
    Ok(skills
        .iter()
        .filter_map(repository_of)
        .map(|repository| repository.key)
        .collect())
}

/// Serializes this process's changes to the file; [`ContactsFileLock`]
/// serializes them with the other process's.
static CONTACTS_LOCK: Mutex<()> = Mutex::new(());

/// Load the record in `base`, let `apply` change it, and save it if `apply`
/// says it changed. Nothing slow may run in `apply`: both locks are held.
fn change(base: &Path, apply: impl FnOnce(&mut ContactsFile) -> bool) -> anyhow::Result<()> {
    let _guard = CONTACTS_LOCK.lock().unwrap_or_else(|err| err.into_inner());
    let _file_lock = ContactsFileLock::acquire(base)?;
    let mut file = load(base);
    if !apply(&mut file) {
        return Ok(());
    }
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

    fn note_success(
        base: &Path,
        scope: ContactScope,
        url: &str,
        credential_source: Option<CredentialSource>,
    ) {
        record_success(base, scope, url, credential_source, Utc::now());
    }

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
        // The same repository spelled without `.git` is the same.
        note_success(
            base,
            ContactScope::Source,
            "https://git.test/team/skills/",
            Some(CredentialSource::StoredToken),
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

    /// A contact's time and the credential seen answering it are kept
    /// together, and a contact that ended earlier never replaces a later one.
    #[test]
    fn a_contact_is_kept_whole_and_only_by_a_later_one() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let url = "https://git.test/team/skills.git";
        let at = |seconds: i64| DateTime::<Utc>::from_timestamp(seconds, 0).unwrap();
        let kept = || last_success(base, ContactScope::Source, url).unwrap();

        record_success(
            base,
            ContactScope::Source,
            url,
            Some(CredentialSource::StoredToken),
            at(100),
        );
        record_success(
            base,
            ContactScope::Source,
            url,
            Some(CredentialSource::CredentialHelper),
            at(50),
        );
        assert_eq!(
            (kept().at, kept().credential_source),
            (at(100).to_rfc3339(), Some(CredentialSource::StoredToken)),
            "a writer that ran late changes nothing"
        );

        record_success(base, ContactScope::Source, url, None, at(200));
        assert_eq!(
            (kept().at, kept().credential_source),
            (at(200).to_rfc3339(), None),
            "an older contact's credential is not this one's"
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
