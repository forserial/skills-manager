//! Append-only audit log of user/system actions.
//!
//! Stored in the existing SQLite database (table `audit_log`). Writes are
//! best-effort: failures are swallowed so they never block the user action
//! they accompany. Reads return newest-first.
//!
//! The log is auto-pruned on each write so the table cannot grow unbounded.
//! What is kept, per kind of row, is set in `audit_policy` (sm-2eo.2).
//!
//! An entry that cannot be written yet waits in a journal beside the database
//! (see [`record`]), so it is never lost with a transaction it is not part
//! of, or because the app stopped before its row was written (sm-2eo.2).

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::MutexGuard;
use std::time::{Duration, Instant};

use fs2::FileExt;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};

use super::skill_store::SkillStore;

/// Hard cap on log size. Older rows are dropped on insert.
pub const MAX_ENTRIES: i64 = super::audit_policy::MAX_ROWS;

/// One audit log entry as exposed to the frontend / exports.
#[derive(Debug, Clone, Serialize)]
pub struct AuditEntry {
    pub id: i64,
    /// Unix timestamp in seconds.
    pub ts: i64,
    /// Short action verb, e.g. "install", "remove", "enable", "sync".
    pub action: String,
    pub skill_id: Option<String>,
    pub skill_name: Option<String>,
    /// Affected tool/agent key when the action targets one, e.g. "claude_code".
    pub tool: Option<String>,
    pub success: bool,
    /// Free-form detail. Error message on failure, optional context otherwise.
    pub detail: Option<String>,
}

/// Payload used when recording a new entry.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AuditDraft {
    pub action: String,
    pub skill_id: Option<String>,
    pub skill_name: Option<String>,
    pub tool: Option<String>,
    pub success: bool,
    pub detail: Option<String>,
    /// What the entry says about its skill's hold (sm-2eo.2).
    pub hold: HoldMark,
    /// When the update attempt the entry reports decided, or `None` for an
    /// entry about something that happens as it is written (sm-2eo.2).
    pub decided_at: Option<DecidedAt>,
}

/// What an entry says about its skill's hold. A held update is one hold
/// however often it is attempted, so the log keeps which hold each skill is
/// in and writes an entry for that same hold only once (sm-2eo.2).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HoldMark {
    /// Nothing: whatever holds the skill still does.
    #[default]
    Unrelated,
    /// The skill is held, as this identity says.
    Holds(String),
    /// Whatever held the skill is over.
    Ends,
}

/// Where a skill's hold stood when an update attempt decided its outcome:
/// the epoch the attempt took then, and the hold the skill was in. The
/// attempt's entry is written later, and it changes the skill's hold only if
/// no newer decision or owner action has since (sm-2eo.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecidedAt {
    pub epoch: u64,
    /// The hold, as the digest the log keeps of it.
    pub hold: Option<String>,
}

impl AuditDraft {
    pub fn new(action: impl Into<String>) -> Self {
        Self {
            action: action.into(),
            ..Default::default()
        }
    }

    pub fn ok(mut self) -> Self {
        self.success = true;
        self
    }

    pub fn fail(mut self, error: impl Into<String>) -> Self {
        self.success = false;
        self.detail = Some(error.into());
        self
    }

    pub fn skill(mut self, id: impl Into<String>, name: impl Into<String>) -> Self {
        self.skill_id = Some(id.into());
        self.skill_name = Some(name.into());
        self
    }

    pub fn tool(mut self, tool: impl Into<String>) -> Self {
        self.tool = Some(tool.into());
        self
    }

    pub fn detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    /// The skill is held, as `identity` says: written only when the skill
    /// is not in that same hold already (sm-2eo.2).
    pub fn holds(mut self, identity: impl Into<String>) -> Self {
        self.hold = HoldMark::Holds(identity.into());
        self
    }

    /// Whatever held the skill is over, so its next hold is news (sm-2eo.2).
    pub fn ends_hold(mut self) -> Self {
        self.hold = HoldMark::Ends;
        self
    }

    /// The entry reports an update attempt that decided at `decided`.
    pub fn decided_at(mut self, decided: Option<DecidedAt>) -> Self {
        self.decided_at = decided;
        self
    }
}

// ── the journal: entries waiting for the table (sm-2eo.2) ──
//
// An entry's row is committed in a transaction of its own. While a
// transaction is open on the store's connection for something else (the
// reindex's savepoint), the entry waits in the journal instead, so a rollback
// of that transaction cannot take it, and the reindex writes it once it ends.
//
// An update attempt journals the row it decided on while it still holds the
// repo lock ([`defer`]), then logs its final row, with the reason it refines
// off the lock, in its place. Should the app stop in between, the next store
// to open the library, or to read its log, writes the decided row.

/// Beside the database, like the database it describes, so never synced.
const JOURNAL_FILE: &str = "pending-audit-events.json";

/// Held by whoever reads or rewrites the journal, in this process or another.
const JOURNAL_LOCK_FILE: &str = "pending-audit-events.lock";

/// How long recording an entry waits for another writer of the journal.
const JOURNAL_LOCK_WAIT: Duration = Duration::from_secs(10);
const JOURNAL_LOCK_POLL: Duration = Duration::from_millis(20);

/// Prefix of the `settings` key marking a journaled entry's row as committed.
/// The mark is committed with the row, so an entry still journaled after its
/// row was committed is taken out, never written twice.
const WRITTEN_KEY_PREFIX: &str = "audit_event_written:";

/// One entry waiting for its row to be written.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct JournaledEntry {
    id: String,
    /// Unix seconds when it was recorded, which its row keeps.
    ts: i64,
    /// Its detail is cut free of credentials before it is journaled.
    draft: AuditDraft,
    /// The store that journaled the row an update attempt decided on, and
    /// that replaces it with the attempt's final row. Nobody else writes it
    /// until that store is closed; `None` for an entry ready to be written.
    #[serde(default)]
    owner: Option<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct StoredJournal {
    #[serde(default)]
    entries: Vec<JournaledEntry>,
}

/// Record `draft`: commit its row now, in a transaction of its own, after
/// the journaled rows that are ready. While a transaction is open on the
/// store's connection for something else, which could roll back with it, it
/// is journaled instead, to be written when that transaction ends. An error
/// means it is neither written nor journaled.
pub(crate) fn record(store: &SkillStore, draft: AuditDraft) -> anyhow::Result<()> {
    let mut journal = Journal::lock(store)?;
    if let Err(err) = journal.write_ready() {
        log::warn!("journaled audit rows not written yet: {err:#}");
    }
    journal.write_or_journal(JournaledEntry::new(draft, None))
}

/// Journal `draft`, the row an update attempt decided on, without writing
/// it: the attempt's [`record`] of its final row takes its place. If `store`
/// is closed first, as when the app stops, the next flush writes it.
pub(crate) fn defer(store: &SkillStore, draft: AuditDraft) -> anyhow::Result<()> {
    let owner = store.journal_owner.claim(store.state_dir())?;
    let mut journal = Journal::lock(store)?;
    journal.add(JournaledEntry::new(draft, Some(owner)));
    journal.save()
}

/// Write every journaled entry that is ready: when a store opens, before its
/// log is read, and when the reindex's transaction ends.
pub(crate) fn flush(store: &SkillStore) -> anyhow::Result<()> {
    if !journal_path(store).exists() {
        return Ok(());
    }
    Journal::lock(store)?.write_ready()
}

impl JournaledEntry {
    fn new(mut draft: AuditDraft, owner: Option<String>) -> Self {
        draft.detail = draft
            .detail
            .map(|detail| super::audit_policy::sanitize_detail(&detail));
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        Self {
            id: uuid::Uuid::now_v7().simple().to_string(),
            ts,
            draft,
            owner,
        }
    }

    /// Whether it can be written now: not while the store that journaled it
    /// as an attempt's decision may still replace it.
    fn is_ready(&self, state_dir: &Path, own_owner: Option<&str>) -> bool {
        match self.owner.as_deref() {
            None => true,
            Some(owner) => Some(owner) != own_owner && owner_is_gone(state_dir, owner),
        }
    }

    /// Whether this is the decided row `final_row` replaces: one row per
    /// attempt's decision about a skill.
    fn is_decided_row_for(&self, final_row: &JournaledEntry) -> bool {
        let decision = |entry: &JournaledEntry| {
            let epoch = entry.draft.decided_at.as_ref()?.epoch;
            Some((entry.draft.skill_id.clone(), epoch))
        };
        self.owner.is_some() && decision(self).is_some() && decision(self) == decision(final_row)
    }
}

/// The journal, locked against every other reader and writer while held.
struct Journal<'a> {
    store: &'a SkillStore,
    stored: StoredJournal,
    _lock: File,
}

impl<'a> Journal<'a> {
    fn lock(store: &'a SkillStore) -> anyhow::Result<Self> {
        let lock = lock_file(&store.state_dir().join(JOURNAL_LOCK_FILE))?;
        let stored = read_journal(&journal_path(store))?;
        Ok(Self {
            store,
            stored,
            _lock: lock,
        })
    }

    fn add(&mut self, entry: JournaledEntry) {
        self.stored
            .entries
            .retain(|journaled| !journaled.is_decided_row_for(&entry));
        self.stored.entries.push(entry);
    }

    fn save(&self) -> anyhow::Result<()> {
        write_journal(&journal_path(self.store), &self.stored)
    }

    fn connection(&self) -> anyhow::Result<MutexGuard<'a, Connection>> {
        self.store
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("the database connection is poisoned"))
    }

    /// Commit `entry`'s row with the marks of the decided rows it replaces,
    /// and take those out. While a transaction is open on the store's
    /// connection, journal it in their place instead.
    fn write_or_journal(&mut self, entry: JournaledEntry) -> anyhow::Result<()> {
        let replaced: Vec<String> = self
            .stored
            .entries
            .iter()
            .filter(|journaled| journaled.is_decided_row_for(&entry))
            .map(|journaled| journaled.id.clone())
            .collect();
        let mut conn = self.connection()?;
        if !conn.is_autocommit() {
            drop(conn);
            self.add(entry);
            return self.save();
        }
        commit_entry(&mut conn, &entry, &replaced)?;
        drop(conn);
        if let Err(err) = self.take_out(&replaced) {
            log::warn!("audit row written, its decided row still journaled: {err:#}");
        }
        Ok(())
    }

    /// Commit the rows of the entries that are ready, oldest first, and take
    /// them out of the journal. Stops at the first that fails.
    fn write_ready(&mut self) -> anyhow::Result<()> {
        let mut committed = Vec::new();
        let result = self.commit_ready(&mut committed);
        self.take_out(&committed)?;
        result
    }

    /// None while a transaction is open on the store's connection: its
    /// rollback would take them.
    fn commit_ready(&self, committed: &mut Vec<String>) -> anyhow::Result<()> {
        let own_owner = self.store.journal_owner.id();
        let mut conn = self.connection()?;
        if !conn.is_autocommit() {
            return Ok(());
        }
        for entry in &self.stored.entries {
            if entry.is_ready(self.store.state_dir(), own_owner.as_deref()) {
                commit_entry(&mut conn, entry, std::slice::from_ref(&entry.id))?;
                committed.push(entry.id.clone());
            }
        }
        Ok(())
    }

    /// Take out the entries `ids`, whose rows are committed, and then forget
    /// their marks. Should the journal not be saved, it keeps them, and their
    /// marks keep their rows from being written twice.
    fn take_out(&mut self, ids: &[String]) -> anyhow::Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        self.stored.entries.retain(|entry| !ids.contains(&entry.id));
        self.save()?;
        forget_written_marks(self.store, ids);
        Ok(())
    }
}

/// Commit `entry`'s row with the marks of the journaled entries it stands
/// for: itself, when it is journaled, or the decided rows an update's final
/// row replaces. If one of them is marked already, its row is in the table,
/// and this one is not written again.
fn commit_entry(
    conn: &mut Connection,
    entry: &JournaledEntry,
    stands_for: &[String],
) -> rusqlite::Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut already_written = false;
    for entry_id in stands_for {
        already_written |= is_marked(&tx, entry_id)?;
    }
    if !already_written {
        super::audit_policy::write(&tx, entry.ts, &entry.draft)?;
        for entry_id in stands_for {
            tx.execute(
                "INSERT OR REPLACE INTO settings (key, value) VALUES (?1, '1')",
                params![written_key(entry_id)],
            )?;
        }
    }
    tx.commit()
}

fn is_marked(conn: &Connection, entry_id: &str) -> rusqlite::Result<bool> {
    let found = conn
        .query_row(
            "SELECT 1 FROM settings WHERE key = ?1",
            params![written_key(entry_id)],
            |_| Ok(()),
        )
        .optional()?;
    Ok(found.is_some())
}

fn written_key(entry_id: &str) -> String {
    format!("{WRITTEN_KEY_PREFIX}{entry_id}")
}

/// Delete the marks of the entries `taken_out`, now that the journal is saved
/// without them. Only theirs: an entry still journaled keeps its mark, so its
/// row is not written twice. Best effort: a mark left behind costs nothing.
fn forget_written_marks(store: &SkillStore, taken_out: &[String]) {
    let Ok(conn) = store.conn.lock() else {
        return;
    };
    if !conn.is_autocommit() {
        return;
    }
    for entry_id in taken_out {
        let _ = conn.execute(
            "DELETE FROM settings WHERE key = ?1",
            params![written_key(entry_id)],
        );
    }
}

fn journal_path(store: &SkillStore) -> PathBuf {
    store.state_dir().join(JOURNAL_FILE)
}

/// The journal at `path`. One that does not parse is set aside, so it is
/// neither lost nor in the way of the entries to come, and read as empty.
fn read_journal(path: &Path) -> anyhow::Result<StoredJournal> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(StoredJournal::default()),
        Err(err) => return Err(err.into()),
    };
    match serde_json::from_slice(&bytes) {
        Ok(stored) => Ok(stored),
        Err(err) => {
            let aside =
                path.with_extension(format!("json.unreadable.{}", uuid::Uuid::now_v7().simple()));
            log::warn!(
                "Setting aside {}, which cannot be parsed ({err}), as {}",
                path.display(),
                aside.display()
            );
            fs::rename(path, &aside)?;
            Ok(StoredJournal::default())
        }
    }
}

/// Write the journal through a temporary file and a rename, so it is never
/// half written, and remove it once empty.
fn write_journal(path: &Path, stored: &StoredJournal) -> anyhow::Result<()> {
    if stored.entries.is_empty() {
        return match fs::remove_file(path) {
            Err(err) if err.kind() != io::ErrorKind::NotFound => Err(err.into()),
            _ => Ok(()),
        };
    }
    let mut bytes = serde_json::to_vec_pretty(stored)?;
    bytes.push(b'\n');
    let tmp = path.with_extension(format!("json.tmp.{}", uuid::Uuid::now_v7().simple()));
    let written = File::create(&tmp).and_then(|mut file| {
        file.write_all(&bytes)?;
        file.sync_all()
    });
    if let Err(err) = written.and_then(|()| fs::rename(&tmp, path)) {
        let _ = fs::remove_file(&tmp);
        return Err(err.into());
    }
    Ok(())
}

/// Open `path` and lock it, waiting up to [`JOURNAL_LOCK_WAIT`] for whoever
/// holds it.
fn lock_file(path: &Path) -> anyhow::Result<File> {
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(path)?;
    let start = Instant::now();
    loop {
        match file.try_lock_exclusive() {
            Ok(()) => return Ok(file),
            Err(err) if start.elapsed() >= JOURNAL_LOCK_WAIT => {
                return Err(anyhow::anyhow!("the audit journal is busy: {err}"));
            }
            Err(_) => std::thread::sleep(JOURNAL_LOCK_POLL),
        }
    }
}

// ── who may still replace a decided row ──

/// A store's claim on the decided rows it journals ([`defer`]): a file it
/// keeps locked while it is open, so another store can tell whether it is
/// still there to replace them. Made with the first one.
#[derive(Default)]
pub(crate) struct JournalOwner(std::sync::Mutex<Option<OwnerClaim>>);

struct OwnerClaim {
    id: String,
    path: PathBuf,
    file: Option<File>,
}

impl JournalOwner {
    /// The claim's id, made now if there is none yet.
    fn claim(&self, state_dir: &Path) -> io::Result<String> {
        let mut claim = self
            .0
            .lock()
            .map_err(|_| io::Error::other("the journal claim is poisoned"))?;
        if let Some(claim) = claim.as_ref() {
            return Ok(claim.id.clone());
        }
        let made = OwnerClaim::new(state_dir)?;
        let id = made.id.clone();
        *claim = Some(made);
        Ok(id)
    }

    /// The claim's id, if one was made.
    fn id(&self) -> Option<String> {
        let claim = self.0.lock().ok()?;
        claim.as_ref().map(|claim| claim.id.clone())
    }
}

impl OwnerClaim {
    fn new(state_dir: &Path) -> io::Result<Self> {
        let id = uuid::Uuid::now_v7().simple().to_string();
        let path = owner_path(state_dir, &id);
        let file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&path)?;
        file.try_lock_exclusive()?;
        Ok(Self {
            id,
            path,
            file: Some(file),
        })
    }
}

impl Drop for OwnerClaim {
    fn drop(&mut self) {
        // Closing the file releases its lock; then it can go.
        drop(self.file.take());
        let _ = fs::remove_file(&self.path);
    }
}

fn owner_path(state_dir: &Path, owner: &str) -> PathBuf {
    state_dir.join(format!("pending-audit-events.{owner}.owner"))
}

/// Whether the store that claimed `owner` is closed: its file is gone, or
/// nobody holds it locked. A closed store's file is removed.
fn owner_is_gone(state_dir: &Path, owner: &str) -> bool {
    // An id is a UUID: anything else names no file of ours.
    if owner.is_empty() || !owner.chars().all(|c| c.is_ascii_hexdigit()) {
        return true;
    }
    let path = owner_path(state_dir, owner);
    let file = match OpenOptions::new().write(true).open(&path) {
        Ok(file) => file,
        Err(err) => return err.kind() == io::ErrorKind::NotFound,
    };
    if file.try_lock_exclusive().is_err() {
        return false;
    }
    drop(file);
    let _ = fs::remove_file(&path);
    true
}
