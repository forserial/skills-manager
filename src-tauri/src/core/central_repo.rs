use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use walkdir::WalkDir;

const CONFIG_FILE_NAME: &str = "repo-config.json";

static BASE_DIR_OVERRIDE: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();
/// Test-only redirection of the home directory, so a test can exercise paths
/// that are deliberately *not* relocatable by the user (see `cli_bridge`).
static HOME_DIR_OVERRIDE: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();
static SKILLS_DIR_OVERRIDE: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();
static STARTUP_WARNINGS: OnceLock<Mutex<Vec<String>>> = OnceLock::new();
static STARTUP_ERROR_LOG: OnceLock<Mutex<Vec<String>>> = OnceLock::new();
/// Test-only redirection of `repo-config.json`, so a test can save a path
/// without touching the real user config.
#[cfg(test)]
static CONFIG_PATH_OVERRIDE: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();

fn push_startup_warning(code: &str) {
    let mut warnings = STARTUP_WARNINGS
        .get_or_init(|| Mutex::new(Vec::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if !warnings.iter().any(|w| w == code) {
        warnings.push(code.to_string());
    }
}

/// Warning codes recorded while resolving the central repository at startup.
/// The frontend maps them to localized banner text (`settings.repoWarning_*`).
pub fn startup_warnings() -> Vec<String> {
    STARTUP_WARNINGS
        .get_or_init(|| Mutex::new(Vec::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// Record a detailed startup error for later logging. `ensure_central_repo`
/// runs before `tauri_plugin_log` is installed (see `run()` in lib.rs), so a
/// `log::error!` here is swallowed by the default no-op logger. Stash the
/// detail and let `setup` flush it once the real logger exists.
pub(crate) fn record_startup_error(message: String) {
    STARTUP_ERROR_LOG
        .get_or_init(|| Mutex::new(Vec::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(message);
}

/// Drain the startup errors stashed by [`record_startup_error`]. Called from
/// `tauri::Builder::setup` once the logger is up so the detail lands in the log
/// file that a support bundle collects.
pub fn take_startup_errors() -> Vec<String> {
    let mut guard = STARTUP_ERROR_LOG
        .get_or_init(|| Mutex::new(Vec::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    std::mem::take(&mut guard)
}

/// Global mutex shared by every test that mutates the base-dir override via
/// [`set_test_base_dir_override`]. The override is process-wide static state,
/// so any two tests holding their own per-module locks can still race. Tests
/// must take this guard before calling `set_test_base_dir_override` and keep
/// it alive until they restore the previous value.
#[cfg(test)]
static TEST_BASE_DIR_GUARD: OnceLock<Mutex<()>> = OnceLock::new();

#[cfg(test)]
pub(crate) fn test_base_dir_lock() -> std::sync::MutexGuard<'static, ()> {
    TEST_BASE_DIR_GUARD
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct RepoPathConfig {
    repo_path: Option<String>,
    pending_migration_from: Option<String>,
    /// Where the library lived before a move that has completed. Links and DB
    /// paths still pointing there are rewritten once the store is open, then
    /// this is cleared (see [`take_repoint_from`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    repoint_from: Option<String>,
}

fn default_base_dir() -> PathBuf {
    home_base_dir()
}

/// `~/.skills-manager`, ignoring any configured relocation.
///
/// The library can be moved anywhere the user likes, but a few things must
/// stay where another program can find them without being told — the CLI
/// bridge an agent runs, above all. Those use this rather than [`base_dir`].
pub fn home_base_dir() -> PathBuf {
    home_dir()
        .expect("Cannot determine home directory")
        .join(".skills-manager")
}

/// The user's home folder, or the folder a test stands in for it.
fn home_dir() -> Option<PathBuf> {
    HOME_DIR_OVERRIDE
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap()
        .clone()
        .or_else(dirs::home_dir)
}

/// The old `~/.agent-skills` library, when `base` is the library it belongs
/// in: the user's own, not a `--skills-root` checkout with its own skills
/// folder. A test library takes it only from the home folder the test
/// stands in, never from the real one.
fn legacy_library(base: &Path) -> Option<PathBuf> {
    if skills_dir() != base.join("skills") {
        return None;
    }
    let home_stood_in = HOME_DIR_OVERRIDE
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap()
        .is_some();
    if base_dir_override_active() && !home_stood_in {
        return None;
    }
    home_dir().map(|home| home.join(".agent-skills"))
}

/// Left in the library while the old `~/.agent-skills` library is being taken
/// in, and removed once all of it is in: a start that finds it finishes what
/// an earlier one left behind, even though the skills folder now exists. It
/// holds how far the adoption got ([`LegacyAdoption`]).
const LEGACY_ADOPTION_PENDING: &str = ".legacy-adoption-pending";

/// Locked by the process taking in the old library, for as long as it does:
/// any other that would open the library waits for it, so nothing opens a
/// database that is still moving in.
const LEGACY_ADOPTION_LOCK: &str = ".legacy-adoption.lock";

/// Left in the library from the start of taking in the old library until
/// what still names it has been rewritten: the paths in the database and
/// the links deployed from it ([`take_legacy_repoint_from`]). It holds the
/// old library's path and what of it moved in ([`LegacyRepointRecord`]).
const LEGACY_REPOINT_FROM: &str = ".legacy-repoint-from";

/// The record of [`LEGACY_REPOINT_FROM`], kept aside once all that is left
/// of taking in the old library is the sync record of a skill it brought,
/// on a library no sync snapshot is in, nor on its way: none can be written
/// yet, and the old library counts as in. Once a snapshot arrives, it is
/// the old library's record again, and the next start writes them before a
/// reindex reads the snapshot (sm-2eo.7 R12).
const LEGACY_SYNC_RECORDS_AWAITED: &str = ".legacy-sync-records-awaited";

/// The key the database's settings are encrypted with, beside it. The store
/// makes one when it opens without it.
pub(crate) const SECRET_KEY_FILE_NAME: &str = ".secret.key";

/// The version of [`LegacyAdoption`] and [`LegacyRepointRecord`] this
/// version keeps. A record without it is an earlier version's, whose paths
/// say less than they seem to (sm-2eo.7 R8). One of
/// [`LISTING_RECEIPT_VERSION`] digested what was moving as one stream
/// ([`streamed_digest`]), and kept no digest of some of what moved
/// (sm-2eo.7 R10).
const RECEIPT_VERSION: u32 = 3;

/// The first version of the records that lists exactly what moved.
const LISTING_RECEIPT_VERSION: u32 = 2;

/// The version of [`LegacyRepointRecord`] this version keeps. One of
/// [`RECEIPT_VERSION`] may be an earlier version's of a listing record, which
/// kept, of a list that missed a digest, only that it was not whole
/// ([`LegacyRepointRecord::historical_unlisted_reconcile`]): what it listed
/// is gone, and no path of it is proven moved in by its name (sm-2eo.7 R12),
/// even when nothing of the list is left (R13).
const REPOINT_RECEIPT_VERSION: u32 = 4;

/// How far taking in the old library got, as [`LEGACY_ADOPTION_PENDING`]
/// keeps it.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct LegacyAdoption {
    /// [`RECEIPT_VERSION`] once this version keeps the record.
    receipt_version: u32,
    /// The old library's path. A start that finds the record goes on from
    /// there, wherever the old home is meanwhile.
    legacy_root: String,
    /// The old database's files began to move in. From then on they are
    /// the library's, however few have arrived.
    db_handoff_started: bool,
    /// All of them are in, or there were none.
    db_handoff_complete: bool,
    /// The key its settings are encrypted with is in too: the database may
    /// open. A record from before the key moved with the database says
    /// false, and the key is looked for where it was.
    key_handoff_complete: bool,
    /// Which of the database's files and its key were in the old library
    /// when the handoff began, by name, kept before the first of them moved:
    /// each is waited for until it is here. `None` in a record from before
    /// these were kept, or before the handoff began.
    expected_db_files: Option<BTreeSet<String>>,
    /// Those of them that are in.
    moved_db_files: BTreeSet<String>,
    /// What each of them held before it moved ([`entry_digest`]), by name,
    /// kept with the plan, before the first of them moves: until the
    /// database opens, each is moved, or taken for in, only while it still
    /// holds that (sm-2eo.7 R10, R11).
    expected_db_digests: BTreeMap<String, String>,
    /// Of those, the ones an earlier version's record says were moving or
    /// moved without keeping what they held. Each is bound to what it holds
    /// the first time a start finds it in the old library
    /// ([`Self::bind_unbound_db_files`]); a WAL or SHM only as
    /// [`Self::sidecars_bind_at_first_sight`] says. One already here cannot
    /// be told from another database's: the database file and key are taken
    /// as they are, and a WAL or SHM is never opened (sm-2eo.7 R11).
    unbound_db_files: BTreeSet<String>,
    /// The record is an earlier version's that never listed what moved: a
    /// WAL or SHM of [`Self::unbound_db_files`] is bound to what the old
    /// library holds, as the database file and key are. A listing record's
    /// never is, nor one kept before this was: another database's WAL in its
    /// place would open as the old one's. The handoff waits until the whole
    /// database is in the old library again ([`Self::begin_again_if_reunited`])
    /// (sm-2eo.7 R12).
    sidecars_bind_at_first_sight: bool,
    /// The one that was moving when the record was last kept: in, if it is
    /// no longer in the old library and what is here holds what it held.
    in_flight_db_file: Option<InFlightDbFile>,
    /// What moved in, as `/`-separated paths under the old library, as they
    /// were when they moved ([`Survey::paths`]): only what one vouches for
    /// ([`vouches_for`]) has moved.
    adopted_paths: BTreeSet<String>,
    /// What each entry that moved in, and each folder in it, held before it
    /// moved ([`Survey::digests`]): what is at its path here is what moved
    /// only while it holds that (sm-2eo.7 R9).
    adopted_digests: BTreeMap<String, String>,
    /// The entry that was moving when the record was last kept, kept before
    /// it moved: in, if it is here and no longer in the old library.
    in_flight_move: Option<InFlightMove>,
    /// A folder that was moving whose place here was taken before it moved,
    /// as it was then: it moves in entry by entry, each only while it holds
    /// what it held then, and stays kept until none of it is left in the old
    /// library (sm-2eo.7 R13).
    in_flight_merge: Option<InFlightMove>,
    /// The record was the empty one an earlier version wrote before its
    /// first move: the move began, and how far it got is unknown. Kept until
    /// the database and its key are all in.
    begun_unrecorded: bool,
    /// The record was an earlier version's that did not list what moved:
    /// what it says moved in vouches for itself alone, and what else of the
    /// old library is here is to be proven its own
    /// ([`LegacyRepointRecord::historical_unlisted_reconcile`]).
    #[serde(skip)]
    older_receipt: bool,
    /// What an earlier version's list of what moved names without a digest
    /// of it ([`LegacyRepointRecord::historical_undigested_paths`]).
    #[serde(skip)]
    undigested_paths: BTreeSet<String>,
}

/// An entry of the old library on its way in: where it is in the old
/// library, what moves with it, and what it held before it moved
/// ([`entry_digest`]; empty in a record from before that was kept), with
/// what each folder in it held (none in a record from before that was).
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct InFlightMove {
    rel: String,
    paths: BTreeSet<String>,
    digest: String,
    digests: BTreeMap<String, String>,
    /// A record of [`LISTING_RECEIPT_VERSION`] kept `digest`, which may be
    /// a [`streamed_digest`]: either way of digesting proves what it held.
    streamed: bool,
}

impl InFlightMove {
    /// Whether `path`, whose [`entry_digest`] is `digest`, holds what the
    /// entry held before it moved: never when that was not kept.
    fn holds(&self, path: &Path, digest: &str) -> Result<bool> {
        if self.digest.is_empty() {
            return Ok(false);
        }
        if digest == self.digest {
            return Ok(true);
        }
        Ok(self.streamed && streamed_digest(path)? == self.digest)
    }

    /// Whether what is left of the folder at `path`, being merged into the
    /// library ([`LegacyAdoption::in_flight_merge`]), holds what it held:
    /// each entry still in it as it was, and nothing made in it since.
    fn holds_what_is_left(&self, path: &Path) -> Result<bool> {
        if !is_plain_dir_at(path) {
            return Ok(false);
        }
        let unreadable = || format!("Cannot list {}", path.display());
        for entry in fs::read_dir(path).with_context(unreadable)? {
            let entry = entry.with_context(unreadable)?;
            let rel = format!("{}/{}", self.rel, entry.file_name().to_string_lossy());
            let digest = entry_digest(&entry.path())
                .with_context(|| format!("Cannot read {}", entry.path().display()))?;
            if self.digests.get(&rel) != Some(&digest) {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// A file of the database on its way in, and what it held before it moved
/// ([`entry_digest`]). An earlier version kept its name alone: what is here
/// under that name is then never taken for it (sm-2eo.7 R9).
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(from = "KeptInFlightDbFile")]
struct InFlightDbFile {
    name: String,
    digest: String,
}

/// [`InFlightDbFile`] as a record keeps it.
#[derive(Deserialize)]
#[serde(untagged)]
enum KeptInFlightDbFile {
    /// An earlier version's: the name alone.
    Name(String),
    Digested {
        name: String,
        #[serde(default)]
        digest: String,
    },
}

impl From<KeptInFlightDbFile> for InFlightDbFile {
    fn from(kept: KeptInFlightDbFile) -> Self {
        match kept {
            KeptInFlightDbFile::Name(name) => Self {
                name,
                digest: String::new(),
            },
            KeptInFlightDbFile::Digested { name, digest } => Self { name, digest },
        }
    }
}

impl LegacyAdoption {
    /// The record of an adoption this version begins.
    fn begun() -> Self {
        Self {
            receipt_version: RECEIPT_VERSION,
            ..Self::default()
        }
    }

    /// The record in `base`, if an adoption is unfinished there, as this
    /// version keeps it. One that cannot be read is an error: it may stand
    /// for a database part moved.
    fn read(base: &Path) -> Result<Option<Self>> {
        let path = base.join(LEGACY_ADOPTION_PENDING);
        let kept = match fs::read(&path) {
            Ok(kept) => kept,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => {
                return Err(err).with_context(|| format!("Cannot read {}", path.display()));
            }
        };
        let record: Self = match kept.iter().all(u8::is_ascii_whitespace) {
            true => Self::default(),
            false => serde_json::from_slice(&kept).with_context(|| {
                format!(
                    "The record of taking in the old library, {}, cannot be read; the library \
                     is not opened while its database may be part moved",
                    path.display()
                )
            })?,
        };
        Ok(Some(record.as_this_version_keeps_it()))
    }

    /// An earlier version's record, as this version keeps it. One that says
    /// the database did not begin to move may be the empty record an
    /// earlier version wrote before its first move, rewritten without
    /// saying so: how far the move got is unknown. What it says moved in
    /// may hold what was made in it since ([`only_themselves`]). The
    /// database's files it names kept nothing of what they held
    /// ([`Self::unbound_db_files`]).
    fn as_this_version_keeps_it(mut self) -> Self {
        if self.receipt_version >= RECEIPT_VERSION {
            return self;
        }
        let mut paths = std::mem::take(&mut self.adopted_paths);
        let listed = self.receipt_version >= LISTING_RECEIPT_VERSION;
        if !listed {
            if !self.db_handoff_started && !self.db_handoff_complete {
                self.begun_unrecorded = true;
            }
            paths = only_themselves(paths);
            self.older_receipt = true;
            self.sidecars_bind_at_first_sight = true;
        }
        let (digested, undigested) = only_digested(paths, &self.adopted_digests);
        self.adopted_paths = digested;
        if listed {
            self.undigested_paths = undigested;
        }
        let named = self.expected_db_files.iter().flatten().chain(&self.moved_db_files);
        let unbound: BTreeSet<String> = named
            .filter(|name| !self.expected_db_digests.contains_key(*name))
            .cloned()
            .collect();
        self.unbound_db_files.extend(unbound);
        if let Some(moving) = &mut self.in_flight_move {
            moving.streamed = true;
        }
        self.receipt_version = RECEIPT_VERSION;
        self
    }

    /// Keep the record in `base`, replacing the last one whole: a crash
    /// while writing it never leaves a record of less than happened.
    fn save(&self, base: &Path) -> Result<()> {
        write_whole(&base.join(LEGACY_ADOPTION_PENDING), &serde_json::to_vec(self)?)
    }

    /// Where the old library is: where the record says, else `default`.
    fn source(&self, default: &Path) -> PathBuf {
        match self.legacy_root.as_str() {
            "" => default.to_path_buf(),
            kept => PathBuf::from(kept),
        }
    }

    /// Whether the database, with its key, may be split between the old
    /// library and this one: the library cannot open without the rest.
    fn database_may_be_split(&self) -> bool {
        let moving = self.db_handoff_started || self.db_handoff_complete;
        self.begun_unrecorded
            || (moving && !(self.db_handoff_complete && self.key_handoff_complete))
    }

    /// Whether the database and its key are all in, or there were none.
    fn database_is_in(&self) -> bool {
        self.db_handoff_complete && self.key_handoff_complete && !self.begun_unrecorded
    }

    /// Take in what moved with an entry, as it was before it moved.
    fn take_in(&mut self, moved: InFlightMove) {
        self.adopted_paths.extend(moved.paths);
        self.adopted_digests.extend(moved.digests);
    }

    /// Settle the entry that was moving from `from`, which is there, when
    /// the record was last kept in `into`: what moved with it is in if it is
    /// no longer there and what is here holds what it held. Nothing is here
    /// and it did not move if neither is; and what is here holding anything
    /// else may be another's (sm-2eo.7 R8). Still there, it moves on only
    /// while it holds what it held: anything else there keeps the entry as
    /// moving, and nothing more of the old library moves in until it is
    /// settled (sm-2eo.7 R10). What cannot be read yet is an error, and the
    /// record keeps the entry as moving for the next start (sm-2eo.7 R9).
    /// Says whether it is still there holding what it held: it stays kept as
    /// moving until [`Self::resume_in_flight_move`] has moved it, so a start
    /// that stops first never takes another put there for it (sm-2eo.7 R12).
    fn settle_in_flight_move(&mut self, from: &Path, into: &Path) -> Result<bool> {
        let Some(in_flight) = &self.in_flight_move else {
            return Ok(false);
        };
        let (source, here) = (from.join(&in_flight.rel), into.join(&in_flight.rel));
        if is_taken(&source) {
            // An earlier version kept nothing it held to check: what is
            // there moves as this version finds it.
            if in_flight.digest.is_empty() {
                self.in_flight_move = None;
                self.save(into)?;
                return Ok(false);
            }
            let held = entry_digest(&source).with_context(|| {
                format!("Cannot read {} to tell whether it is still to move", source.display())
            })?;
            if !in_flight.holds(&source, &held)? {
                record_startup_error(format!(
                    "central repo: {} is not what was moving into the library when a start \
                     stopped, and nothing more of the old library moves in while it is there; \
                     put back what was there, or move it out of the old library, and start again",
                    source.display()
                ));
                return Ok(false);
            }
            return Ok(true);
        }
        let arrived = match is_taken(&here) {
            true => {
                let survey = survey_entry(&here, &in_flight.rel).with_context(|| {
                    format!("Cannot read {} to tell whether it moved in", here.display())
                })?;
                in_flight.holds(&here, &survey.digest)?.then_some(survey.digests)
            }
            false => None,
        };
        let in_flight = self.in_flight_move.take().unwrap_or_default();
        if let Some(digests) = arrived {
            // What is here holds what moved, folder by folder and link by
            // link too.
            self.take_in(InFlightMove { digests, ..in_flight });
        }
        self.save(into)?;
        Ok(false)
    }

    /// Move the entry kept as moving from `from` into `into`, which
    /// [`Self::settle_in_flight_move`] found still to move: checked again just
    /// before it moves, and kept as moving until it has (sm-2eo.7 R12). Says
    /// whether the rest of the old library may move; else it stays kept as
    /// moving, and nothing more of the old library moves in meanwhile. With
    /// its place here taken since, it no longer moves as one
    /// ([`Self::merge_in_flight_move`]).
    fn resume_in_flight_move(&mut self, from: &Path, into: &Path) -> Result<bool> {
        let Some(in_flight) = &self.in_flight_move else {
            return Ok(true);
        };
        let (source, dest) = (from.join(&in_flight.rel), into.join(&in_flight.rel));
        let survey = survey_entry(&source, &in_flight.rel).with_context(|| {
            format!("Cannot read {} to tell whether it is still to move", source.display())
        })?;
        if !in_flight.holds(&source, &survey.digest)? {
            record_startup_error(format!(
                "central repo: {} changed while it was to move into the library; put back what \
                 was there, or move it out of the old library, and start again",
                source.display()
            ));
            return Ok(false);
        }
        if is_taken(&dest) {
            return self.merge_in_flight_move(from, into, survey);
        }
        if let Err(err) = fs::rename(&source, &dest) {
            log::warn!("Could not move {source:?} out of the old library: {err}");
            return Ok(false);
        }
        let in_flight = self.in_flight_move.take().unwrap_or_default();
        self.take_in(InFlightMove { paths: survey.paths, digests: survey.digests, ..in_flight });
        self.save(into)?;
        Ok(true)
    }

    /// The entry kept as moving from `from`, still holding what it held
    /// (`survey`), whose place in `into` was taken before it moved. A folder
    /// of the old library's root, whose place is a folder too, moves in
    /// entry by entry ([`adopt_legacy_entries`]), kept as it is now in
    /// [`Self::in_flight_merge`] until none of it is left: a start that stops
    /// first never takes another put there for it (sm-2eo.7 R13). One in such
    /// a folder is kept by that folder's record, and stays. Anything else
    /// stays kept as moving, and nothing more of the old library moves in
    /// until one of them is moved aside. Says whether the rest may move.
    fn merge_in_flight_move(&mut self, from: &Path, into: &Path, survey: Survey) -> Result<bool> {
        let in_flight = self.in_flight_move.take().unwrap_or_default();
        let (source, dest) = (from.join(&in_flight.rel), into.join(&in_flight.rel));
        let merging = self.in_flight_merge.as_ref();
        let kept_by_its_folder =
            merging.is_some_and(|merge| in_flight.rel.starts_with(&format!("{}/", merge.rel)));
        let mergeable =
            !in_flight.rel.contains('/') && is_plain_dir_at(&source) && is_plain_dir_at(&dest);
        if !kept_by_its_folder && !mergeable {
            self.in_flight_move = Some(in_flight);
            record_startup_error(format!(
                "central repo: {} was moving into the library, where {} is already, and nothing \
                 more of the old library moves in while both are there; move one of them aside \
                 and start again",
                source.display(),
                dest.display()
            ));
            return Ok(false);
        }
        if !kept_by_its_folder {
            self.in_flight_merge = Some(InFlightMove {
                paths: survey.paths,
                digests: survey.digests,
                digest: survey.digest,
                streamed: false,
                ..in_flight
            });
        }
        self.save(into)?;
        Ok(true)
    }

    /// Settle the folder that was merging into the library from `from` when
    /// the record was last kept in `into` ([`Self::in_flight_merge`]): done
    /// once none of it is left in the old library. Says whether its merge may
    /// go on: only while what is left of it holds what it held. Anything else
    /// there may be another's, and nothing more of the old library moves in
    /// while it is (sm-2eo.7 R13).
    fn settle_in_flight_merge(&mut self, from: &Path, into: &Path) -> Result<bool> {
        let Some(merge) = &self.in_flight_merge else {
            return Ok(true);
        };
        let source = from.join(&merge.rel);
        if !is_taken(&source) {
            self.in_flight_merge = None;
            self.save(into)?;
            return Ok(true);
        }
        if merge.holds_what_is_left(&source)? {
            return Ok(true);
        }
        record_startup_error(format!(
            "central repo: {} is not what was moving into the library entry by entry when a \
             start stopped, and nothing more of the old library moves in while it is there; put \
             back what was there, or move it out of the old library, and start again",
            source.display()
        ));
        Ok(false)
    }

    /// Settle the folder `source`, at `rel` in the old library, once merged
    /// into the library entry by entry: when it was [`Self::in_flight_merge`]
    /// and none of it is left, it is removed, and no longer kept as moving.
    fn finish_merge(&mut self, source: &Path, rel: &str, library: &Path) -> Result<()> {
        let is_merging = self.in_flight_merge.as_ref().is_some_and(|merge| merge.rel == rel);
        if !is_merging || fs::remove_dir(source).is_err() {
            return Ok(());
        }
        self.in_flight_merge = None;
        self.save(library)
    }

    /// Settle the file of the database that was moving from `from` when the
    /// record was last kept in `into`: in, if it is no longer there and what
    /// is here holds what it held; still to move, if it is there and nothing
    /// is here, and then moved only while it holds what it held. What is
    /// here otherwise may be another database's: an error, and the record
    /// keeps the file as moving (sm-2eo.7 R9, R10).
    fn settle_in_flight_db_file(&mut self, from: &Path, into: &Path) -> Result<()> {
        let Some(InFlightDbFile { name, digest }) = self.in_flight_db_file.clone() else {
            return Ok(());
        };
        if !digest.is_empty() {
            self.expected_db_digests.entry(name.clone()).or_insert(digest.clone());
        }
        let (source, dest) = (from.join(&name), into.join(&name));
        match (is_taken(&source), is_taken(&dest)) {
            (true, false) => {}
            (false, true) => {
                let held = entry_digest(&dest).with_context(|| {
                    format!("Cannot read {} to tell whether it moved in", dest.display())
                })?;
                anyhow::ensure!(
                    !digest.is_empty(),
                    "The old library's {name} was moving into the library when a start stopped, \
                     and whether {} is that file cannot be told; put it back into {} if it is, \
                     or move it aside, and try again",
                    dest.display(),
                    from.display()
                );
                anyhow::ensure!(
                    held == digest,
                    "{} is not the old library's {name}, which was moving into the library when \
                     a start stopped; move it aside, put the one that was moving back into {}, \
                     and try again",
                    dest.display(),
                    from.display()
                );
                self.moved_db_files.insert(name);
            }
            // A file still to move where one is already, or in neither
            // place: the checks that follow refuse it.
            _ => return Ok(()),
        }
        self.in_flight_db_file = None;
        Ok(())
    }

    /// Bind each of [`Self::unbound_db_files`] that this start finds in the
    /// old library `from` to what it holds now, and keep that in `into`
    /// before any of them moves. One the record says moved, and that is
    /// back in the old library and not here, was put back to move in again
    /// as this version moves it: the owner's word that it is the old
    /// library's (sm-2eo.7 R11). A WAL or SHM is bound so only while
    /// [`Self::sidecars_bind_at_first_sight`] (R12).
    fn bind_unbound_db_files(&mut self, from: &Path, into: &Path) -> Result<()> {
        let unbound: Vec<String> = self.unbound_db_files.iter().cloned().collect();
        let mut bound_any = false;
        for name in unbound {
            let (source, dest) = (from.join(&name), into.join(&name));
            let here = self.moved_db_files.contains(&name) && is_taken(&dest);
            let waits_for_its_family = is_sidecar(&name) && !self.sidecars_bind_at_first_sight;
            let settled = here || self.expected_db_digests.contains_key(&name);
            if settled || waits_for_its_family || !is_taken(&source) {
                continue;
            }
            let digest = entry_digest(&source)
                .with_context(|| format!("Cannot read the old library's {}", source.display()))?;
            self.moved_db_files.remove(&name);
            self.expected_db_digests.insert(name.clone(), digest);
            self.unbound_db_files.remove(&name);
            bound_any = true;
        }
        match bound_any {
            true => self.save(into),
            false => Ok(()),
        }
    }

    /// Begin the database's handoff again, from the old library `from`, once
    /// the whole database is back there and none of it is in `into`: as a
    /// refusal of a file kept nothing of tells the owner to put it
    /// (sm-2eo.7 R12). Only a handoff some file of which moved can have been
    /// put back: one that stopped before any moved is still the plan it was,
    /// and goes on as it is (R13). Each of its files must be there again, and
    /// hold what it held when the handoff began wherever that was kept: else
    /// an error, and the record stays as it is. The next plan keeps what each
    /// was proven to hold, binds the rest to what they hold, and replaces
    /// this one in a single save: a start that stops between the two never
    /// leaves a record that forgot them (R13).
    fn begin_again_if_reunited(&mut self, from: &Path, into: &Path) -> Result<()> {
        let Some(expected) = &self.expected_db_files else {
            return Ok(());
        };
        if self.moved_db_files.is_empty() {
            return Ok(());
        }
        let family = handoff_files();
        let none_here = !family.iter().any(|name| is_taken(&into.join(name)));
        if self.database_is_in() || !none_here || !is_taken(&from.join(DB_FILE_NAME)) {
            return Ok(());
        }
        // The SHM holds none of the database: SQLite makes it again.
        let named = expected.iter().chain(&self.moved_db_files);
        if let Some(away) = named.filter(|name| !is_sidecar_index(name)).find(|name| {
            !is_taken(&from.join(name))
        }) {
            anyhow::bail!(
                "The old library's {away} is not in {} with the rest of its database; put it \
                 back beside them and try again",
                from.display()
            );
        }
        let in_flight = self.in_flight_db_file.iter().filter(|file| !file.digest.is_empty());
        let in_flight = in_flight.map(|file| (&file.name, &file.digest));
        let mut proven = BTreeMap::new();
        for (name, held) in self.expected_db_digests.iter().chain(in_flight) {
            let source = from.join(name);
            if !is_taken(&source) {
                continue;
            }
            let digest = entry_digest(&source)
                .with_context(|| format!("Cannot read the old library's {}", source.display()))?;
            anyhow::ensure!(
                digest == *held,
                "The old library's {} is not the file that was to move into the library when the \
                 move began; put that one back and try again",
                source.display()
            );
            proven.insert(name.clone(), digest);
        }
        self.db_handoff_started = false;
        self.expected_db_files = None;
        self.moved_db_files.clear();
        self.expected_db_digests = proven;
        self.unbound_db_files.clear();
        self.in_flight_db_file = None;
        self.sidecars_bind_at_first_sight = false;
        plan_database_handoff(from, into, self).map(|_| ())
    }
}

/// Whether `name` is one of the files SQLite keeps beside the database: its
/// WAL or SHM, which change what the database holds once it opens.
fn is_sidecar(name: &str) -> bool {
    database_files()[1..].iter().any(|sidecar| sidecar == name)
}

/// Whether `name` is the database's SHM: an index of its WAL, holding none
/// of the database.
fn is_sidecar_index(name: &str) -> bool {
    database_files()[2] == name
}

/// Replace `path` with `bytes` whole, through a file beside it written to
/// the disk first.
fn write_whole(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let mut staged = path.as_os_str().to_owned();
    staged.push(".tmp");
    let staged = PathBuf::from(staged);
    let mut file = fs::File::create(&staged)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&staged, path)?;
    Ok(())
}

/// The old library's path and what of it moved in, as
/// [`LEGACY_REPOINT_FROM`] keeps them.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct LegacyRepointRecord {
    /// [`REPOINT_RECEIPT_VERSION`] once this version keeps the record.
    receipt_version: u32,
    legacy_root: String,
    /// What moved in, as [`LegacyAdoption::adopted_paths`] keeps it, and
    /// what was proven moved in since ([`LegacyRepoint::prove_moved`]).
    adopted_paths: BTreeSet<String>,
    /// What each of them held, as [`LegacyAdoption::adopted_digests`] keeps
    /// it, and each folder proven moved in when it was.
    adopted_digests: BTreeMap<String, String>,
    /// The record was an earlier version's, which kept the old library's
    /// path alone, or what moved without what was in it then: what of the
    /// old library is here is taken for moved in only once proven its own,
    /// at the next start that can ([`LegacyRepoint::has_moves_to_prove`]).
    historical_unlisted_reconcile: bool,
    /// What an earlier version's list of what moved in names without a
    /// digest of what it held: not taken for moved in, and proven its own
    /// by its name too, at the next start that can. Nothing else of the old
    /// library is, the list being whole (sm-2eo.7 R11).
    historical_undigested_paths: BTreeSet<String>,
    /// The skills of the old library whose sync record is still to be
    /// written, kept before any of them leaves it: until each has one, or
    /// needs none, the old library is not all in (sm-2eo.7 R8).
    pending_sync_ids: BTreeSet<String>,
}

impl LegacyRepointRecord {
    /// The record in `base`, if one is, as this version keeps it.
    fn read(base: &Path) -> Result<Option<Self>> {
        Self::read_at(&base.join(LEGACY_REPOINT_FROM))
    }

    /// The record kept at `path`, if one is, as this version keeps it.
    fn read_at(path: &Path) -> Result<Option<Self>> {
        let kept = match fs::read_to_string(path) {
            Ok(kept) => kept,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => {
                return Err(err).with_context(|| format!("Cannot read {}", path.display()));
            }
        };
        let record = match serde_json::from_str::<Self>(&kept) {
            Ok(record) if record.receipt_version >= REPOINT_RECEIPT_VERSION => record,
            // Whether it kept the old library's path alone, or a list none of
            // which kept a digest, cannot be told: either left the list empty
            // (sm-2eo.7 R12, R13). What it names is proven by what it held.
            Ok(record) if record.receipt_version >= RECEIPT_VERSION => Self {
                historical_unlisted_reconcile: false,
                ..record
            },
            Ok(record) => {
                let listed = record.receipt_version >= LISTING_RECEIPT_VERSION;
                let paths = match listed {
                    true => record.adopted_paths,
                    false => only_themselves(record.adopted_paths),
                };
                let (adopted_paths, undigested) = only_digested(paths, &record.adopted_digests);
                let mut historical_undigested_paths = record.historical_undigested_paths;
                if listed {
                    historical_undigested_paths.extend(undigested);
                }
                Self {
                    adopted_paths,
                    historical_unlisted_reconcile: record.historical_unlisted_reconcile || !listed,
                    historical_undigested_paths,
                    ..record
                }
            }
            // The version before the last kept the old library's path alone.
            Err(_) => Self {
                legacy_root: kept,
                historical_unlisted_reconcile: true,
                ..Self::default()
            },
        };
        Ok(Some(record))
    }

    fn save(&mut self, base: &Path) -> Result<()> {
        self.save_at(&base.join(LEGACY_REPOINT_FROM))
    }

    /// Keep the record at `path`, as this version keeps it.
    fn save_at(&mut self, path: &Path) -> Result<()> {
        self.receipt_version = REPOINT_RECEIPT_VERSION;
        write_whole(path, &serde_json::to_vec(self)?)
    }
}

/// An earlier version's paths of what moved in, each vouching for itself
/// alone ([`vouches_for`]): it kept a folder as moving with what it held
/// without listing that, and what is in it now may have been made since.
fn only_themselves(paths: BTreeSet<String>) -> BTreeSet<String> {
    let exact = |path: String| format!("{}/", path.trim_end_matches('/'));
    paths.into_iter().map(exact).collect()
}

/// Of `paths`, as a record from before this version keeps what moved in,
/// those it kept a digest of, and those it did not: only what holds what
/// moved is taken for it (sm-2eo.7 R10). The rest is proven its own, each
/// by itself ([`LegacyRepointRecord::historical_undigested_paths`]).
fn only_digested(
    paths: BTreeSet<String>,
    digests: &BTreeMap<String, String>,
) -> (BTreeSet<String>, BTreeSet<String>) {
    let key = |path: &str| comparable_name(path.trim_end_matches('/'));
    let digested: BTreeSet<String> = digests.keys().map(|rel| key(rel)).collect();
    paths.into_iter().partition(|path| digested.contains(&key(path)))
}

/// Keep the old library's path, and what of it moved in, for the repoint,
/// with all the record there already keeps: never less (sm-2eo.7 R8).
fn save_legacy_repoint_from(base: &Path, from: &Path, adoption: &LegacyAdoption) -> Result<()> {
    let mut record = LegacyRepointRecord::read(base)?.unwrap_or_default();
    record.legacy_root = from.to_string_lossy().into_owned();
    record.adopted_paths.extend(adoption.adopted_paths.iter().cloned());
    record.adopted_digests.extend(adoption.adopted_digests.clone());
    record.historical_unlisted_reconcile |= adoption.older_receipt;
    record.historical_undigested_paths.extend(adoption.undigested_paths.iter().cloned());
    record.save(base)
}

/// The library's database and the files SQLite keeps beside it.
fn database_files() -> [String; 3] {
    [
        DB_FILE_NAME.to_string(),
        format!("{DB_FILE_NAME}-wal"),
        format!("{DB_FILE_NAME}-shm"),
    ]
}

/// The database's files and the key its settings are encrypted with: what
/// moves in as one, before the library may open, in the order they move.
/// The database first: one that cannot move yet leaves every other file
/// beside it, its key included, and still opens where it is. The key last:
/// nothing here is opened before it has its key.
fn handoff_files() -> [String; 4] {
    let [database, wal, shm] = database_files();
    [database, wal, shm, SECRET_KEY_FILE_NAME.to_string()]
}

/// Whether anything, a dangling link included, is at `path`. One that cannot
/// be inspected counts as there.
pub(crate) fn is_taken(path: &Path) -> bool {
    !matches!(fs::symlink_metadata(path), Err(err) if err.kind() == std::io::ErrorKind::NotFound)
}

/// Whether `path` is a folder itself, not a link, junction or other reparse
/// point standing in for one, nor anything that cannot be inspected.
fn is_plain_dir_at(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| is_plain_dir(&meta))
}

/// Take in the old library, where an unfinished adoption's record says it
/// is or else at `default_from`, into `into`; or finish taking it in. Its
/// database and key move first and as one; until all of them are in, the
/// library is not opened (an error), and neither is it while they may be
/// split and the old library is away. A library that already has a
/// database of its own keeps it, and the old database keeps its skills
/// with it: nothing more moves until the owner settles which is whose. An
/// old library, or a library, that is a link or a junction is left as it
/// is, unless its database began to move.
fn adopt_legacy_library(default_from: &Path, into: &Path) -> Result<()> {
    if is_taken(into) && !is_plain_dir_at(into) {
        record_startup_error(format!(
            "central repo: the old library was not taken in, because {} is not a folder of \
             its own (a link or a junction, say)",
            into.display()
        ));
        return Ok(());
    }
    fs::create_dir_all(into)?;
    let _lock = lock_legacy_adoption(into)?;
    let mut adoption = match LegacyAdoption::read(into)? {
        Some(adoption) => adoption,
        // Another process took it all in while this one waited.
        None if into.join("skills").exists() => return Ok(()),
        None => LegacyAdoption::begun(),
    };
    let from = adoption.source(default_from);
    if adoption.older_receipt || !adoption.undigested_paths.is_empty() {
        // Before this version's record replaces it.
        save_legacy_repoint_from(into, &from, &adoption)?;
    }
    if !is_taken(&from) {
        anyhow::ensure!(
            !adoption.database_may_be_split(),
            "The old library {} is not there, and its database may still be part in it; \
             put it back, so the rest of the database moves in, and try again",
            from.display()
        );
        return Ok(());
    }
    if !is_plain_dir_at(&from) {
        anyhow::ensure!(
            !adoption.database_may_be_split(),
            "The old library {} is no longer a folder of its own (a link or a junction, \
             say), and its database may still be part in it; put the folder back and try again",
            from.display()
        );
        record_startup_error(format!(
            "central repo: the old library {} was not taken in, because it is not a folder of \
             its own (a link or a junction, say)",
            from.display()
        ));
        return Ok(());
    }
    log::info!("Migrating from old path {:?}", from);
    let still_to_move = adoption.settle_in_flight_move(&from, into)?;
    let merge_goes_on = adoption.settle_in_flight_merge(&from, into)?;
    adoption.legacy_root = from.to_string_lossy().into_owned();
    adoption.save(into)?;
    if !adopt_legacy_database(&from, into, &mut adoption)? {
        return Ok(());
    }
    save_legacy_repoint_from(into, &from, &adoption)?;
    // An entry still kept as moving moves first, or, holding what it did
    // not, keeps anything else from moving, so the record never stops
    // keeping it (sm-2eo.7 R10, R12); so does a folder merging in (R13).
    let in_flight_moved = match adoption.in_flight_move.is_some() {
        true => still_to_move && adoption.resume_in_flight_move(&from, into)?,
        false => true,
    };
    let all_moved = match in_flight_moved && merge_goes_on {
        true => adopt_legacy_entries(&from, into, "", into, &mut adoption)?,
        false => false,
    };
    save_legacy_repoint_from(into, &from, &adoption)?;
    if all_moved {
        let _ = fs::remove_file(into.join(LEGACY_ADOPTION_PENDING));
    }
    Ok(())
}

/// Hold `base`'s adoption lock until the guard drops, waiting for a process
/// that holds it.
fn lock_legacy_adoption(base: &Path) -> Result<fs::File> {
    use fs2::FileExt;
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(base.join(LEGACY_ADOPTION_LOCK))?;
    // Fully qualified, as for the library lease.
    FileExt::lock_exclusive(&file)?;
    Ok(file)
}

/// Moves the old library's database in as one, with the key its settings
/// are encrypted with, and says whether they are in (or there was no
/// database). A database already in the library when the move would begin
/// is never replaced: both stay, and so do the old library's skills, with
/// the database that records them. Once begun, the move only goes forward,
/// a file at a time, from wherever an earlier start stopped; a file that
/// cannot move yet (another program holding it open), that is in neither
/// place, or that would land on one already there, refuses the opening,
/// which would otherwise open the database without it, or make a new key in
/// place of its own.
fn adopt_legacy_database(from: &Path, into: &Path, adoption: &mut LegacyAdoption) -> Result<bool> {
    if adoption.database_is_in() {
        return Ok(true);
    }
    adoption.begin_again_if_reunited(from, into)?;
    if adoption.expected_db_files.is_none() && !plan_database_handoff(from, into, adoption)? {
        return Ok(false);
    }
    move_database_in(from, into, adoption)?;
    Ok(true)
}

/// Settle, before any of it moves, which of the old database's files and
/// key are to move in, and keep that in the record: from then on each is
/// waited for until it is here. Says whether they move: not when the
/// library has a database of its own, which keeps it. An earlier version's
/// handoff, stopped before it kept which files it moved, takes those here
/// as moved, and is only resumed from an old library that still holds some
/// of the database. Refuses the opening when one of them would land on a
/// file already here, or the files here are not those of the database
/// still to come.
fn plan_database_handoff(from: &Path, into: &Path, adoption: &mut LegacyAdoption) -> Result<bool> {
    let in_from = |name: &String| is_taken(&from.join(name));
    let in_into = |name: &String| is_taken(&into.join(name));
    let family = handoff_files();
    let [database, wal, _, key] = &family;
    let not_started = !adoption.db_handoff_started && !adoption.db_handoff_complete;
    let fresh = not_started && !adoption.begun_unrecorded;
    let old_files: Vec<&String> = family.iter().filter(|name| in_from(name)).collect();

    // Two databases; or, before anything moved, files of a database the old
    // library no longer holds. An earlier version moved the database file
    // first: one still in the old library never moved.
    let keeps_its_own =
        not_started && in_into(database) && (in_from(database) || (fresh && !old_files.is_empty()));
    if keeps_its_own {
        record_startup_error(format!(
            "central repo: the old library {} was not taken in, because {} is already there; \
             both libraries keep their own database files, each with its own skills",
            from.display(),
            into.join(database).display()
        ));
        // None of the old database is on its way: the library's own opens.
        adoption.begun_unrecorded = false;
        adoption.save(into)?;
        return Ok(false);
    }
    if !adoption.db_handoff_complete && !in_into(database) {
        anyhow::ensure!(
            in_from(database) || !in_from(wal),
            "The old library {} holds its database's WAL but not the database itself; put the \
             database back beside it and try again",
            from.display()
        );
    }
    if !fresh {
        ensure_still_the_old_library(from, into, adoption)?;
    }

    let carried = |name: &&String| *name == key || !adoption.db_handoff_complete;
    let moving: BTreeSet<String> = old_files.into_iter().filter(carried).cloned().collect();
    // What an earlier version moved before keeping which files it moved. It
    // moved the database file first: before that one is here, none of the
    // files here is the old database's (sm-2eo.7 R9).
    let arrived: BTreeSet<String> = match !fresh && in_into(database) {
        true => family.iter().filter(|name| in_into(name) && !in_from(name)).cloned().collect(),
        false => BTreeSet::new(),
    };
    for name in &moving {
        ensure_room_for(from, into, name)?;
    }
    let expected: BTreeSet<String> = moving.union(&arrived).cloned().collect();
    ensure_only_the_handoffs_files_are_here(into, &expected, &arrived)?;
    // What each file to move holds, kept with the plan before the first of
    // them moves: another file put in one's place is never taken for it
    // (sm-2eo.7 R11). What arrived kept nothing of it.
    let mut digests = BTreeMap::new();
    for name in &moving {
        let source = from.join(name);
        let digest = entry_digest(&source)
            .with_context(|| format!("Cannot read the old library's {}", source.display()))?;
        digests.insert(name.clone(), digest);
    }
    for (name, digest) in digests {
        adoption.expected_db_digests.entry(name).or_insert(digest);
    }
    let unbound = arrived.iter().filter(|name| !adoption.expected_db_digests.contains_key(*name));
    adoption.unbound_db_files.extend(unbound.cloned());
    adoption.expected_db_files = Some(expected);
    adoption.moved_db_files = arrived;
    adoption.db_handoff_started = true;
    adoption.save(into)?;
    Ok(true)
}

/// An error unless `from` can be the old library an earlier version's
/// handoff stopped in: not an empty folder in its place, nor, when the
/// database had begun to move and not all of it had, a folder that holds
/// none of its files, whatever else it holds. A handoff its record says
/// began, without which files it was to move, needs one of the database's
/// own: a key alone, as any library has one, is not the old library's
/// (sm-2eo.7 R9). One the record left empty may have moved all but the key.
fn ensure_still_the_old_library(from: &Path, into: &Path, adoption: &LegacyAdoption) -> Result<()> {
    let unreadable = || format!("Cannot read the old library {}", from.display());
    let first = fs::read_dir(from).with_context(unreadable)?.next();
    let is_empty = first.transpose().with_context(unreadable)?.is_none();
    anyhow::ensure!(
        !is_empty,
        "The old library {} is empty, and its database may still be part in it, where it was \
         before; put it back, so the rest of the database moves in, and try again",
        from.display()
    );
    let holds_any = |names: &[String]| names.iter().any(|name| is_taken(&from.join(name)));
    let begun_unlisted = adoption.db_handoff_started
        && !adoption.db_handoff_complete
        && adoption.expected_db_files.is_none();
    let holds_enough = if begun_unlisted {
        holds_any(&database_files())
    } else if adoption.begun_unrecorded && is_taken(&into.join(DB_FILE_NAME)) {
        holds_any(&handoff_files())
    } else {
        true
    };
    anyhow::ensure!(
        holds_enough,
        "The old library {} holds none of its database's files, and an earlier version stopped \
         moving them before keeping which had moved: whether all are in cannot be told. Put \
         the old library back and try again; or, if every file of its database is in {}, \
         remove {} and try again",
        from.display(),
        into.display(),
        into.join(LEGACY_ADOPTION_PENDING).display()
    );
    if adoption.begun_unrecorded && holds_only_a_key(from, into) {
        ensure_key_opens_the_database(from, into)?;
        ensure_no_wal_is_elsewhere(from, into)?;
    }
    Ok(())
}

/// Whether, of the database's files and key, `from` holds the key alone
/// and `into` the database file, whatever else of it: what any library
/// holds, the old one or another, after its database moved; so the key is
/// not the old library's for being there (sm-2eo.7 R10, R11).
fn holds_only_a_key(from: &Path, into: &Path) -> bool {
    let [database, wal, shm] = database_files();
    let in_from = |name: &str| is_taken(&from.join(name));
    in_from(SECRET_KEY_FILE_NAME)
        && ![&database, &wal, &shm].into_iter().any(|name| in_from(name))
        && is_taken(&into.join(&database))
}

/// An error when the database in `into` has no WAL beside it, and `from`,
/// holding its key alone of it, holds none of the skill folders that
/// database records there either. An earlier version moved the database
/// before the rest of the old library: a WAL with its latest changes that
/// was in the old library when it stopped would be beside the skills that
/// did not move. A folder holding none of them may be another in its place,
/// the key copied into it, while the old library and its WAL are elsewhere:
/// whatever else it holds, however rightly the key opens the database
/// (sm-2eo.7 R11, R12). A skill folder is one only as a folder of its own
/// holding its skill file: a file in its place, or a path that cannot be
/// inspected, is none (R13). The database's own header cannot tell whether
/// a WAL with later changes was left behind: SQLite keeps it the same while
/// a WAL is in use and after its last connection closed cleanly.
fn ensure_no_wal_is_elsewhere(from: &Path, into: &Path) -> Result<()> {
    let [database, wal, _] = database_files();
    if is_taken(&into.join(&wal)) {
        return Ok(());
    }
    let db_path = into.join(&database);
    let folders = skill_folders_recorded(&db_path).with_context(|| {
        format!("Cannot read which skills {} records in the old library", db_path.display())
    })?;
    let still_there = holds_a_skill_folder(from, &folders)?;
    anyhow::ensure!(
        still_there,
        "The old library {} holds its database's key and none of the skills its database records \
         there, and {} is in the library without a WAL: whether the WAL with its latest changes \
         is elsewhere, with the rest of the old library, cannot be told. Put the old library \
         back where it was, move {} back into it beside its WAL and key, and try again; or, if \
         {} is the whole of the old database, move {} into {}, remove {}, and try again",
        from.display(),
        db_path.display(),
        db_path.display(),
        db_path.display(),
        from.join(SECRET_KEY_FILE_NAME).display(),
        into.display(),
        into.join(LEGACY_ADOPTION_PENDING).display()
    );
    Ok(())
}

/// Whether `from` still holds one of `folders` below it as a skill folder.
fn holds_a_skill_folder(from: &Path, folders: &[PathBuf]) -> Result<bool> {
    for folder in folders {
        let rel = relative_below(folder, from).filter(|rel| !rel.as_os_str().is_empty());
        if let Some(rel) = rel {
            if is_skill_folder(&from.join(rel))? {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Whether `path` is a skill folder: a folder itself, not a link or anything
/// standing in for one, holding a skill file. An error when either cannot be
/// inspected: what cannot be told is never taken for one.
fn is_skill_folder(path: &Path) -> Result<bool> {
    let inspect = |path: &Path| match fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("Cannot inspect {}", path.display())),
    };
    if !inspect(path)?.is_some_and(|meta| is_plain_dir(&meta)) {
        return Ok(false);
    }
    for marker in crate::core::merge::snapshot::SKILL_DIR_MARKERS {
        if inspect(&path.join(marker))?.is_some_and(|meta| meta.is_file()) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The folders of the skills the database at `db_path` records, read as it
/// is on disk ([`open_as_it_is`]).
fn skill_folders_recorded(db_path: &Path) -> Result<Vec<PathBuf>> {
    let conn = open_as_it_is(db_path)?;
    let mut statement = conn.prepare("SELECT central_path FROM skills")?;
    let paths = statement.query_map([], |row| row.get::<_, String>(0))?;
    paths.map(|path| Ok(PathBuf::from(path?))).collect()
}

/// The database at `db_path`, opened read-only as immutable: nothing is
/// written to it, nor beside it, and a WAL beside it is not read.
fn open_as_it_is(db_path: &Path) -> Result<rusqlite::Connection> {
    use rusqlite::OpenFlags;
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
        | OpenFlags::SQLITE_OPEN_NO_MUTEX
        | OpenFlags::SQLITE_OPEN_URI;
    let uri = format!("{}?immutable=1", sqlite_file_uri(db_path));
    Ok(rusqlite::Connection::open_with_flags(uri, flags)?)
}

/// An error unless the key in `from` opens one of the encrypted settings of
/// the database in `into`, read as it is on disk, read-only and with no file
/// made beside it: a key that opens none of them may be another library's,
/// and the database would open with it in place of its own (sm-2eo.7 R10).
fn ensure_key_opens_the_database(from: &Path, into: &Path) -> Result<()> {
    let key_path = from.join(SECRET_KEY_FILE_NAME);
    let db_path = into.join(DB_FILE_NAME);
    let opens = key_opens_a_setting(&key_path, &db_path).with_context(|| {
        format!("Cannot tell whether {} is the key of {}", key_path.display(), db_path.display())
    })?;
    anyhow::ensure!(
        opens,
        "The old library {} holds a key and none of its database's files, and the key opens \
         nothing in {}: it may be another library's. Put the old library's key there in its \
         place and try again; or, if {} is no database of the old library's, move it aside \
         and try again",
        from.display(),
        db_path.display(),
        db_path.display()
    );
    Ok(())
}

/// Whether the 32-byte key at `key_path` decrypts one of the encrypted
/// settings of the database at `db_path`, read as it is on disk
/// ([`open_as_it_is`]).
fn key_opens_a_setting(key_path: &Path, db_path: &Path) -> Result<bool> {
    let Ok(key) = <[u8; 32]>::try_from(fs::read(key_path)?.as_slice()) else {
        return Ok(false);
    };
    let conn = open_as_it_is(db_path)?;
    let mut statement = conn.prepare("SELECT value FROM settings WHERE value LIKE ?1")?;
    let pattern = format!("{}%", crate::core::crypto::ENC_PREFIX);
    let values = statement.query_map([pattern], |row| row.get::<_, String>(0))?;
    for value in values {
        if crate::core::crypto::decrypt(&key, &value?).is_ok() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// `path` as an SQLite `file:` URI, every byte that is not plainly part of a
/// path percent-encoded.
fn sqlite_file_uri(path: &Path) -> String {
    let path = dunce::simplified(path).to_string_lossy().replace('\\', "/");
    let mut uri = String::from(if path.starts_with('/') { "file://" } else { "file:///" });
    for byte in path.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' | b':' => {
                uri.push(char::from(byte));
            }
            other => uri.push_str(&format!("%{other:02X}")),
        }
    }
    uri
}

/// An error when the library holds one of the database's files that the
/// handoff did not bring in (`moved`, of `expected`): one it is not to move,
/// or one it is still to move. Nothing is checked when it moves none: the
/// files here are then the library's own.
fn ensure_only_the_handoffs_files_are_here(
    into: &Path,
    expected: &BTreeSet<String>,
    moved: &BTreeSet<String>,
) -> Result<()> {
    if expected.is_empty() {
        return Ok(());
    }
    let unplanned = handoff_files()
        .into_iter()
        .find(|name| is_taken(&into.join(name)) && !moved.contains(name));
    let Some(name) = unplanned else {
        return Ok(());
    };
    let here = into.join(&name);
    match expected.contains(&name) {
        true => anyhow::bail!(
            "The old library's {name} is still to move into the library, where {} is already; \
             move it aside and try again",
            here.display()
        ),
        false => anyhow::bail!(
            "The old library's database is moving into the library, where {} is, and is none \
             of the files moving with it; move it aside and try again",
            here.display()
        ),
    }
}

/// Move in, a file at a time and in [`handoff_files`]' order, each of the
/// database's files and key the handoff began with, from wherever an
/// earlier start stopped, and keep that all are in once none is left in the
/// old library. Each start first checks again that nothing else of a
/// database is here, and that each file that moved in, or is still to,
/// holds what it held when it was first to move (sm-2eo.7 R10).
fn move_database_in(from: &Path, into: &Path, adoption: &mut LegacyAdoption) -> Result<()> {
    adoption.settle_in_flight_db_file(from, into)?;
    adoption.bind_unbound_db_files(from, into)?;
    let expected = adoption.expected_db_files.clone().unwrap_or_default();
    ensure_only_the_handoffs_files_are_here(into, &expected, &adoption.moved_db_files)?;
    for name in handoff_files().iter().filter(|name| expected.contains(*name)) {
        let (source, dest) = (from.join(name), into.join(name));
        if adoption.moved_db_files.contains(name) {
            anyhow::ensure!(
                is_taken(&dest),
                "The old library's {name} moved into {}, and is no longer there; put it back \
                 and try again",
                into.display()
            );
            ensure_holds_what_moved(adoption, name, &dest)?;
            continue;
        }
        anyhow::ensure!(
            is_taken(&source),
            "The old library's {} is still to move into the library, and is not there; put \
             it back and try again",
            source.display()
        );
        ensure_room_for(from, into, name)?;
        let digest = entry_digest(&source)
            .with_context(|| format!("Cannot read the old library's {}", source.display()))?;
        let held = adoption.expected_db_digests.get(name).with_context(|| {
            format!(
                "The record of the old database's move into the library kept nothing of what \
                 {} held, and whether it is the old library's cannot be told; the library is \
                 not opened with it. If it is, put the whole database together in {} again: \
                 move each of its files that moved into {} back beside it and its key, and \
                 try again, and it moves in as one",
                source.display(),
                from.display(),
                into.display()
            )
        })?;
        anyhow::ensure!(
            *held == digest,
            "The old library's {} is not the file that was to move into the library when the \
             move began; put that one back and try again",
            source.display()
        );
        adoption.in_flight_db_file = Some(InFlightDbFile {
            name: name.clone(),
            digest,
        });
        adoption.save(into)?;
        fs::rename(&source, &dest).with_context(|| {
            format!(
                "Cannot move the old library's {} into {}; close any program using it and \
                 try again",
                source.display(),
                into.display()
            )
        })?;
        adoption.moved_db_files.insert(name.clone());
        adoption.in_flight_db_file = None;
        adoption.save(into)?;
    }
    if let Some(left) = handoff_files().iter().find(|name| is_taken(&from.join(name))) {
        anyhow::bail!(
            "The old library's {} did not move into {}; move one of them aside and try again",
            from.join(left).display(),
            into.display()
        );
    }
    adoption.db_handoff_complete = true;
    adoption.key_handoff_complete = true;
    adoption.begun_unrecorded = false;
    // The database opens next, and its files change as it does.
    adoption.expected_db_digests.clear();
    adoption.unbound_db_files.clear();
    adoption.save(into)
}

/// An error unless the database's `name`, moved in and at `dest`, still
/// holds what it held before it moved: another database's file in its
/// place is never opened as the old one's (sm-2eo.7 R10). Of what an
/// earlier version moved without keeping that, the database file and key
/// are taken as they are; a WAL or SHM, which another database's could
/// change, is not (sm-2eo.7 R11): it moves in again with the whole of its
/// database (R12).
fn ensure_holds_what_moved(adoption: &LegacyAdoption, name: &str, dest: &Path) -> Result<()> {
    let Some(held) = adoption.expected_db_digests.get(name) else {
        let unbound = adoption.unbound_db_files.contains(name);
        anyhow::ensure!(
            unbound && !is_sidecar(name),
            "{} moved into the library before what each of the old database's files held was \
             kept, and whether it is the old library's {name} cannot be told; the database is \
             not opened with it. If it is, move it back into {}, with each of the old \
             database's files that moved into the library, so the whole database is together \
             there again, and try again: it moves in as one. If it is not, move it aside, put \
             the old library's own into {}, and try again",
            dest.display(),
            adoption.legacy_root,
            adoption.legacy_root
        );
        return Ok(());
    };
    let here = entry_digest(dest)
        .with_context(|| format!("Cannot read {} to tell whether it moved in", dest.display()))?;
    anyhow::ensure!(
        here == *held,
        "{} is not the old library's {name}, which moved into the library; move it aside, put \
         the one that moved back, and try again",
        dest.display()
    );
    Ok(())
}

/// An error when `from`'s `name` is still to move into `into`, where
/// something is already.
fn ensure_room_for(from: &Path, into: &Path, name: &str) -> Result<()> {
    let (source, dest) = (from.join(name), into.join(name));
    anyhow::ensure!(
        !is_taken(&source) || !is_taken(&dest),
        "The old library's {} is still to move into the library, where {} is already; \
         move one of them aside and try again",
        source.display(),
        dest.display()
    );
    Ok(())
}

/// A folder itself, not a link, junction or other reparse point standing in
/// for one: merging into it stays inside the library.
pub(crate) fn is_plain_dir(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return false;
        }
    }
    meta.is_dir()
}

/// Moves what `from` holds into `into`, never over anything already there,
/// and says whether all of it is in. `rel` is where `from` is in the old
/// library, empty at its root. At the root, a folder on both sides (neither
/// of them a link) is merged one level down, so each skill folder moves
/// whole, and the database's files and key are passed over: they are
/// [`adopt_legacy_database`]'s. Anything else already there keeps both and
/// leaves the adoption unfinished. What moves with each entry is kept in
/// `adoption`, saved in `library` before it moves (as on its way) and once
/// it has. An entry of the folder merging in ([`LegacyAdoption::in_flight_merge`])
/// moves only while it holds what it held when the merge began; anything
/// else there stays (sm-2eo.7 R13).
fn adopt_legacy_entries(
    from: &Path,
    into: &Path,
    rel: &str,
    library: &Path,
    adoption: &mut LegacyAdoption,
) -> Result<bool> {
    let Ok(entries) = fs::read_dir(from) else {
        return Ok(false);
    };
    let at_library_root = rel.is_empty();
    let reserved = database_files();
    let mut all_moved = true;
    for entry in entries {
        let Ok(entry) = entry else {
            all_moved = false;
            continue;
        };
        let name = entry.file_name();
        let is_reserved = name == SECRET_KEY_FILE_NAME
            || reserved.iter().any(|reserved| name == reserved.as_str());
        if at_library_root && is_reserved {
            continue;
        }
        let entry_rel = match rel {
            "" => name.to_string_lossy().into_owned(),
            _ => format!("{rel}/{}", name.to_string_lossy()),
        };
        let (path, dest) = (entry.path(), into.join(&name));
        let dest_meta = match fs::symlink_metadata(&dest) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let survey = match survey_entry(&path, &entry_rel) {
                    Ok(survey) => survey,
                    Err(err) => {
                        log::warn!("{path:?} stays in the old library: unreadable ({err:#})");
                        all_moved = false;
                        continue;
                    }
                };
                let merging = adoption.in_flight_merge.as_ref().filter(|merge| merge.rel == rel);
                let held_when_moving = merging.map(|merge| merge.digests.get(&entry_rel));
                if held_when_moving.is_some_and(|digest| digest != Some(&survey.digest)) {
                    record_startup_error(format!(
                        "central repo: {} stays in the old library: it is not what it held when \
                         its folder began to move into the library",
                        path.display()
                    ));
                    all_moved = false;
                    continue;
                }
                adoption.in_flight_move = Some(InFlightMove {
                    rel: entry_rel,
                    paths: survey.paths,
                    digest: survey.digest,
                    digests: survey.digests,
                    streamed: false,
                });
                adoption.save(library)?;
                if let Err(err) = fs::rename(&path, &dest) {
                    // Still kept as moving, with what it held: the next start
                    // moves it on only while it holds that, and nothing else
                    // moves meanwhile (sm-2eo.7 R11).
                    log::warn!("Could not move {path:?} out of the old library: {err}");
                    return Ok(false);
                }
                let in_flight = adoption.in_flight_move.take().unwrap_or_default();
                adoption.take_in(in_flight);
                adoption.save(library)?;
                continue;
            }
            Err(_) => {
                all_moved = false;
                continue;
            }
            Ok(meta) => meta,
        };
        let both_folders = at_library_root && is_plain_dir(&dest_meta) && is_plain_dir_at(&path);
        if both_folders {
            all_moved &= adopt_legacy_entries(&path, &dest, &entry_rel, library, adoption)?;
            if adoption.in_flight_move.is_some() {
                return Ok(false);
            }
            adoption.finish_merge(&path, &entry_rel, library)?;
        } else {
            log::warn!("{path:?} stays in the old library: {dest:?} is already there");
            all_moved = false;
        }
    }
    Ok(all_moved)
}

/// What an entry of the old library holds, as it is before it moves.
#[derive(Default)]
struct Survey {
    /// What moves with it, as `/`-separated paths under the old library:
    /// each folder, kept with a trailing `/`, and each thing it holds, at
    /// any depth; a link, or anything else, itself. A folder never vouches
    /// for one made in it after it moved (sm-2eo.7 R8).
    paths: BTreeSet<String>,
    /// What the entry, and each folder, link and file in it, holds
    /// ([`entry_digest`]), by its path under the old library, without a
    /// trailing `/`.
    digests: BTreeMap<String, String>,
    /// What the entry holds.
    digest: String,
}

/// Survey `path`, at `rel` in the old library, without following a link,
/// however deep it goes: an error when anything in it cannot be read.
fn survey_entry(path: &Path, rel: &str) -> Result<Survey> {
    /// A folder is entered to list what it holds, and left once all of
    /// that is digested: its digest is theirs, in the order of their names.
    enum Visit {
        Enter(PathBuf, String),
        Leave(String, Vec<std::ffi::OsString>),
    }
    let mut survey = Survey::default();
    // The digests of what is done and not yet taken into its folder's.
    let mut done: Vec<String> = Vec::new();
    let mut work = vec![Visit::Enter(path.to_path_buf(), rel.to_string())];
    while let Some(visit) = work.pop() {
        match visit {
            Visit::Enter(path, rel) => {
                let meta = fs::symlink_metadata(&path)
                    .with_context(|| format!("Cannot inspect {}", path.display()))?;
                if !is_plain_dir(&meta) {
                    let digest = leaf_digest(&path, &meta)?;
                    // A link or a file moves as itself: what is at its path,
                    // and below it, is what moved only while it is what it
                    // was (sm-2eo.7 R10, R11).
                    survey.digests.insert(rel.clone(), digest.clone());
                    done.push(digest);
                    survey.paths.insert(rel);
                    continue;
                }
                let listed: std::io::Result<Vec<_>> = fs::read_dir(&path).and_then(|entries| {
                    entries.map(|entry| entry.map(|entry| entry.file_name())).collect()
                });
                let mut names = listed.with_context(|| format!("Cannot list {}", path.display()))?;
                names.sort();
                survey.paths.insert(format!("{rel}/"));
                let children: Vec<_> = names
                    .iter()
                    .map(|name| (path.join(name), format!("{rel}/{}", name.to_string_lossy())))
                    .collect();
                work.push(Visit::Leave(rel, names));
                // Last pushed is first entered: in the order of their names.
                for (child, child_rel) in children.into_iter().rev() {
                    work.push(Visit::Enter(child, child_rel));
                }
            }
            Visit::Leave(rel, names) => {
                let held = done.split_off(done.len() - names.len());
                let mut hasher = Sha256::new();
                hasher.update(b"dir\0");
                for (name, digest) in names.iter().zip(&held) {
                    hasher.update(name.to_string_lossy().as_bytes());
                    hasher.update(b"\0");
                    hasher.update(digest.as_bytes());
                }
                hasher.update(b"end\0");
                let digest = hex(hasher);
                survey.digests.insert(rel, digest.clone());
                done.push(digest);
            }
        }
    }
    survey.digest = done.pop().unwrap_or_default();
    survey.digests.entry(rel.to_string()).or_insert_with(|| survey.digest.clone());
    Ok(survey)
}

/// What a file holds, or which way a link points, never what it leads to.
fn leaf_digest(path: &Path, meta: &fs::Metadata) -> Result<String> {
    let mut hasher = Sha256::new();
    if meta.file_type().is_symlink() {
        hasher.update(b"link\0");
        hasher.update(read_link_bytes(path)?);
    } else {
        hash_file(&mut hasher, path)?;
    }
    Ok(hex(hasher))
}

/// What `path` holds as a record of [`LISTING_RECEIPT_VERSION`] digested
/// it, as one stream: each folder's names, in their order, each with what it
/// holds; each file's length and bytes; each link's target, never what it
/// leads to (sm-2eo.7 R10).
fn streamed_digest(path: &Path) -> Result<String> {
    enum Step {
        Entry(PathBuf),
        Bytes(Vec<u8>),
    }
    let mut hasher = Sha256::new();
    let mut work = vec![Step::Entry(path.to_path_buf())];
    while let Some(step) = work.pop() {
        let path = match step {
            Step::Bytes(bytes) => {
                hasher.update(&bytes);
                continue;
            }
            Step::Entry(path) => path,
        };
        let meta = fs::symlink_metadata(&path)
            .with_context(|| format!("Cannot inspect {}", path.display()))?;
        if !is_plain_dir(&meta) {
            match meta.file_type().is_symlink() {
                true => {
                    hasher.update(b"link\0");
                    hasher.update(read_link_bytes(&path)?);
                }
                false => hash_file(&mut hasher, &path)?,
            }
            continue;
        }
        let listed: std::io::Result<Vec<_>> = fs::read_dir(&path).and_then(|entries| {
            entries.map(|entry| entry.map(|entry| entry.file_name())).collect()
        });
        let mut names = listed.with_context(|| format!("Cannot list {}", path.display()))?;
        names.sort();
        hasher.update(b"dir\0");
        work.push(Step::Bytes(b"end\0".to_vec()));
        // Last pushed is first taken: each name, then what it holds, in order.
        for name in names.into_iter().rev() {
            let mut named = name.to_string_lossy().into_owned().into_bytes();
            named.push(0);
            work.push(Step::Entry(path.join(&name)));
            work.push(Step::Bytes(named));
        }
    }
    Ok(hex(hasher))
}

/// Which way the link at `path` points, as digests take it.
fn read_link_bytes(path: &Path) -> Result<Vec<u8>> {
    let target = fs::read_link(path)
        .with_context(|| format!("Cannot read the link {}", path.display()))?;
    Ok(target.to_string_lossy().into_owned().into_bytes())
}

/// Feed `hasher` a file as digests take it: its length, then its bytes,
/// read a part at a time. An error when the file changes length as it is
/// read: what it holds is then not what was digested.
fn hash_file(hasher: &mut Sha256, path: &Path) -> Result<()> {
    use std::io::Read;
    let context = || format!("Cannot read {}", path.display());
    let mut file = fs::File::open(path).with_context(context)?;
    let length = file.metadata().with_context(context)?.len();
    hasher.update(b"file\0");
    hasher.update(length.to_le_bytes());
    let mut buffer = [0u8; 65536];
    let mut read = 0u64;
    loop {
        let count = match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => count,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err).with_context(context),
        };
        hasher.update(&buffer[..count]);
        read += count as u64;
    }
    anyhow::ensure!(read == length, "{} changed while it was read", path.display());
    Ok(())
}

fn hex(hasher: Sha256) -> String {
    hasher.finalize().iter().map(|byte| format!("{byte:02x}")).collect()
}

/// What `path` holds, down to the last byte, as a SHA-256 in hex: its
/// files' names and contents and its links' targets, never what a link
/// leads to, however deep it goes. The same wherever it is: an entry that
/// moved keeps it.
pub(crate) fn entry_digest(path: &Path) -> Result<String> {
    Ok(survey_entry(path, "")?.digest)
}

/// Whether `adopted`, as an adoption keeps what moved, vouches that `rel`
/// moved in: a listed folder (a trailing `/`) for itself alone, anything
/// else for itself and all it holds. Names compare as this platform does:
/// without regard to case on Windows.
fn vouches_for(adopted: &str, rel: &str) -> bool {
    let (adopted, rel) = (comparable_name(adopted), comparable_name(rel));
    match adopted.strip_suffix('/') {
        Some(folder) => folder == rel,
        None => rel
            .strip_prefix(adopted.as_str())
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/')),
    }
}

fn comparable_name(name: &str) -> String {
    match cfg!(windows) {
        true => name.to_lowercase(),
        false => name.to_string(),
    }
}

/// `rel`'s parts, joined by `/`.
pub(crate) fn slash_separated(rel: &Path) -> String {
    let parts: Vec<_> = rel
        .components()
        .filter(|part| !matches!(part, Component::CurDir))
        .map(|part| part.as_os_str().to_string_lossy())
        .collect();
    parts.join("/")
}

/// `path` below `root`, as `path` spells it, however each is spelled: by
/// name, as this platform compares names (without regard to case on
/// Windows, `.` parts left out), or else by where `path`'s nearest existing
/// folder and `root` are on disk (a short name, a parent reached through a
/// link). Empty for `root` itself; `None` when `path` is not inside.
pub(crate) fn relative_below(path: &Path, root: &Path) -> Option<PathBuf> {
    let parts = parts_below(path, root).or_else(|| resolved_parts_below(path, root))?;
    Some(parts.iter().collect())
}

/// [`relative_below`] the old location `from`, for an absolute path not in
/// the new location `to` already: what is there stays, even when the old
/// location leads there (a link left in its place). A relative path, as a
/// link may hold, is never read from where this process runs.
pub(crate) fn relative_below_old(path: &Path, from: &Path, to: &Path) -> Option<PathBuf> {
    if !path.is_absolute() || named_within(path, to) {
        return None;
    }
    if let Some(parts) = parts_below(path, from) {
        return Some(parts.iter().collect());
    }
    let parts = resolved_parts_below(path, from)?;
    match resolved_parts_below(path, to) {
        Some(_) => None,
        None => Some(parts.iter().collect()),
    }
}

fn named_within(path: &Path, root: &Path) -> bool {
    let (path, root) = (comparable_parts(path), comparable_parts(root));
    path.len() >= root.len() && path.iter().zip(&root).all(|(part, root_part)| part == root_part)
}

/// `path`'s parts, without `.`, and without regard to case on Windows.
fn comparable_parts(path: &Path) -> Vec<String> {
    path.components()
        .filter(|part| !matches!(part, Component::CurDir))
        .map(|part| comparable_name(&part.as_os_str().to_string_lossy()))
        .collect()
}

/// `path`'s parts below `root`, as `path` spells them, when it is inside by
/// name ([`named_within`]).
fn parts_below(path: &Path, root: &Path) -> Option<Vec<String>> {
    if !named_within(path, root) {
        return None;
    }
    let parts = path
        .components()
        .filter(|part| !matches!(part, Component::CurDir))
        .skip(comparable_parts(root).len())
        .map(|part| part.as_os_str().to_string_lossy().into_owned())
        .collect();
    Some(parts)
}

/// [`parts_below`], for where `path`'s nearest existing folder and `root`
/// are on disk. `None` when either cannot be found.
fn resolved_parts_below(path: &Path, root: &Path) -> Option<Vec<String>> {
    let root = dunce::canonicalize(root).ok()?;
    let mut existing = path;
    let mut below = Vec::new();
    while !existing.exists() {
        below.push(existing.file_name()?);
        existing = existing.parent()?;
    }
    let mut resolved = dunce::canonicalize(existing).ok()?;
    resolved.extend(below.iter().rev());
    parts_below(&resolved, &root)
}

/// What names the old library and is still to be rewritten: its path, this
/// library's, and what of the old one moved in.
pub(crate) struct LegacyRepoint {
    pub from: PathBuf,
    pub to: PathBuf,
    adopted_paths: BTreeSet<String>,
    /// See [`LegacyRepointRecord::adopted_digests`], by [`comparable_name`].
    adopted_digests: BTreeMap<String, String>,
    /// See [`LegacyRepointRecord::historical_unlisted_reconcile`].
    moves_unproven: bool,
    /// See [`LegacyRepointRecord::historical_undigested_paths`], by
    /// [`comparable_name`], without a trailing `/`.
    undigested: BTreeSet<String>,
    /// The folders proven moved in at this start, with what each held.
    proven: BTreeMap<String, String>,
    /// See [`LegacyRepointRecord::pending_sync_ids`].
    pending_sync_ids: BTreeSet<String>,
}

impl LegacyRepoint {
    /// Whether `rel`, a path under the old library, moved in: what was there
    /// when it moved, or was proven so since. Only that is proof it is what
    /// is now at the same path here; anything else there may be another's.
    pub(crate) fn moved_in(&self, rel: &Path) -> bool {
        let rel = slash_separated(rel);
        self.adopted_paths.iter().any(|adopted| vouches_for(adopted, &rel))
    }

    /// Whether `here` holds what was at `rel` under the old library when it
    /// moved in, as was kept then. Below what moved as itself (a link, a
    /// file), only while that is still what it was: a link pointed
    /// elsewhere leads to another's folder, and no file holds a folder
    /// (sm-2eo.7 R11). With nothing kept of what `rel` held, only below a
    /// link that is, or where an earlier version's record leaves it to be
    /// proven by its name ([`Self::proves_by_name`]). An error when what is
    /// here cannot be read (sm-2eo.7 R9).
    pub(crate) fn holds_what_moved(&self, rel: &Path, here: &Path) -> Result<bool> {
        let rel = slash_separated(rel);
        let mut below_what_moved = false;
        for adopted in &self.adopted_paths {
            let moved_as_itself = !adopted.ends_with('/') && vouches_for(adopted, &rel);
            if !moved_as_itself || comparable_name(adopted) == comparable_name(&rel) {
                continue;
            }
            let Some(kept) = self.adopted_digests.get(&comparable_name(adopted)) else {
                return Ok(false);
            };
            if entry_digest(&self.to.join(adopted))? != *kept {
                return Ok(false);
            }
            below_what_moved = true;
        }
        match self.adopted_digests.get(&comparable_name(&rel)) {
            Some(kept) => Ok(entry_digest(here)? == *kept),
            None => Ok(below_what_moved || self.proves_by_name(Path::new(&rel))),
        }
    }

    /// Whether what of the old library moved in can be proven now
    /// ([`Self::prove_moved`]): the old library says what is no longer in
    /// it, unless it is away while some of it is still to move in.
    pub(crate) fn can_prove_moves(&self) -> bool {
        is_plain_dir_at(&self.from) || !is_taken(&self.to.join(LEGACY_ADOPTION_PENDING))
    }

    /// Whether an earlier version's record leaves `rel`, a path under the
    /// old library, to be proven moved in by its name too, where no content
    /// hash says: anything, where the record did not list what moved; else
    /// only what its list names without a digest (sm-2eo.7 R11). Once that
    /// is done, only a content hash proves more (sm-2eo.7 R9).
    pub(crate) fn proves_by_name(&self, rel: &Path) -> bool {
        let rel = comparable_name(&slash_separated(rel));
        self.moves_unproven || self.undigested.contains(&rel)
    }

    /// Take `rel`, a folder under the old library, as moved in, holding
    /// `digest`: what is at the same path here was proven what was there.
    pub(crate) fn prove_moved(&mut self, rel: &Path, digest: String) {
        let rel = slash_separated(rel);
        self.adopted_paths.insert(format!("{rel}/"));
        self.adopted_digests.insert(comparable_name(&rel), digest.clone());
        self.proven.insert(rel, digest);
    }

    /// Keep what was proven moved in, and that nothing more is to be proven
    /// by name: from now on only that, what a content hash proves, and what
    /// this version moves in, counts as moved.
    pub(crate) fn finish_proving(&mut self) -> Result<()> {
        if !self.moves_unproven && self.undigested.is_empty() && self.proven.is_empty() {
            return Ok(());
        }
        self.moves_unproven = false;
        self.undigested.clear();
        let proven = std::mem::take(&mut self.proven);
        self.update_record(|record| {
            for (rel, digest) in proven {
                record.adopted_paths.insert(format!("{rel}/"));
                record.adopted_digests.insert(rel, digest);
            }
            record.historical_unlisted_reconcile = false;
            record.historical_undigested_paths.clear();
        })
    }

    /// The skills whose sync record is still to be written.
    pub(crate) fn pending_sync_ids(&self) -> &BTreeSet<String> {
        &self.pending_sync_ids
    }

    /// Keep `ids` as skills whose sync record is still to be written, before
    /// any of them leaves the old library: a start that stops before writing
    /// one writes it at the next.
    pub(crate) fn await_sync_records(
        &mut self,
        ids: impl IntoIterator<Item = String>,
    ) -> Result<()> {
        let new: BTreeSet<String> =
            ids.into_iter().filter(|id| !self.pending_sync_ids.contains(id)).collect();
        if new.is_empty() {
            return Ok(());
        }
        self.update_record(|record| record.pending_sync_ids.extend(new.iter().cloned()))?;
        self.pending_sync_ids.extend(new);
        Ok(())
    }

    /// Forget `ids`, whose sync record is written or needs none.
    pub(crate) fn sync_records_settled(&mut self, ids: &[String]) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        for id in ids {
            self.pending_sync_ids.remove(id);
        }
        self.update_record(|record| {
            for id in ids {
                record.pending_sync_ids.remove(id);
            }
        })
    }

    /// Change the record in this library as `change` does, under the lock
    /// taking in the old library takes: nothing it keeps meanwhile is lost.
    fn update_record(&self, change: impl FnOnce(&mut LegacyRepointRecord)) -> Result<()> {
        let _lock = lock_legacy_adoption(&self.to)?;
        let path = self.to.join(LEGACY_REPOINT_FROM);
        let mut record = LegacyRepointRecord::read(&self.to)?
            .with_context(|| format!("{} is gone", path.display()))?;
        change(&mut record);
        record.save(&self.to)
    }
}

/// The old library whose paths still need rewriting to this one, while
/// [`LEGACY_REPOINT_FROM`] holds it, with what of it moved in so far. Call
/// [`clear_legacy_repoint_from`] once that is done, so a crash in between
/// retries at the next start.
pub(crate) fn take_legacy_repoint_from() -> Option<LegacyRepoint> {
    let base = base_dir();
    let record = LegacyRepointRecord::read(&base).ok().flatten()?;
    let (mut adopted_paths, mut adopted_digests) = (record.adopted_paths, record.adopted_digests);
    if let Ok(Some(adoption)) = LegacyAdoption::read(&base) {
        adopted_paths.extend(adoption.adopted_paths);
        adopted_digests.extend(adoption.adopted_digests);
    }
    let adopted_digests = adopted_digests
        .into_iter()
        .map(|(rel, digest)| (comparable_name(&rel), digest))
        .collect();
    let undigested = record.historical_undigested_paths.iter();
    let undigested = undigested.map(|rel| comparable_name(rel.trim_end_matches('/'))).collect();
    Some(LegacyRepoint {
        from: PathBuf::from(record.legacy_root),
        to: base,
        adopted_paths,
        adopted_digests,
        moves_unproven: record.historical_unlisted_reconcile,
        undigested,
        proven: BTreeMap::new(),
        pending_sync_ids: record.pending_sync_ids,
    })
}

/// Forget the old library once its paths are rewritten, unless some of it
/// is still to move in, or a skill of it still to have its sync record: the
/// next start finishes that too.
pub(crate) fn clear_legacy_repoint_from() -> Result<()> {
    let base = base_dir();
    let _lock = lock_legacy_adoption(&base)?;
    let awaiting_records =
        LegacyRepointRecord::read(&base)?.is_some_and(|record| !record.pending_sync_ids.is_empty());
    if awaiting_records || is_taken(&base.join(LEGACY_ADOPTION_PENDING)) {
        return Ok(());
    }
    match fs::remove_file(base.join(LEGACY_REPOINT_FROM)) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err.into()),
        _ => Ok(()),
    }
}

/// The skills of the old library whose sync record is still to be written
/// ([`LegacyRepointRecord::pending_sync_ids`]), those waiting for a sync
/// snapshot ([`LEGACY_SYNC_RECORDS_AWAITED`]) included.
pub(crate) fn skills_awaiting_sync_records() -> BTreeSet<String> {
    let base = base_dir();
    [LEGACY_REPOINT_FROM, LEGACY_SYNC_RECORDS_AWAITED]
        .into_iter()
        .filter_map(|name| LegacyRepointRecord::read_at(&base.join(name)).ok().flatten())
        .flat_map(|record| record.pending_sync_ids)
        .collect()
}

/// Keep the old library's record aside ([`LEGACY_SYNC_RECORDS_AWAITED`]),
/// what names it being rewritten, while the skills still to have a sync
/// record wait for a snapshot to write it in. Nothing while any of the old
/// library is still to move in.
pub(crate) fn await_snapshot_for_sync_records() -> Result<()> {
    let base = base_dir();
    let _lock = lock_legacy_adoption(&base)?;
    if is_taken(&base.join(LEGACY_ADOPTION_PENDING)) {
        return Ok(());
    }
    fs::rename(base.join(LEGACY_REPOINT_FROM), base.join(LEGACY_SYNC_RECORDS_AWAITED))?;
    Ok(())
}

/// Make the record kept aside while sync records waited for a snapshot the
/// old library's record again, a snapshot being here or on its way: taking
/// in the old library is unfinished until each is written. Its skills join
/// those of a record kept since.
pub(crate) fn resume_awaited_sync_records() -> Result<()> {
    let base = base_dir();
    let aside = base.join(LEGACY_SYNC_RECORDS_AWAITED);
    if !is_taken(&aside) {
        return Ok(());
    }
    let _lock = lock_legacy_adoption(&base)?;
    let Some(awaited) = LegacyRepointRecord::read_at(&aside)? else {
        return Ok(());
    };
    match LegacyRepointRecord::read(&base)? {
        None => fs::rename(&aside, base.join(LEGACY_REPOINT_FROM))?,
        Some(mut record) => {
            record.pending_sync_ids.extend(awaited.pending_sync_ids);
            record.save(&base)?;
            fs::remove_file(&aside)?;
        }
    }
    Ok(())
}

/// Forget `ids` of the skills whose sync records waited for a snapshot
/// ([`LEGACY_SYNC_RECORDS_AWAITED`]), each written now one is here, or
/// needing none: the record kept aside goes with the last (sm-2eo.7 R13).
pub(crate) fn awaited_sync_records_settled(ids: &[String]) -> Result<()> {
    if ids.is_empty() {
        return Ok(());
    }
    let base = base_dir();
    let _lock = lock_legacy_adoption(&base)?;
    let aside = base.join(LEGACY_SYNC_RECORDS_AWAITED);
    let Some(mut awaited) = LegacyRepointRecord::read_at(&aside)? else {
        return Ok(());
    };
    for id in ids {
        awaited.pending_sync_ids.remove(id);
    }
    if !awaited.pending_sync_ids.is_empty() {
        return awaited.save_at(&aside);
    }
    fs::remove_file(&aside).with_context(|| format!("Cannot remove {}", aside.display()))
}

/// The old library, while taking it in, or rewriting what names it, is
/// unfinished: until then, nothing may decide from the skills folder alone
/// which skill a folder there is (sm-2eo.7).
pub(crate) fn legacy_adoption_unfinished() -> bool {
    let base = base_dir();
    is_taken(&base.join(LEGACY_ADOPTION_PENDING)) || is_taken(&base.join(LEGACY_REPOINT_FROM))
}

/// Where the old library is, or was: as an unfinished adoption keeps it,
/// else where this library would take it from. `None` for a library that
/// takes none (a `--skills-root` checkout).
pub(crate) fn legacy_root() -> Option<PathBuf> {
    let base = base_dir();
    let kept = take_legacy_repoint_from()
        .map(|repoint| repoint.from)
        .or_else(|| {
            let adoption = LegacyAdoption::read(&base).ok().flatten()?;
            Some(PathBuf::from(adoption.legacy_root)).filter(|root| !root.as_os_str().is_empty())
        });
    kept.or_else(|| legacy_library(&base))
}

#[cfg(test)]
pub(crate) fn set_test_home_dir_override(path: Option<PathBuf>) {
    *HOME_DIR_OVERRIDE
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap() = path;
}

#[cfg(test)]
pub(crate) fn set_test_config_path_override(path: Option<PathBuf>) {
    *CONFIG_PATH_OVERRIDE
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap() = path;
}

fn config_file_path() -> PathBuf {
    #[cfg(test)]
    if let Some(path) = CONFIG_PATH_OVERRIDE
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap()
        .clone()
    {
        return path;
    }
    dirs::config_dir()
        .unwrap_or_else(default_base_dir)
        .join("skills-manager")
        .join(CONFIG_FILE_NAME)
}

/// Distinguishes "no config file" (normal fresh install) from "config file
/// exists but cannot be used" (must never be silently treated as a fresh
/// install — that is how a configured library turns into an empty default
/// one and users report "all my skills are gone", issue #228 review).
#[derive(Debug)]
enum ConfigState {
    Missing,
    Valid(RepoPathConfig),
    Invalid(String),
}

fn load_config_state_from(path: &Path) -> ConfigState {
    let raw = match fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return ConfigState::Missing,
        Err(err) => {
            return ConfigState::Invalid(format!("cannot read {}: {err}", path.display()));
        }
    };
    match serde_json::from_str(&raw) {
        Ok(config) => ConfigState::Valid(config),
        Err(err) => ConfigState::Invalid(format!("corrupt JSON in {}: {err}", path.display())),
    }
}

fn load_config_state() -> ConfigState {
    load_config_state_from(&config_file_path())
}

fn load_config() -> RepoPathConfig {
    match load_config_state() {
        ConfigState::Valid(config) => config,
        ConfigState::Missing | ConfigState::Invalid(_) => RepoPathConfig::default(),
    }
}

fn save_config(config: &RepoPathConfig) -> Result<()> {
    let path = config_file_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, serde_json::to_vec_pretty(config)?)?;
    Ok(())
}

fn normalize_path(raw: &str) -> Result<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(anyhow!("Path cannot be empty"));
    }

    let expanded = if trimmed == "~" {
        dirs::home_dir().ok_or_else(|| anyhow!("Cannot determine home directory"))?
    } else if trimmed.starts_with("~/") || trimmed.starts_with("~\\") {
        dirs::home_dir()
            .ok_or_else(|| anyhow!("Cannot determine home directory"))?
            .join(&trimmed[2..])
    } else {
        PathBuf::from(trimmed)
    };

    if !expanded.is_absolute() {
        return Err(anyhow!("Central repository path must be absolute"));
    }

    let mut normalized = PathBuf::new();
    for component in expanded.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    Ok(normalized)
}

pub fn configured_base_dir() -> Option<PathBuf> {
    load_config()
        .repo_path
        .and_then(|path| normalize_path(&path).ok())
}

/// Where the user asked the library to live (takes effect at the next launch).
fn requested_base_from(config: &RepoPathConfig) -> PathBuf {
    config
        .repo_path
        .as_deref()
        .and_then(|path| normalize_path(path).ok())
        .unwrap_or_else(default_base_dir)
}

/// Where the library actually is: the source of a move that hasn't happened
/// yet, otherwise the requested location. Saving a new path therefore never
/// switches a running session — the move happens at the next launch.
fn live_base_from(config: &RepoPathConfig) -> PathBuf {
    if let Some(source) = config
        .pending_migration_from
        .as_deref()
        .and_then(|path| normalize_path(path).ok())
    {
        if source.is_dir() {
            return source;
        }
    }
    requested_base_from(config)
}

pub fn base_dir() -> PathBuf {
    if let Some(path) = BASE_DIR_OVERRIDE
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap()
        .clone()
    {
        return path;
    }

    live_base_from(&load_config())
}

/// The location a pending move will go to at the next launch, if any.
pub fn pending_base_dir() -> Option<PathBuf> {
    if base_dir_override_active() {
        return None;
    }
    let config = load_config();
    let requested = requested_base_from(&config);
    (live_base_from(&config) != requested).then_some(requested)
}

/// Whether an explicit runtime base-dir override is active (CLI `--skills-root`
/// / `--path`). Startup migration is skipped when it is — the caller chose a
/// specific library and the app's shared pending-migration marker doesn't apply.
pub(crate) fn base_dir_override_active() -> bool {
    BASE_DIR_OVERRIDE
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_some()
}

pub fn set_runtime_base_dir_override(path: Option<PathBuf>) {
    *BASE_DIR_OVERRIDE
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap() = path;
}

pub fn set_runtime_skills_dir_override(path: Option<PathBuf>) {
    *SKILLS_DIR_OVERRIDE
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap() = path;
}

#[cfg(test)]
pub(crate) fn set_test_base_dir_override(path: Option<PathBuf>) {
    set_runtime_base_dir_override(path);
    set_runtime_skills_dir_override(None);
}

pub fn skills_dir() -> PathBuf {
    if let Some(path) = SKILLS_DIR_OVERRIDE
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap()
        .clone()
    {
        return path;
    }
    base_dir().join("skills")
}

/// Verify every existing component, including the leaf. A missing suffix is
/// safe only after its nearest existing parent has passed the same check.
pub(crate) fn is_strictly_inside(path: &Path, root: &Path) -> bool {
    use std::path::Component;

    if !path.is_absolute() || path.components().any(|c| c == Component::ParentDir) {
        return false;
    }
    let Ok(physical_root) = root.canonicalize() else {
        return false;
    };
    let prefix: PathBuf = path.components().take(root.components().count()).collect();
    if !same_root_spelling(&prefix, root, &physical_root) {
        return false;
    }
    let Ok(suffix) = path.strip_prefix(&prefix) else {
        return false;
    };
    if suffix.as_os_str().is_empty()
        || !suffix
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
    {
        return false;
    }

    let mut current = prefix;
    for component in suffix.components() {
        current.push(component);
        match std::fs::symlink_metadata(&current) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return true,
            Err(_) => return false,
            Ok(_) => {}
        }
        let Ok(resolved) = current.canonicalize() else {
            return false;
        };
        if resolved == physical_root || !resolved.starts_with(&physical_root) {
            return false;
        }
    }
    true
}

fn same_root_spelling(path: &Path, root: &Path, physical_root: &Path) -> bool {
    // Accept case variants only when the filesystem confirms the same root.
    // An unrelated link pointing back into the library is not a record path.
    path == root
        || (cfg!(windows)
            && path.components().count() == root.components().count()
            && path.components().zip(root.components()).all(|(a, b)| {
                a.as_os_str().to_string_lossy().to_uppercase()
                    == b.as_os_str().to_string_lossy().to_uppercase()
            })
            && path.canonicalize().ok().as_deref() == Some(physical_root))
}

/// An old external-library row contains the original root argument followed by
/// a skill path. Only strip a prefix we can associate with this library. The
/// rest must pass the same physical containment check as a current record.
pub(super) fn resolve_external_record(
    record: &Path,
    requested: &Path,
    root: &Path,
) -> Option<PathBuf> {
    let selected = std::path::absolute(requested).ok()?;
    // An absolute record may use the explicitly selected library's alias
    // (for example a junction). Keep it usable when switching the runtime
    // root to its canonical path, without accepting unrelated aliases.
    if record.is_absolute() {
        let suffix = record.strip_prefix(&selected).ok()?;
        if selected == root || !suffix.components().all(|part| matches!(part, Component::Normal(_))) {
            return None;
        }
        let candidate = root.join(suffix);
        return is_strictly_inside(&candidate, root).then_some(candidate);
    }
    if record.has_root() || matches!(record.components().next(), Some(Component::Prefix(_))) {
        return None;
    }
    let cwd = std::env::current_dir().ok()?;
    let physical_root = root.canonicalize().ok()?;
    let mut resolved = None;
    for prefix in record
        .ancestors()
        .skip(1)
        .take_while(|p| !p.as_os_str().is_empty())
    {
        let suffix = record.strip_prefix(prefix).ok()?;
        if !suffix
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
        {
            continue;
        }
        let from_cwd = lexically_normalize(&cwd.join(prefix));
        // "./demo" has only one possible nonempty original root argument.
        let dot_root_leaf = prefix == Path::new(".") && suffix.components().count() == 1;
        let matches_root = dot_root_leaf || prefix == requested
            || (same_root_spelling(&from_cwd, root, &physical_root)
                && dunce::canonicalize(prefix).ok().as_deref() == Some(root))
            || matches_trailing_root(prefix, root, &physical_root)
            || (selected != root && matches_trailing_root(prefix, &selected, &physical_root));
        if matches_root {
            // Two possible root prefixes would name different skill folders.
            if resolved.is_some() {
                return None;
            }
            resolved = Some(root.join(suffix));
        }
    }
    resolved.filter(|candidate| is_strictly_inside(candidate, root))
}

// From a different working directory, a stored "my-skills/skill" still
// names the chosen root's own trailing "my-skills".
fn matches_trailing_root(prefix: &Path, root: &Path, physical_root: &Path) -> bool {
    let named = prefix.strip_prefix(".").unwrap_or(prefix);
    !named.as_os_str().is_empty()
        && named.components().all(|part| matches!(part, Component::Normal(_)))
        && root.ancestors().nth(named.components().count())
            .is_some_and(|base| same_root_spelling(&base.join(named), root, physical_root))
}

/// Derive a stable per-skills-root state directory under the user's default base.
///
/// CLI's `--skills-root` lets agents operate on an external skills checkout
/// (e.g. a freshly cloned `my-skills`) without touching the app's default repo.
/// The manager still needs a home for its DB, scenarios, cache, and logs — but
/// putting that state inside the external checkout would pollute the user's
/// repo, and putting it in the parent directory would silently litter wherever
/// the user happened to clone. Instead, namespace the state under
/// `<default-base>/external/<sanitized-name>-<short-hash>/`, keyed by the
/// canonical path of the skills root so repeat invocations reuse the same DB.
pub fn external_base_dir(skills_root: &Path) -> PathBuf {
    // canonicalize() requires the path to exist. For not-yet-cloned targets we
    // still want a stable namespace, so fall back to absolutizing + lexically
    // normalizing the path. Without this, `./my-skills`, `my-skills`, and
    // `a/../my-skills` would hash to different namespaces despite resolving
    // to the same location.
    let canonical = match skills_root.canonicalize() {
        Ok(p) => p,
        Err(_) => {
            let absolute = if skills_root.is_absolute() {
                skills_root.to_path_buf()
            } else {
                std::env::current_dir()
                    .map(|cwd| cwd.join(skills_root))
                    .unwrap_or_else(|_| skills_root.to_path_buf())
            };
            lexically_normalize(&absolute)
        }
    };
    external_state_dir(&default_base_dir().join("external"), &canonical)
}

fn external_state_dir(parent: &Path, canonical: &Path) -> PathBuf {
    let state = parent.join(external_namespace(canonical));
    #[cfg(windows)]
    {
        // The first invocation of older versions hashed an absent root without
        // the verbatim prefix. Reuse that database when it is the only one.
        let legacy = parent.join(external_namespace(dunce::simplified(canonical)));
        if !state.join(DB_FILE_NAME).is_file() && legacy.join(DB_FILE_NAME).is_file() {
            return legacy;
        }
    }
    state
}

fn external_namespace(canonical: &Path) -> String {
    let name = canonical
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("external");
    let mut hasher = Sha256::new();
    hasher.update(canonical.to_string_lossy().as_bytes());
    let digest = hasher.finalize();
    let short_hash: String = digest.iter().take(5).map(|b| format!("{:02x}", b)).collect();
    format!("{}-{}", sanitize_dir_name(name), short_hash)
}

/// Lexically normalize `.` and `..` segments without touching the filesystem.
/// `..` over a normal segment cancels it; `..` over a root or another `..`
/// is preserved (so we don't pretend to escape the filesystem root).
fn lexically_normalize(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out: Vec<Component> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => match out.last() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::RootDir) | Some(Component::Prefix(_)) => {
                    // can't go above root — drop the `..`
                }
                _ => out.push(comp),
            },
            other => out.push(other),
        }
    }
    out.iter().collect()
}

fn sanitize_dir_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '-'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "external".to_string()
    } else {
        cleaned
    }
}

pub fn scenarios_dir() -> PathBuf {
    base_dir().join("scenarios")
}

pub fn cache_dir() -> PathBuf {
    base_dir().join("cache")
}

pub fn logs_dir() -> PathBuf {
    base_dir().join("logs")
}

pub(crate) const DB_FILE_NAME: &str = "skills-manager.db";

pub fn db_path() -> PathBuf {
    base_dir().join(DB_FILE_NAME)
}

/// A CLI-selected external skills root has a separate state directory.
/// A standard library keeps its database beside the skills directory.
pub(super) fn backup_settings_path(skills: &Path) -> Option<PathBuf> {
    let external = SKILLS_DIR_OVERRIDE.get_or_init(|| Mutex::new(None)).lock().unwrap();
    if let Some(external) = external.as_deref() {
        return (external == skills).then(db_path);
    }
    if skills.file_name()? != "skills" {
        return None;
    }
    Some(skills.parent()?.join("skills-manager.db"))
}

pub fn set_base_dir_override(path: Option<String>) -> Result<PathBuf> {
    let mut config = load_config();

    // Resolve from the persisted config, never `base_dir()`: a runtime override
    // (CLI `--skills-root`) is not where the app's library lives. Changing the
    // path twice before a restart still migrates from where the data really is.
    let data_location = live_base_from(&config);

    let (next, persist_repo_path) = match path {
        Some(raw) => (normalize_path(&raw)?, true),
        None => (default_base_dir(), false),
    };

    config.repo_path = if persist_repo_path {
        Some(next.to_string_lossy().to_string())
    } else {
        None
    };
    // Refuse now a move the next launch would refuse anyway: the app would
    // keep using the old library, and the user would only see that the path
    // "didn't change" after restarting (#509, #541).
    if data_location.is_dir() && !paths_are_same_dir(&data_location, &next) {
        check_migration_target(&data_location, &next)?;
    }

    config.pending_migration_from = if next != data_location {
        Some(data_location.to_string_lossy().to_string())
    } else {
        None
    };
    save_config(&config)?;
    Ok(next)
}

/// Error prefixes the Settings page maps to localized messages.
pub const REPO_TARGET_INSIDE_LIBRARY: &str = "REPO_TARGET_INSIDE_LIBRARY";
pub const REPO_TARGET_NOT_EMPTY: &str = "REPO_TARGET_NOT_EMPTY";

/// The checks [`migrate_repo_if_needed`] makes before it moves the library,
/// run when the new path is saved. Leftovers the migration clears on its own
/// are accepted here, not removed. Passing does not promise the move will
/// succeed: the folder can still change before the next launch.
fn check_migration_target(source: &Path, target: &Path) -> Result<()> {
    if is_within(target, source) {
        anyhow::bail!("{REPO_TARGET_INSIDE_LIBRARY}: {}", target.display());
    }
    // Absent is fine: the migration creates it.
    if !target.exists() {
        return Ok(());
    }
    for entry in fs::read_dir(target)? {
        if !is_regenerable(&entry?.path(), target) {
            anyhow::bail!("{REPO_TARGET_NOT_EMPTY}: {}", target.display());
        }
    }
    Ok(())
}

fn directory_has_entries(path: &Path) -> Result<bool> {
    if !path.exists() {
        return Ok(false);
    }
    Ok(fs::read_dir(path)?.next().is_some())
}

fn copy_dir_recursive(source: &Path, target: &Path) -> Result<()> {
    for entry in WalkDir::new(source) {
        let entry = entry?;
        let relative = entry.path().strip_prefix(source)?;
        let destination = target.join(relative);
        if entry.file_type().is_symlink() {
            copy_symlink(entry.path(), &destination)?;
        } else if entry.file_type().is_dir() {
            fs::create_dir_all(&destination)?;
        } else {
            if let Some(parent) = destination.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(entry.path(), &destination).with_context(|| {
                format!(
                    "Failed to copy {} to {}",
                    entry.path().display(),
                    destination.display()
                )
            })?;
        }
    }
    Ok(())
}

/// Recreate a link as a link. Following it would turn a file link into a copy
/// and fail outright on a directory link, aborting a cross-volume move.
fn copy_symlink(source: &Path, destination: &Path) -> Result<()> {
    let link = fs::read_link(source)?;
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)?;
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(&link, destination)?;
    #[cfg(windows)]
    {
        if fs::metadata(source).map(|m| m.is_dir()).unwrap_or(false) {
            std::os::windows::fs::symlink_dir(&link, destination)?;
        } else {
            std::os::windows::fs::symlink_file(&link, destination)?;
        }
    }
    Ok(())
}

/// Files the app recreates on its own. A target holding nothing else is not a
/// library: it is what an earlier session or the CLI bridge left behind.
const REGENERABLE_ROOT_FILES: &[&str] = &[".skills-manager.lock", "git-askpass.sh"];
/// OS metadata, debris wherever it appears.
const OS_METADATA_FILES: &[&str] = &[".DS_Store", "Thumbs.db", "desktop.ini"];

/// Whether `path` can be dropped safely: a regenerable file, the CLI bridge's
/// files in the default home's `bin/` (republished at every launch, so they
/// must not block moving the library back home), or a directory holding only
/// such things. Links are never followed or counted as debris, and anything
/// that cannot be inspected is kept.
fn is_regenerable(path: &Path, target: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if meta.is_file() {
        let parent = path.parent();
        let in_bridge_dir = parent == Some(super::cli_bridge::bridge_dir().as_path());
        return OS_METADATA_FILES.contains(&name)
            || (parent == Some(target) && REGENERABLE_ROOT_FILES.contains(&name))
            || (in_bridge_dir && super::cli_bridge::is_bridge_file(name));
    }
    if !meta.is_dir() {
        return false;
    }
    let Ok(entries) = fs::read_dir(path) else {
        return false;
    };
    entries
        .into_iter()
        .all(|entry| entry.is_ok_and(|entry| is_regenerable(&entry.path(), target)))
}

/// Remove debris from a migration target so the move can proceed. All-or-
/// nothing: if anything in it is not known debris, nothing is touched.
fn clear_regenerable_target(target: &Path) -> Result<()> {
    let Ok(entries) = fs::read_dir(target) else {
        return Ok(());
    };
    let Ok(entries) = entries
        .map(|entry| entry.map(|e| e.path()))
        .collect::<std::io::Result<Vec<PathBuf>>>()
    else {
        return Ok(());
    };
    if !entries.iter().all(|path| is_regenerable(path, target)) {
        return Ok(());
    }
    for path in entries {
        if fs::symlink_metadata(&path)?.is_dir() {
            fs::remove_dir_all(&path)?;
        } else {
            fs::remove_file(&path)?;
        }
    }
    Ok(())
}

/// Whether `target` lies inside `source` once symlinks are resolved, not only
/// by spelling: `/tmp/alias/nested` is inside `/tmp/library` when `alias`
/// links to it. The target may not exist yet, so its nearest existing
/// ancestor is resolved and the rest joined back on.
fn is_within(target: &Path, source: &Path) -> bool {
    if target.starts_with(source) {
        return true;
    }
    let Ok(source) = fs::canonicalize(source) else {
        return false;
    };
    let mut existing = target;
    let mut rest = Vec::new();
    while fs::symlink_metadata(existing).is_err() {
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_os_string());
                existing = parent;
            }
            _ => return false,
        }
    }
    let Ok(mut resolved) = fs::canonicalize(existing) else {
        return false;
    };
    for name in rest.iter().rev() {
        resolved.push(name);
    }
    resolved.starts_with(&source)
}

/// Whether two paths resolve to the same directory. Falls back to a lexical
/// comparison when either side can't be canonicalized (e.g. the target does not
/// exist yet), so a purely cosmetic difference (case, `8.3` names, a symlink)
/// isn't mistaken for a real relocation.
fn paths_are_same_dir(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

/// Move by copying into the (empty) target, for when a rename can't (another
/// volume). On failure the partial copy is removed — everything in the target
/// is ours, and left behind it would block every retry as "not empty". On
/// success the old copy is kept but set aside: left in place it looks like the
/// live library and blocks ever moving back to that path.
fn move_by_copy(source: &Path, target: &Path) -> Result<()> {
    if let Err(err) = copy_dir_recursive(source, target) {
        if let Ok(entries) = fs::read_dir(target) {
            for entry in entries.flatten() {
                let path = entry.path();
                let _ = if entry.file_type().is_ok_and(|t| t.is_dir()) {
                    fs::remove_dir_all(&path)
                } else {
                    fs::remove_file(&path)
                };
            }
        }
        return Err(err);
    }
    let aside = source.with_file_name(format!(
        "{}.moved-{}",
        source.file_name().and_then(|n| n.to_str()).unwrap_or("library"),
        chrono::Local::now().format("%Y%m%d-%H%M%S")
    ));
    if let Err(err) = fs::rename(source, &aside) {
        record_startup_error(format!(
            "central repo: copied the library to {}, but cannot set the old copy at {} aside ({err})",
            target.display(),
            source.display()
        ));
    }
    Ok(())
}

/// What the caller should do after attempting a pending central-repo move.
enum MigrationOutcome {
    /// No move was pending, or it completed. Run against the configured base.
    Proceed,
    /// The move could not complete safely. The marker stays, so `base_dir()`
    /// keeps resolving to the intact source; the next launch retries.
    UseSource,
}

/// Try to satisfy a pending central-repository relocation.
///
/// This runs before the logger, the panic hook, and the window exist (see
/// `run()` in lib.rs), so it must never return an error that would panic the
/// process into a windowless death (#252). Every failure instead records a
/// startup warning + a deferred log line and falls back to the source, where
/// the user's data is known to be intact. It mutates `config` in place but
/// does NOT persist it — the caller saves once, which also keeps this unit
/// testable without touching the real config file.
fn migrate_repo_if_needed(config: &mut RepoPathConfig, current_base: &Path) -> MigrationOutcome {
    let Some(source_raw) = config.pending_migration_from.clone() else {
        return MigrationOutcome::Proceed;
    };
    let source = match normalize_path(&source_raw) {
        Ok(path) => path,
        Err(err) => {
            // The stored path is unusable, so the move can never proceed. Drop
            // the marker to stop retrying every launch and run against target.
            record_startup_error(format!(
                "central repo: pending migration source {source_raw:?} is invalid ({err}); dropping it"
            ));
            config.pending_migration_from = None;
            return MigrationOutcome::Proceed;
        }
    };

    // Nothing left to move: the source is gone (moved already, or the old
    // location was removed), or source and target are the same directory.
    // Compare canonically, not just lexically — on a case-insensitive volume
    // `D:\Skills` and `d:\skills` are one directory (likewise 8.3 vs long, or a
    // symlink), and a lexical mismatch would otherwise loop forever on
    // `migration_incomplete`, telling the user to empty their own library.
    if !source.exists() || paths_are_same_dir(&source, current_base) {
        // A source that is gone while the target exists is a move that
        // finished but was never recorded (crash or failed config save right
        // after the rename): its links and DB paths still need repointing.
        if !source.exists() && current_base.is_dir() {
            config.repoint_from = Some(source.to_string_lossy().to_string());
        }
        config.pending_migration_from = None;
        return MigrationOutcome::Proceed;
    }

    // A target nested inside the source can never be a valid destination.
    if is_within(current_base, &source) {
        record_startup_error(format!(
            "central repo: migration target {} is inside source {}; keeping data at the source",
            current_base.display(),
            source.display()
        ));
        push_startup_warning("migration_incomplete");
        return MigrationOutcome::UseSource;
    }

    // Only ever move into an absent/empty target — never blind-merge. A
    // non-empty target is either a real library we must not overwrite or debris
    // from a failed attempt we cannot tell apart; keeping the user on their
    // intact source is lossless, overwriting is not. A fresh target also means
    // the recursive copy only ever creates new files, so it can never hit the
    // read-only git pack files that overwriting bricked startup on (#252).
    if let Err(err) = clear_regenerable_target(current_base) {
        record_startup_error(format!(
            "central repo: cannot clear leftovers in migration target {} ({err})",
            current_base.display()
        ));
    }
    let target_empty = match directory_has_entries(current_base) {
        Ok(has_entries) => !has_entries,
        Err(err) => {
            record_startup_error(format!(
                "central repo: cannot inspect migration target {} ({err}); keeping data at source {}",
                current_base.display(),
                source.display()
            ));
            push_startup_warning("migration_incomplete");
            return MigrationOutcome::UseSource;
        }
    };
    if !target_empty {
        record_startup_error(format!(
            "central repo: migration target {} is not empty; keeping data at source {}",
            current_base.display(),
            source.display()
        ));
        push_startup_warning("migration_incomplete");
        return MigrationOutcome::UseSource;
    }

    if let Some(parent) = current_base.parent() {
        if let Err(err) = fs::create_dir_all(parent) {
            record_startup_error(format!(
                "central repo: cannot create migration target parent {} ({err}); keeping data at source {}",
                parent.display(),
                source.display()
            ));
            push_startup_warning("migration_incomplete");
            return MigrationOutcome::UseSource;
        }
    }

    // Same volume: an atomic rename moves the whole tree cheaply. Cross volume
    // (or a rename the OS refuses): copy into the empty target. Because the
    // target is empty, no existing file is ever overwritten.
    if fs::rename(&source, current_base).is_err() {
        if let Err(err) = move_by_copy(&source, current_base) {
            record_startup_error(format!(
                "central repo: migration copy from {} to {} failed ({err:#}); keeping data at source",
                source.display(),
                current_base.display()
            ));
            push_startup_warning("migration_incomplete");
            return MigrationOutcome::UseSource;
        }
    }

    config.pending_migration_from = None;
    config.repoint_from = Some(source.to_string_lossy().to_string());
    MigrationOutcome::Proceed
}

/// Every process using the app's library holds this lease shared for its
/// whole life; moving the library takes it exclusively. So a move happens only
/// while nothing else has the library open (a running app, an agent's CLI call,
/// a second launch), and whoever starts mid-move waits for it to finish. The
/// file lives next to the config, which never moves with the library.
static LIBRARY_LEASE: OnceLock<Mutex<Option<fs::File>>> = OnceLock::new();

fn lease_slot() -> std::sync::MutexGuard<'static, Option<fs::File>> {
    LIBRARY_LEASE
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// Take the lease for the rest of this process. Returns whether it is held
/// exclusively — only then may this process move the library. Without a lock
/// file (unwritable config dir) nobody moves anything, which is safe.
fn take_library_lease(try_exclusive: bool) -> bool {
    use fs2::FileExt;
    let mut slot = lease_slot();
    if slot.is_some() {
        return false;
    }
    let path = config_file_path().with_file_name("library.lock");
    let file = path
        .parent()
        .and_then(|parent| fs::create_dir_all(parent).ok())
        .and_then(|_| {
            fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&path)
                .ok()
        });
    let Some(file) = file else {
        return false;
    };
    // Fully qualified: newer std `File` has inherent lock methods of the same
    // names; keep every call on one implementation.
    let exclusive = try_exclusive && FileExt::try_lock_exclusive(&file).is_ok();
    if !exclusive {
        // Blocks only while another process is moving the library.
        let _ = FileExt::lock_shared(&file);
    }
    *slot = Some(file);
    exclusive
}

/// After a move, go back to sharing the library with other processes.
fn downgrade_library_lease() {
    use fs2::FileExt;
    if let Some(file) = lease_slot().as_ref() {
        let _ = FileExt::unlock(file);
        let _ = FileExt::lock_shared(file);
    }
}

/// Take the pre-move location recorded by a completed move, if links and DB
/// paths pointing there still need rewriting. Call [`clear_repoint_from`] once
/// that is done, so a crash in between retries at the next launch.
pub fn take_repoint_from() -> Option<(PathBuf, PathBuf)> {
    if base_dir_override_active() {
        return None;
    }
    let config = load_config();
    let from = normalize_path(config.repoint_from.as_deref()?).ok()?;
    Some((from, base_dir()))
}

pub fn clear_repoint_from() -> Result<()> {
    let mut config = load_config();
    if config.repoint_from.take().is_some() {
        save_config(&config)?;
    }
    Ok(())
}

/// `allow_migration`: whether this process may carry out a pending move. Only
/// the app at startup and an explicit CLI `repo set-path` do; everything else
/// keeps running against the library where it is.
pub fn ensure_central_repo(allow_migration: bool) -> Result<()> {
    // A config file that exists but cannot be used means the app is about to
    // run against the default location even though the user configured (and
    // populated) another one. Never let that pass silently — it presents as
    // "the library was rebuilt empty, all skills lost" (#228 review).
    let mut config = match load_config_state() {
        ConfigState::Valid(config) => {
            if let Some(raw) = config.repo_path.as_deref() {
                if let Err(err) = normalize_path(raw) {
                    log::error!(
                        "central repo: configured repo_path {raw:?} is invalid ({err}); \
                         falling back to the default location"
                    );
                    push_startup_warning("repo_path_invalid");
                }
            }
            config
        }
        ConfigState::Missing => RepoPathConfig::default(),
        ConfigState::Invalid(detail) => {
            log::error!(
                "central repo: config is unreadable ({detail}); \
                 falling back to the default location"
            );
            push_startup_warning("config_unreadable");
            RepoPathConfig::default()
        }
    };

    // Only auto-migrate the app's own config-driven base. When a runtime base
    // override is active (CLI `--skills-root` / `--path`), the pending marker in
    // the shared config belongs to a different library and must not be applied
    // to — or override — the explicitly chosen root. The app's own startup never
    // sets an override before this point, so the #252 path is unaffected.
    // A `--skills-root` run keeps its state under the default home too, so it
    // shares the lease; it just never moves the app's library.
    let override_active = base_dir_override_active();
    let may_move = take_library_lease(
        allow_migration && !override_active && config.pending_migration_from.is_some(),
    );
    if may_move {
        // Re-read: another process may have finished a move while we waited.
        config = load_config();
        let pending_before = config.pending_migration_from.clone();
        let target = requested_base_from(&config);
        let _ = migrate_repo_if_needed(&mut config, &target);
        if config.pending_migration_from != pending_before {
            if let Err(err) = save_config(&config) {
                record_startup_error(format!(
                    "central repo: failed to persist migration state ({err}); it may retry next launch"
                ));
            }
        }
        downgrade_library_lease();
    }
    // Re-resolve: a completed move changed the base.
    let current_base = base_dir();

    // Legacy `.agent-skills` migration must run before create_dir_all below:
    // it renames entries into `current_base` and skips ones that already
    // exist, so pre-created empty dirs would silently swallow it (the old
    // ordering made this branch dead code). Whichever opens the home library
    // first takes it, the app or an ordinary CLI command; a `--skills-root`
    // checkout never does. A move refused part way (another program holding
    // a folder open) leaves the pending marker, and the next start finishes
    // the move into the folders this one created. The database moves first
    // and as one, under a lock any other opener waits on, or the opening
    // fails; the store's opening then rewrites the paths that name the old
    // library, each once what it names has moved in (sm-2eo.7).
    if let Some(old_path) = legacy_library(&current_base) {
        let pending = is_taken(&current_base.join(LEGACY_ADOPTION_PENDING));
        let unfinished = !current_base.join("skills").exists() || pending;
        // A record is followed even with the old library away: its database
        // may be part moved, and then nothing opens (sm-2eo.7 R6).
        if (old_path.exists() && unfinished) || pending {
            adopt_legacy_library(&old_path, &current_base)?;
        }
    }

    let dirs = [skills_dir(), scenarios_dir(), cache_dir(), logs_dir()];
    for d in &dirs {
        fs::create_dir_all(d)?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── migrate_repo_if_needed (#252) ──

    fn config_migrating(source: &Path, target: &Path) -> RepoPathConfig {
        RepoPathConfig {
            repo_path: Some(target.to_string_lossy().to_string()),
            pending_migration_from: Some(source.to_string_lossy().to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn migration_into_empty_target_moves_and_clears_marker() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap(); // exists but empty
        fs::create_dir_all(src.path().join("skills")).unwrap();
        fs::write(src.path().join("skills/s.md"), b"skill").unwrap();

        let mut config = config_migrating(src.path(), dst.path());
        let outcome = migrate_repo_if_needed(&mut config, dst.path());

        assert!(matches!(outcome, MigrationOutcome::Proceed));
        assert_eq!(config.pending_migration_from, None);
        assert_eq!(fs::read(dst.path().join("skills/s.md")).unwrap(), b"skill");
    }

    #[test]
    fn live_base_is_the_move_source_until_the_move_happens() {
        // Saving a new path must not switch the running session: everything
        // it wrote would land in the target and block the move at the next
        // launch (#449 #469 #393).
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        let config = config_migrating(src.path(), &dst.path().join("lib"));
        assert_eq!(
            live_base_from(&config),
            normalize_path(&src.path().to_string_lossy()).unwrap()
        );
        assert_eq!(
            requested_base_from(&config),
            normalize_path(&dst.path().join("lib").to_string_lossy()).unwrap()
        );

        // Once the source is gone (moved), the requested location is live.
        let moved = config_migrating(&src.path().join("gone"), &dst.path().join("lib"));
        assert_eq!(live_base_from(&moved), requested_base_from(&moved));
    }

    #[test]
    fn migration_clears_regenerable_leftovers_and_records_repoint() {
        // What an earlier session and the CLI bridge leave in a target: a
        // lock file, empty skeleton dirs, OS metadata, the bridge's `bin/`.
        let _guard = test_base_dir_lock();
        let src = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        set_test_home_dir_override(Some(home.path().to_path_buf()));
        let dst = home_base_dir(); // moving back to the default home
        fs::write(src.path().join("a.txt"), b"src").unwrap();
        fs::create_dir_all(&dst).unwrap();
        fs::write(dst.join(".skills-manager.lock"), b"pid=1").unwrap();
        fs::write(dst.join(".DS_Store"), b"").unwrap();
        fs::create_dir_all(dst.join("skills")).unwrap();
        fs::create_dir_all(dst.join("cache/repos")).unwrap();
        let bridge = super::super::cli_bridge::bridge_path();
        fs::create_dir_all(bridge.parent().unwrap()).unwrap();
        fs::write(&bridge, b"bin").unwrap();
        fs::write(bridge.with_file_name(".version"), b"1.0").unwrap();

        let mut config = config_migrating(src.path(), &dst);
        let outcome = migrate_repo_if_needed(&mut config, &dst);
        set_test_home_dir_override(None);

        assert!(matches!(outcome, MigrationOutcome::Proceed));
        assert_eq!(config.pending_migration_from, None);
        assert!(config.repoint_from.is_some());
        assert_eq!(fs::read(dst.join("a.txt")).unwrap(), b"src");
    }

    /// Saving a new path and moving the library at the next launch must agree
    /// on every target. Otherwise the user is told "saved" for a path that
    /// will never take effect (#509, #541), or refused one that would have.
    #[test]
    fn the_save_time_check_agrees_with_the_startup_migration() {
        fn verdicts(make_target: impl Fn(&Path, &Path) -> PathBuf) -> (Result<()>, bool) {
            let src = tempfile::tempdir().unwrap();
            let dst = tempfile::tempdir().unwrap();
            fs::write(src.path().join("a.txt"), b"src").unwrap();
            let target = make_target(src.path(), dst.path());
            let saved = check_migration_target(src.path(), &target);
            let mut config = config_migrating(src.path(), &target);
            let moved = matches!(
                migrate_repo_if_needed(&mut config, &target),
                MigrationOutcome::Proceed
            );
            (saved, moved)
        }

        let (saved, moved) = verdicts(|_, dst| dst.join("lib"));
        assert!(saved.is_ok() && moved, "an absent target is fine");

        let (saved, moved) = verdicts(|_, dst| {
            let target = dst.join("lib");
            fs::create_dir_all(&target).unwrap();
            fs::write(target.join(".DS_Store"), b"").unwrap();
            target
        });
        assert!(
            saved.is_ok() && moved,
            "OS debris alone does not block the move"
        );

        let (saved, moved) = verdicts(|_, dst| {
            let target = dst.join("lib");
            fs::create_dir_all(&target).unwrap();
            fs::write(target.join("notes.txt"), b"mine").unwrap();
            target
        });
        assert!(!moved, "fixture: the migration refuses a non-empty target");
        assert!(
            saved
                .unwrap_err()
                .to_string()
                .starts_with(REPO_TARGET_NOT_EMPTY),
            "saving must refuse it too"
        );

        #[cfg(unix)]
        {
            let (saved, moved) = verdicts(|src, dst| {
                let alias = dst.join("alias");
                std::os::unix::fs::symlink(src, &alias).unwrap();
                alias.join("nested")
            });
            assert!(!moved, "a target reached through a link into the library");
            assert!(
                saved
                    .unwrap_err()
                    .to_string()
                    .starts_with(REPO_TARGET_INSIDE_LIBRARY),
                "saving must refuse it too"
            );
        }

        let (saved, moved) = verdicts(|src, _| src.join("nested"));
        assert!(
            !moved,
            "fixture: the migration refuses a target inside the library"
        );
        assert!(
            saved
                .unwrap_err()
                .to_string()
                .starts_with(REPO_TARGET_INSIDE_LIBRARY),
            "saving must refuse it too"
        );
    }

    /// Through the real save entry point: a refused path is reported and the
    /// config stays as it was; an accepted one is recorded for the next launch.
    #[test]
    fn saving_a_path_the_migration_would_refuse_leaves_the_config_alone() {
        let _guard = test_base_dir_lock();
        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("repo-config.json");
        set_test_config_path_override(Some(config_path.clone()));
        let library = tmp.path().join("library");
        fs::create_dir_all(&library).unwrap();
        fs::write(library.join("a.txt"), b"src").unwrap();
        save_config(&RepoPathConfig {
            repo_path: Some(library.to_string_lossy().to_string()),
            ..Default::default()
        })
        .unwrap();
        let before = fs::read(&config_path).unwrap();

        let busy = tmp.path().join("busy");
        fs::create_dir_all(&busy).unwrap();
        fs::write(busy.join("notes.txt"), b"mine").unwrap();
        let refused = set_base_dir_override(Some(busy.to_string_lossy().to_string()));
        let after_refusal = fs::read(&config_path).unwrap();

        let fresh = tmp.path().join("fresh");
        let accepted = set_base_dir_override(Some(fresh.to_string_lossy().to_string()));
        let config = load_config();
        set_test_config_path_override(None);

        assert!(refused
            .unwrap_err()
            .to_string()
            .starts_with(REPO_TARGET_NOT_EMPTY));
        assert_eq!(
            after_refusal, before,
            "a refused save must not touch the config"
        );
        assert!(accepted.is_ok());
        assert_eq!(
            config.pending_migration_from.as_deref(),
            Some(library.to_string_lossy().as_ref())
        );
    }

    #[test]
    fn app_file_names_count_as_debris_only_at_the_target_root() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        fs::write(src.path().join("a.txt"), b"src").unwrap();
        fs::create_dir_all(dst.path().join("tools")).unwrap();
        fs::write(dst.path().join("tools/git-askpass.sh"), b"mine").unwrap();

        let mut config = config_migrating(src.path(), dst.path());
        let outcome = migrate_repo_if_needed(&mut config, dst.path());

        assert!(matches!(outcome, MigrationOutcome::UseSource));
        assert!(dst.path().join("tools/git-askpass.sh").exists());
    }

    #[test]
    fn move_by_copy_sets_the_old_copy_aside() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("lib");
        let dst = tmp.path().join("new");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("a.txt"), b"src").unwrap();

        move_by_copy(&src, &dst).unwrap();

        assert_eq!(fs::read(dst.join("a.txt")).unwrap(), b"src");
        assert!(!src.exists(), "the path is free to move back to");
        let aside: Vec<_> = fs::read_dir(tmp.path())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("lib.moved-"))
            .collect();
        assert_eq!(aside.len(), 1, "the old copy is kept");
    }

    #[test]
    #[cfg(unix)]
    fn move_by_copy_failure_leaves_the_target_empty() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("lib");
        let dst = tmp.path().join("new");
        fs::create_dir_all(src.join("a")).unwrap();
        fs::write(src.join("a/ok.txt"), b"x").unwrap();
        fs::write(src.join("z-unreadable"), b"x").unwrap();
        fs::set_permissions(src.join("z-unreadable"), fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read(src.join("z-unreadable")).is_ok() {
            return; // running as root: can't provoke the failure
        }

        assert!(move_by_copy(&src, &dst).is_err());

        assert!(!directory_has_entries(&dst).unwrap(), "retry must see an empty target");
        assert!(src.join("a/ok.txt").exists(), "source untouched");
        fs::set_permissions(src.join("z-unreadable"), fs::Permissions::from_mode(0o644)).unwrap();
    }

    #[test]
    fn a_bin_dir_outside_the_default_home_is_not_debris() {
        // Only the default home's `bin/` holds the bridge; elsewhere a file
        // with the bridge's name is the user's.
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        fs::write(src.path().join("a.txt"), b"src").unwrap();
        fs::create_dir_all(dst.path().join("bin")).unwrap();
        fs::write(dst.path().join("bin/skills-manager-cli"), b"mine").unwrap();

        let mut config = config_migrating(src.path(), dst.path());
        let outcome = migrate_repo_if_needed(&mut config, dst.path());

        assert!(matches!(outcome, MigrationOutcome::UseSource));
        assert!(dst.path().join("bin/skills-manager-cli").exists());
    }

    #[test]
    fn a_move_that_finished_unrecorded_still_repoints() {
        // Crash (or failed config save) right after the rename: the source is
        // gone, the target holds the library, the marker is still pending.
        let dst = tempfile::tempdir().unwrap();
        let gone = dst.path().join("moved-away");
        let mut config = config_migrating(&gone, dst.path());

        let outcome = migrate_repo_if_needed(&mut config, dst.path());

        assert!(matches!(outcome, MigrationOutcome::Proceed));
        assert_eq!(config.pending_migration_from, None);
        assert_eq!(config.repoint_from.as_deref(), Some(gone.to_string_lossy().as_ref()));
    }

    #[test]
    fn migration_leaves_a_target_with_real_content_untouched() {
        // One real file among the leftovers: nothing is removed.
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        fs::write(src.path().join("a.txt"), b"src").unwrap();
        fs::write(dst.path().join(".skills-manager.lock"), b"").unwrap();
        fs::create_dir_all(dst.path().join("skills/mine")).unwrap();
        fs::write(dst.path().join("skills/mine/SKILL.md"), b"x").unwrap();

        let mut config = config_migrating(src.path(), dst.path());
        let outcome = migrate_repo_if_needed(&mut config, dst.path());

        assert!(matches!(outcome, MigrationOutcome::UseSource));
        assert!(dst.path().join(".skills-manager.lock").exists());
        assert!(dst.path().join("skills/mine/SKILL.md").exists());
        assert_eq!(config.repoint_from, None);
    }

    #[test]
    #[cfg(unix)]
    fn migration_does_not_follow_a_link_disguised_as_a_skeleton_dir() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::write(src.path().join("a.txt"), b"src").unwrap();
        std::os::unix::fs::symlink(outside.path(), dst.path().join("skills")).unwrap();

        let mut config = config_migrating(src.path(), dst.path());
        let outcome = migrate_repo_if_needed(&mut config, dst.path());

        assert!(matches!(outcome, MigrationOutcome::UseSource));
        assert!(outside.path().exists());
    }

    #[test]
    #[cfg(unix)]
    fn copy_dir_recursive_keeps_links_as_links() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        fs::create_dir_all(src.path().join("real")).unwrap();
        fs::write(src.path().join("real/f"), b"x").unwrap();
        std::os::unix::fs::symlink("real", src.path().join("dir-link")).unwrap();
        std::os::unix::fs::symlink("real/f", src.path().join("file-link")).unwrap();

        copy_dir_recursive(src.path(), &dst.path().join("out")).unwrap();

        let out = dst.path().join("out");
        assert_eq!(fs::read_link(out.join("dir-link")).unwrap(), Path::new("real"));
        assert_eq!(fs::read_link(out.join("file-link")).unwrap(), Path::new("real/f"));
    }

    #[test]
    fn migration_into_nonempty_target_keeps_source_and_marker() {
        // The whole point of #252's safety: never blind-merge over a
        // non-empty target (real data or failed-attempt debris we can't tell
        // apart). Fall back to the intact source and keep retrying.
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        fs::write(src.path().join("a.txt"), b"src").unwrap();
        fs::write(dst.path().join("existing.txt"), b"dst-data").unwrap();

        let mut config = config_migrating(src.path(), dst.path());
        let outcome = migrate_repo_if_needed(&mut config, dst.path());

        assert!(matches!(outcome, MigrationOutcome::UseSource));
        assert_eq!(
            live_base_from(&config),
            normalize_path(&src.path().to_string_lossy()).unwrap()
        );
        assert!(config.pending_migration_from.is_some(), "marker kept for retry");
        assert_eq!(fs::read(dst.path().join("existing.txt")).unwrap(), b"dst-data");
        assert_eq!(fs::read(src.path().join("a.txt")).unwrap(), b"src");
    }

    #[test]
    #[cfg(unix)]
    fn migration_same_dir_via_symlink_clears_marker() {
        // A cosmetic path difference that resolves to the same directory (here
        // a symlink; on Windows, case / 8.3 names) must not be mistaken for a
        // real relocation — otherwise it loops forever on `migration_incomplete`
        // telling the user to empty their own library.
        let real = tempfile::tempdir().unwrap();
        fs::create_dir_all(real.path().join("skills")).unwrap();
        let link_parent = tempfile::tempdir().unwrap();
        let link = link_parent.path().join("aliased");
        std::os::unix::fs::symlink(real.path(), &link).unwrap();

        let mut config = config_migrating(real.path(), &link);
        let outcome = migrate_repo_if_needed(&mut config, &link);

        assert!(matches!(outcome, MigrationOutcome::Proceed));
        assert_eq!(config.pending_migration_from, None, "same-dir move clears marker");
        // The real library is untouched.
        assert!(real.path().join("skills").exists());
    }

    #[test]
    fn migration_with_missing_source_clears_marker() {
        let dst = tempfile::tempdir().unwrap();
        let missing = dst.path().join("does-not-exist");
        let mut config = config_migrating(&missing, dst.path());

        let outcome = migrate_repo_if_needed(&mut config, dst.path());
        assert!(matches!(outcome, MigrationOutcome::Proceed));
        assert_eq!(config.pending_migration_from, None);
    }

    #[test]
    fn no_pending_migration_is_a_noop() {
        let dst = tempfile::tempdir().unwrap();
        let mut config = RepoPathConfig {
            repo_path: Some(dst.path().to_string_lossy().to_string()),
            pending_migration_from: None,
            ..Default::default()
        };
        let outcome = migrate_repo_if_needed(&mut config, dst.path());
        assert!(matches!(outcome, MigrationOutcome::Proceed));
        assert_eq!(config.pending_migration_from, None);
    }

    #[test]
    fn copy_dir_recursive_copies_read_only_source_files() {
        // git pack files (.idx/.pack/.rev) are read-only. Copying them into a
        // fresh target must succeed — the #252 brick only happened when
        // OVERWRITING an existing read-only file, which migration now avoids by
        // only ever moving into an empty target.
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        let pack = src.path().join("pack.idx");
        fs::write(&pack, b"packdata").unwrap();
        let mut perms = fs::metadata(&pack).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&pack, perms).unwrap();

        let target = dst.path().join("out");
        copy_dir_recursive(src.path(), &target).unwrap();
        assert_eq!(fs::read(target.join("pack.idx")).unwrap(), b"packdata");
    }

    // ── load_config_state_from ──

    #[test]
    fn config_state_missing_file_is_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let state = load_config_state_from(&tmp.path().join("repo-config.json"));
        assert!(matches!(state, ConfigState::Missing));
    }

    #[test]
    fn config_state_valid_json_is_valid() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("repo-config.json");
        fs::write(&path, r#"{ "repo_path": "/tmp/lib", "pending_migration_from": null }"#)
            .unwrap();
        match load_config_state_from(&path) {
            ConfigState::Valid(config) => {
                assert_eq!(config.repo_path.as_deref(), Some("/tmp/lib"));
            }
            other => panic!("expected Valid, got {other:?}"),
        }
    }

    #[test]
    fn config_state_corrupt_json_is_invalid_not_fresh_install() {
        // A corrupt config must never be treated like a missing one — that is
        // the "library rebuilt empty, all skills lost" failure mode (#228).
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("repo-config.json");
        fs::write(&path, "{ not json").unwrap();
        let state = load_config_state_from(&path);
        assert!(matches!(state, ConfigState::Invalid(_)), "{state:?}");
    }

    #[test]
    fn legacy_external_record_requires_a_verified_root_and_contained_suffix() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("my-skills");
        fs::create_dir(&root).unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let resolve = |old: &str| resolve_external_record(Path::new(old), &root, &root);
        assert_eq!(
            resolve("my-skills/nested/demo"),
            Some(root.join("nested/demo"))
        );
        assert_eq!(resolve("./my-skills/demo"), Some(root.join("demo")));
        assert_eq!(resolve("./demo"), Some(root.join("demo")));
        assert_eq!(resolve("foreign/demo"), None);
        assert_eq!(resolve("my-skills/../other/demo"), None);
        assert_eq!(resolve("my-skills"), None);
        #[cfg(windows)]
        {
            assert_eq!(resolve("MY-SKILLS/demo"), Some(root.join("demo")));
            let outside = tmp.path().join("other");
            fs::create_dir(&outside).unwrap();
            junction::create(outside, root.join("link")).unwrap();
            assert_eq!(resolve("my-skills/link"), None);
            assert_eq!(resolve("my-skills/link/new"), None);
            let alias = tmp.path().join("alias");
            junction::create(&root, &alias).unwrap();
            let recorded = alias.join("demo");
            assert_eq!(resolve_external_record(&recorded, &alias, &root), Some(root.join("demo")));
            assert_eq!(resolve_external_record(&recorded, &root, &root), None);
            assert_eq!(resolve_external_record(Path::new("alias/demo"), &alias, &root), Some(root.join("demo")));
        }
    }

    #[cfg(windows)]
    #[test]
    fn legacy_external_namespace_from_before_root_creation_keeps_its_database() {
        let tmp = tempfile::tempdir().unwrap();
        let parent = tmp.path().join("external");
        let root = tmp.path().join("skills");
        fs::create_dir(&root).unwrap();
        let canonical = root.canonicalize().unwrap();
        let current = parent.join(external_namespace(&canonical));
        let legacy = parent.join(external_namespace(dunce::simplified(&canonical)));
        assert_ne!(current, legacy);
        assert_eq!(external_state_dir(&parent, &canonical), current);
        fs::create_dir_all(&legacy).unwrap();
        fs::write(legacy.join(DB_FILE_NAME), []).unwrap();
        assert_eq!(external_state_dir(&parent, &canonical), legacy);
        fs::create_dir_all(&current).unwrap();
        fs::write(current.join(DB_FILE_NAME), []).unwrap();
        assert_eq!(external_state_dir(&parent, &canonical), current);
    }

    #[test]
    fn external_base_dir_lives_under_default_base_external() {
        let dir = external_base_dir(Path::new("/tmp/some/my-skills"));
        let prefix = default_base_dir().join("external");
        assert!(
            dir.starts_with(&prefix),
            "expected {} to start with {}",
            dir.display(),
            prefix.display()
        );
    }

    #[test]
    fn external_base_dir_is_stable_for_same_path() {
        let a = external_base_dir(Path::new("/tmp/some/my-skills"));
        let b = external_base_dir(Path::new("/tmp/some/my-skills"));
        assert_eq!(a, b);
    }

    #[test]
    fn external_base_dir_differs_for_different_paths() {
        let a = external_base_dir(Path::new("/tmp/one/my-skills"));
        let b = external_base_dir(Path::new("/tmp/two/my-skills"));
        assert_ne!(a, b);
    }

    #[test]
    fn external_base_dir_does_not_pollute_skills_root_or_its_parent() {
        let skills_root = Path::new("/tmp/external-test/my-skills");
        let dir = external_base_dir(skills_root);
        assert!(!dir.starts_with(skills_root));
        assert!(!dir.starts_with(skills_root.parent().unwrap()));
    }

    #[test]
    fn sanitize_dir_name_replaces_unsafe_characters() {
        assert_eq!(sanitize_dir_name("my skills"), "my-skills");
        assert_eq!(sanitize_dir_name("a/b\\c:d"), "a-b-c-d");
        assert_eq!(sanitize_dir_name(""), "external");
    }

    #[test]
    fn external_base_dir_relative_path_is_stable_against_absolute_form() {
        // For a not-yet-existing target, a relative path should namespace the
        // same as its cwd-absolutized form. We simulate by passing both forms
        // and asserting they match.
        let cwd = std::env::current_dir().unwrap();
        let rel = Path::new("nonexistent-skills-target-xyz");
        let abs = cwd.join(rel);
        assert_eq!(external_base_dir(rel), external_base_dir(&abs));
    }

    #[test]
    fn external_base_dir_normalizes_redundant_segments() {
        // `./x`, `x`, and `a/../x` should all hash to the same namespace when
        // none of them exist on disk.
        let plain = external_base_dir(Path::new("nonexistent-norm-target"));
        let dot = external_base_dir(Path::new("./nonexistent-norm-target"));
        let parent = external_base_dir(Path::new("a/../nonexistent-norm-target"));
        assert_eq!(plain, dot);
        assert_eq!(plain, parent);
    }

    #[test]
    fn lexically_normalize_handles_basic_cases() {
        assert_eq!(
            lexically_normalize(Path::new("/a/./b/../c")),
            PathBuf::from("/a/c")
        );
        assert_eq!(
            lexically_normalize(Path::new("./a/b")),
            PathBuf::from("a/b")
        );
        assert_eq!(lexically_normalize(Path::new("/..")), PathBuf::from("/"));
    }

    #[test]
    fn a_listed_folder_vouches_for_itself_alone_and_a_unit_for_what_it_holds() {
        assert!(vouches_for("skills/", "skills"));
        assert!(!vouches_for("skills/", "skills/foo"));
        assert!(vouches_for("skills/foo/sub", "skills/foo/sub/file"));
        assert!(!vouches_for("skills/foo", "skills/foobar"));
        assert_eq!(vouches_for("Skills/Foo/", "skills/foo"), cfg!(windows));
    }

    /// A scratch directory only this test uses: the test lock held, and the
    /// base, home and config paths all inside it until it is dropped, so
    /// nothing reaches the live library.
    struct Scratch {
        tmp: tempfile::TempDir,
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl Scratch {
        fn new() -> Self {
            let lock = test_base_dir_lock();
            let tmp = tempfile::tempdir().unwrap();
            set_test_base_dir_override(Some(tmp.path().join("base")));
            set_test_home_dir_override(Some(tmp.path().join("home")));
            set_test_config_path_override(Some(tmp.path().join("config.json")));
            Self { tmp, _lock: lock }
        }

        fn path(&self) -> &Path {
            self.tmp.path()
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            set_test_base_dir_override(None);
            set_test_home_dir_override(None);
            set_test_config_path_override(None);
        }
    }

    #[test]
    fn what_is_here_is_never_the_old_librarys_even_through_a_link_in_its_place() {
        let tmp = Scratch::new();
        let (from, to) = (tmp.path().join("old"), tmp.path().join("library"));
        fs::create_dir_all(to.join("skills/foo")).unwrap();
        #[cfg(windows)]
        junction::create(&to, &from).unwrap();
        #[cfg(not(windows))]
        std::os::unix::fs::symlink(&to, &from).unwrap();

        assert_eq!(relative_below_old(&to.join("skills/foo"), &from, &to), None);
        assert_eq!(
            relative_below_old(&from.join("skills/foo"), &from, &to),
            Some(Path::new("skills").join("foo"))
        );
        assert_eq!(relative_below_old(Path::new("skills/foo"), &from, &to), None);
    }

    #[test]
    fn a_survey_digests_each_folder_at_any_depth_wherever_it_is() {
        let tmp = Scratch::new();
        let deep = format!("foo/{}data.txt", "d/".repeat(40));
        let file = tmp.path().join("old").join(&deep);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "kept").unwrap();

        let survey = survey_entry(&tmp.path().join("old/foo"), "skills/foo").unwrap();
        assert!(survey.paths.contains(&format!("skills/{deep}")));
        assert_eq!(survey.digests["skills/foo"], survey.digest);
        let moved = tmp.path().join("library/foo");
        fs::create_dir_all(moved.parent().unwrap()).unwrap();
        fs::rename(tmp.path().join("old/foo"), &moved).unwrap();
        assert_eq!(entry_digest(&moved).unwrap(), survey.digest);
        assert_eq!(entry_digest(&moved.join("d")).unwrap(), survey.digests["skills/foo/d"]);
        fs::write(moved.join("d/added.txt"), "made later").unwrap();
        assert_ne!(entry_digest(&moved).unwrap(), survey.digest);
    }

    #[test]
    fn review12_second_interruption_keeps_the_verified_rename_intent() {
        let scratch = Scratch::new();
        let old = scratch.path().join("old");
        let library = scratch.path().join("library");
        fs::create_dir_all(&old).unwrap();
        fs::create_dir_all(&library).unwrap();
        let source = old.join("drafts");
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("notes.txt"), "original").unwrap();
        let survey = survey_entry(&source, "drafts").unwrap();
        let mut receipt = LegacyAdoption::begun();
        receipt.legacy_root = old.display().to_string();
        receipt.db_handoff_complete = true;
        receipt.key_handoff_complete = true;
        receipt.in_flight_move = Some(InFlightMove {
            rel: "drafts".into(), paths: survey.paths, digests: survey.digests,
            digest: survey.digest, streamed: false,
        });
        receipt.save(&library).unwrap();

        // The next startup sees the genuine source. It stops after settling it,
        // before adopt_legacy_entries has tried the rename again.
        let mut retry = LegacyAdoption::read(&library).unwrap().unwrap();
        retry.settle_in_flight_move(&old, &library).unwrap();
        drop(retry);
        fs::rename(&source, scratch.path().join("saved-drafts")).unwrap();
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("notes.txt"), "replacement").unwrap();

        adopt_legacy_library(&old, &library).unwrap();
        assert!(source.join("notes.txt").is_file(),
            "a second interruption allowed the replacement to inherit the first move");
    }

    #[test]
    fn review13_replan_keeps_verified_family_across_second_stop() {
        let scratch = Scratch::new();
        let old = scratch.path().join("old");
        let library = scratch.path().join("library");
        fs::create_dir_all(&old).unwrap();
        fs::create_dir_all(&library).unwrap();
        let db = old.join(DB_FILE_NAME);
        fs::write(&db, b"original checkpoint bytes").unwrap();
        let mut receipt = LegacyAdoption::begun();
        assert!(plan_database_handoff(&old, &library, &mut receipt).unwrap());
        assert!(receipt.expected_db_digests.contains_key(DB_FILE_NAME));

        // Simulate a stop after the retry accepts the family at the source.
        receipt.begin_again_if_reunited(&old, &library).unwrap();
        drop(receipt);
        fs::rename(&db, scratch.path().join("saved-checkpoint")).unwrap();
        fs::write(&db, b"replacement checkpoint bytes").unwrap();
        let mut retry = LegacyAdoption::read(&library).unwrap().unwrap();
        let result = adopt_legacy_database(&old, &library, &mut retry);
        assert!(result.is_err() && !library.join(DB_FILE_NAME).exists(),
            "an independently verified checkpoint was replaced: {result:?}");
    }

    #[test]
    fn review13_collision_during_verified_rename_keeps_source_identity() {
        let scratch = Scratch::new();
        let old = scratch.path().join("old");
        let library = scratch.path().join("library");
        let original = old.join("drafts");
        fs::create_dir_all(&original).unwrap();
        fs::create_dir_all(library.join("drafts")).unwrap();
        fs::write(original.join("notes.txt"), b"original").unwrap();
        let survey = survey_entry(&original, "drafts").unwrap();
        let mut receipt = LegacyAdoption::begun();
        receipt.db_handoff_complete = true;
        receipt.key_handoff_complete = true;
        receipt.in_flight_move = Some(InFlightMove {
            rel: "drafts".into(), paths: survey.paths, digests: survey.digests,
            digest: survey.digest, streamed: false,
        });
        receipt.save(&library).unwrap();
        assert!(receipt.settle_in_flight_move(&old, &library).unwrap());
        receipt.resume_in_flight_move(&old, &library).unwrap();
        drop(receipt);

        // Stop before the generic merge has recorded an intent for a child.
        fs::rename(&original, scratch.path().join("saved-drafts")).unwrap();
        fs::create_dir(&original).unwrap();
        fs::write(original.join("notes.txt"), b"replacement").unwrap();
        adopt_legacy_library(&old, &library).unwrap();
        assert!(original.join("notes.txt").exists(),
            "restart moved the replacement into the existing destination");
    }
}
