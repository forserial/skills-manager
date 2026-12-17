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
//! of. The row an update attempt decides on is kept as an intent in the
//! database before the attempt changes anything ([`insert_intent`]), so it is
//! not lost because the app stopped before its row was written (sm-2eo.2).

use std::collections::HashSet;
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
    /// For the row of an update that replaces its skill's folder
    /// ([`AppliedUpdate`]): the digest of the `.gitignore` files that folder
    /// has ([`super::baseline::ignore_files_digest`]), which its content hash
    /// leaves out (sm-21g). Kept with the intent, never in the row.
    #[serde(skip)]
    pub lands_ignore_files: Option<String>,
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
    /// The final row of the attempt that began a hold episode, in the place
    /// of its intent.
    Begins(EpisodeRow),
    /// The final row of an attempt that met the hold episode its skill was
    /// in: news only if it changes what that episode's rows say.
    Confirms(EpisodeRow),
}

/// The final row of an update attempt that met a hold episode as it decided
/// (sm-2eo.2). Its reason can be refined after the attempt decided, so it
/// may hold the skill as another identity than the episode began with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EpisodeRow {
    /// The episode, as the epoch of the decision that began it.
    pub episode: u64,
    /// The epoch the attempt decided at.
    pub epoch: u64,
    /// The identity of the hold, as the attempt finally holds the skill.
    pub identity: String,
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
    /// Set when the attempt settled its skill's hold as it decided, under the
    /// repo lock, and reserved its row then
    /// ([`super::audit_policy::reserve`]): its final row only takes the
    /// place of the one it reserved.
    #[serde(skip)]
    pub reserved: Option<Reserved>,
}

/// What an update attempt reserved for its row when it decided (sm-2eo.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reserved {
    /// No row: its outcome is no news.
    NoRow,
    /// An intent its final row replaces, under `key`; `episode` is the hold
    /// episode it began, if its row is a hold.
    Intent { key: String, episode: u64 },
    /// No intent: its outcome met the hold episode `episode` its skill is in.
    /// Its final row is written only if it changes what that episode's rows
    /// say.
    Confirming { episode: u64 },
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

/// Beside the database, like the database it describes, so never synced.
const JOURNAL_FILE: &str = "pending-audit-events.json";

/// Held by whoever reads or rewrites the journal, settles an intent, or
/// makes or removes a store's claim file, in this process or another.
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
    /// The key of the intent an update attempt kept when it decided, which
    /// this, its final row, replaces: written only in the intent's place,
    /// and only while that is still there ([`publish`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    replaces: Option<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct StoredJournal {
    #[serde(default)]
    entries: Vec<JournaledEntry>,
}

/// Record `draft`: commit its row now, in a transaction of its own, after
/// the journaled rows. While a transaction is open on the store's connection
/// for something else, which could roll back with it, it is journaled
/// instead, to be written when that transaction ends. An error means it is
/// neither written nor journaled.
pub(crate) fn record(store: &SkillStore, draft: AuditDraft) -> anyhow::Result<()> {
    let mut journal = Journal::lock(store)?;
    if let Err(err) = journal.write_journaled() {
        log::warn!("journaled audit rows not written yet: {err:#}");
    }
    journal.write_or_journal(JournaledEntry::new(draft, None))
}

/// Write what is waiting: every journaled entry, and the intent of every
/// update attempt of a store closed before it wrote its row. When a store
/// opens, before its log is read, and when the reindex's transaction ends.
pub(crate) fn flush(store: &SkillStore) -> anyhow::Result<()> {
    if !journal_path(store).exists() && !has_intents(store)? {
        return Ok(());
    }
    let mut journal = Journal::lock(store)?;
    journal.write_journaled()?;
    journal.settle_intents_of_closed_stores()
}

/// [`flush`] for a store just opened, which also removes the claim files of
/// closed stores that no intent names: left by an app that was stopped.
pub(crate) fn recover(store: &SkillStore) -> anyhow::Result<()> {
    let mut journal = Journal::lock(store)?;
    journal.write_journaled()?;
    journal.settle_intents_of_closed_stores()?;
    journal.remove_stale_claims()
}

impl JournaledEntry {
    fn new(mut draft: AuditDraft, replaces: Option<String>) -> Self {
        draft.detail = draft
            .detail
            .map(|detail| super::audit_policy::sanitize_detail(&detail));
        Self {
            id: uuid::Uuid::now_v7().simple().to_string(),
            ts: now_seconds(),
            draft,
            replaces,
        }
    }
}

fn now_seconds() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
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

    fn save(&self) -> anyhow::Result<()> {
        write_journal(&journal_path(self.store), &self.stored)
    }

    fn connection(&self) -> anyhow::Result<MutexGuard<'a, Connection>> {
        self.store
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("the database connection is poisoned"))
    }

    /// Commit `entry`'s row. While a transaction is open on the store's
    /// connection, journal it instead.
    fn write_or_journal(&mut self, entry: JournaledEntry) -> anyhow::Result<()> {
        let mut conn = self.connection()?;
        if !conn.is_autocommit() {
            drop(conn);
            self.stored.entries.push(entry);
            return self.save();
        }
        commit_entry(&mut conn, &entry, false)?;
        Ok(())
    }

    /// Commit the rows of the journaled entries, oldest first, and take them
    /// out of the journal. Stops at the first that fails.
    fn write_journaled(&mut self) -> anyhow::Result<()> {
        let mut committed = Vec::new();
        let result = self.commit_journaled(&mut committed);
        self.take_out(&committed)?;
        result
    }

    /// None while a transaction is open on the store's connection: its
    /// rollback would take them.
    fn commit_journaled(&self, committed: &mut Vec<String>) -> anyhow::Result<()> {
        let mut conn = self.connection()?;
        if !conn.is_autocommit() {
            return Ok(());
        }
        for entry in &self.stored.entries {
            commit_entry(&mut conn, entry, true)?;
            committed.push(entry.id.clone());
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

    /// The intents kept in the database, by key.
    fn intents(&self) -> anyhow::Result<Vec<(String, Intent)>> {
        let conn = self.connection()?;
        Ok(read_intents(&conn)?)
    }

    /// Settle every intent of a store that is closed now: it will never
    /// write its row itself. Nothing while a transaction is open on the
    /// store's connection: its rollback would take what was settled.
    fn settle_intents_of_closed_stores(&self) -> anyhow::Result<()> {
        if !self.connection()?.is_autocommit() {
            return Ok(());
        }
        let own_owner = self.store.audit_owner.id();
        for (key, intent) in self.intents()? {
            let closed = Some(&intent.owner) != own_owner.as_ref()
                && owner_is_gone(self.store.state_dir(), &intent.owner);
            if closed {
                self.settle(&key, &intent, Settling::StoreClosed)?;
            }
        }
        Ok(())
    }

    /// Write the row of the intent `key`, read as `intent`, in its place if
    /// it is true ([`Intent::is_true`]), and take the intent out.
    fn settle(&self, key: &str, intent: &Intent, settling: Settling) -> anyhow::Result<()> {
        let recorded_hash = intent
            .draft
            .skill_id
            .as_deref()
            .and_then(|skill_id| self.store.get_skill_by_id(skill_id).ok().flatten())
            .and_then(|skill| skill.content_hash);
        let true_as_read = intent.is_true(recorded_hash.as_deref(), settling);
        let mut conn = self.connection()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // Read again: an update about to replace the folder may have
        // witnessed since that it landed. Once a later attempt's row of the
        // hold episode it began was written first, what it reserved is out
        // of date.
        if let Some(intent) = read_intent(&tx, key)? {
            if (true_as_read || intent.landed) && intent.superseded_by.is_none() {
                super::audit_policy::write(&tx, intent.ts, &intent.reserved_row())?;
            }
            delete_intent(&tx, key)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Remove every claim file whose store is closed and that no intent
    /// names. Under the journal lock, under which every claim is made, so
    /// one being made is never taken for one left behind.
    fn remove_stale_claims(&self) -> anyhow::Result<()> {
        let state_dir = self.store.state_dir();
        let mut named: HashSet<String> = self
            .intents()?
            .into_iter()
            .map(|(_, intent)| intent.owner)
            .collect();
        named.extend(self.store.audit_owner.id());
        for entry in fs::read_dir(state_dir)? {
            let name = entry?.file_name();
            let Some(owner) = name.to_str().and_then(owner_of_claim_file) else {
                continue;
            };
            if !named.contains(owner) {
                // Removes the file when nobody holds it.
                owner_is_gone(state_dir, owner);
            }
        }
        Ok(())
    }
}

/// Commit `entry`'s row in a transaction of its own: in the place of the
/// intent it replaces, if it replaces one. A `journaled` entry's row is
/// committed with its mark, and not again once its mark is there.
fn commit_entry(
    conn: &mut Connection,
    entry: &JournaledEntry,
    journaled: bool,
) -> rusqlite::Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if journaled && is_marked(&tx, &entry.id)? {
        return tx.commit();
    }
    match &entry.replaces {
        Some(intent) => replace_intent(&tx, intent, entry.ts, &entry.draft)?,
        None => super::audit_policy::write(&tx, entry.ts, &entry.draft)?,
    }
    if journaled {
        tx.execute(
            "INSERT OR REPLACE INTO settings (key, value) VALUES (?1, '1')",
            params![written_key(&entry.id)],
        )?;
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

// ── intents: the rows update attempts decided on (sm-2eo.2) ──
//
// An update attempt decides its outcome under the repo lock and writes its
// row later, after work off the lock. Before it changes anything for the
// skill, it keeps the row it decided on as an intent in the `settings`
// table, in the transaction that settles the skill's hold
// ([`super::audit_policy::reserve`]). Its final row takes the intent's place
// ([`publish`]). Should the app stop first, the next store to open the
// library, or to read its log, writes the intent's row, unless it reports an
// update whose files did not land ([`AppliedUpdate`]). Those that landed are
// written in the order their attempts decided.

/// Prefix of the `settings` key of an intent.
const INTENT_KEY_PREFIX: &str = "audit_pending:";
/// Intent keys sort from their prefix up to this key: the prefix with its
/// last character, ':', moved on to the next one.
const INTENT_KEYS_END: &str = "audit_pending;";

#[derive(Debug, Serialize, Deserialize)]
struct Intent {
    /// The store whose attempt keeps it: nobody else settles it while that
    /// store is open.
    owner: String,
    /// Unix seconds when it was decided, which its row keeps.
    ts: i64,
    /// The row, its hold settled already and its detail free of credentials.
    draft: AuditDraft,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    applied: Option<AppliedUpdate>,
    /// The digest of the `.gitignore` files of the folder its `applied`
    /// update puts in place (sm-21g). For an update that changes only those,
    /// the folder has the content hash it expects before it is swapped in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expected_gitignore_digest: Option<String>,
    /// The hold episode its row begins, if it begins one: written in its
    /// place, that row is settled as the episode's ([`Intent::reserved_row`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    opens: Option<EpisodeRow>,
    /// Whether the folder of its `applied` update is known to have landed,
    /// whatever replaced it since ([`note_landed`]).
    #[serde(default)]
    landed: bool,
    /// The identity a later attempt's row wrote for the hold episode this
    /// intent began, written before this one ([`supersede_intent`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    superseded_by: Option<String>,
}

impl Intent {
    /// Whether its row is true. A row about an update that replaces the
    /// skill's folder is true once the folder landed: witnessed so, still
    /// there, or recorded by the database as `recorded_hash`. Any other is
    /// true as it was decided, unless the attempt failed: the failure it
    /// reports stands.
    fn is_true(&self, recorded_hash: Option<&str>, settling: Settling) -> bool {
        match &self.applied {
            Some(applied) => self.landed || self.folder_landed(applied, recorded_hash),
            None => settling == Settling::StoreClosed,
        }
    }

    /// Whether the folder its `applied` update puts in place has landed: by
    /// its content hash ([`AppliedUpdate::landed`]) and, as that leaves them
    /// out, by its `.gitignore` files on disk when the intent names them.
    fn folder_landed(&self, applied: &AppliedUpdate, recorded_hash: Option<&str>) -> bool {
        let expected = self.expected_gitignore_digest.as_deref();
        let ignore_files_landed = expected.is_none_or(|expected| {
            super::baseline::ignore_files_digest(Path::new(&applied.skill_dir))
                .is_ok_and(|digest| digest == expected)
        });
        applied.landed(recorded_hash) && ignore_files_landed
    }

    /// Its reserved row, as written in its place when its attempt leaves
    /// no final word: the first row of the hold episode it began, if it
    /// began one.
    fn reserved_row(&self) -> AuditDraft {
        let mut row = self.draft.clone();
        if let Some(opens) = &self.opens {
            row.hold = HoldMark::Begins(opens.clone());
        }
        row
    }

    /// Whether `row`, written in this intent's place, is news, as far as
    /// `conn` tells. Once a later attempt's row of its hold episode was
    /// written first, only a row of that episode can be: while its skill is
    /// still in it, the episode's rows decide ([`super::audit_policy::write`]);
    /// after, only one that holds the skill as another identity is.
    fn row_is_news(&self, conn: &Connection, row: &AuditDraft) -> rusqlite::Result<bool> {
        let Some(written) = &self.superseded_by else {
            return Ok(true);
        };
        let HoldMark::Begins(final_row) = &row.hold else {
            return Ok(false);
        };
        if final_row.identity != *written {
            return Ok(true);
        }
        match &row.skill_id {
            Some(skill_id) => {
                super::audit_policy::in_hold_episode(conn, skill_id, final_row.episode)
            }
            None => Ok(false),
        }
    }
}

/// What an update that replaces a skill's library folder puts there: its
/// row is true only once the folder landed (sm-2eo.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppliedUpdate {
    /// The library folder it replaces.
    pub skill_dir: String,
    /// The content hash of the folder it puts there.
    pub content_hash: String,
}

impl AppliedUpdate {
    /// Whether the folder landed: the library folder holds it, or the
    /// database records it there, its `recorded_hash`.
    fn landed(&self, recorded_hash: Option<&str>) -> bool {
        recorded_hash == Some(self.content_hash.as_str())
            || super::content_hash::hash_directory(Path::new(&self.skill_dir))
                .is_ok_and(|hash| hash == self.content_hash)
    }
}

/// Who settles an intent other than its own attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Settling {
    /// The next store, once the attempt's store is closed.
    StoreClosed,
    /// The attempt itself, failed after it kept the intent.
    AttemptFailed,
}

/// Keep `draft` as the intent of the update attempt `owner`'s store makes,
/// inside `conn`'s open transaction, and return its key. Its hold is settled
/// already, so its row settles none but the hold episode it `opens`, if it
/// begins one.
pub(crate) fn insert_intent(
    conn: &Connection,
    owner: &str,
    mut draft: AuditDraft,
    applied: Option<AppliedUpdate>,
    opens: Option<EpisodeRow>,
) -> rusqlite::Result<String> {
    draft.detail = draft
        .detail
        .map(|detail| super::audit_policy::sanitize_detail(&detail));
    let expected_gitignore_digest = draft.lands_ignore_files.take();
    let intent = Intent {
        owner: owner.to_string(),
        ts: now_seconds(),
        draft: settled(draft),
        applied,
        expected_gitignore_digest,
        opens,
        landed: false,
        superseded_by: None,
    };
    let key = format!("{INTENT_KEY_PREFIX}{}", uuid::Uuid::now_v7().simple());
    conn.execute(
        "INSERT INTO settings (key, value) VALUES (?1, ?2)",
        params![key, intent_value(&intent)?],
    )?;
    Ok(key)
}

/// Write `final_row`, an update attempt's last word, in the place of the
/// intent `key` it kept when it decided; `None` writes the intent's own row.
/// What `final_row` says about its skill's hold is what the policy settles
/// as it is written ([`super::audit_policy::publish`]). Once the intent is
/// settled already, nothing is written. While a transaction is open on the
/// store's connection, it is journaled to be written when that ends.
pub(crate) fn publish(
    store: &SkillStore,
    key: &str,
    final_row: Option<AuditDraft>,
) -> anyhow::Result<()> {
    let mut journal = Journal::lock(store)?;
    if let Err(err) = journal.write_journaled() {
        log::warn!("journaled audit rows not written yet: {err:#}");
    }
    let draft = match final_row {
        Some(draft) => draft,
        None => match read_intent(&*journal.connection()?, key)? {
            Some(intent) => intent.reserved_row(),
            None => return Ok(()),
        },
    };
    journal.write_or_journal(JournaledEntry::new(draft, Some(key.to_string())))
}

/// Witness in the intent `key` that the folder its update puts in place has
/// landed, so its row stays true whatever replaces that folder later. Once
/// the intent is settled, nothing changes.
pub(crate) fn note_landed(store: &SkillStore, key: &str) -> anyhow::Result<()> {
    let mut conn = store
        .conn
        .lock()
        .map_err(|_| anyhow::anyhow!("the database connection is poisoned"))?;
    if !conn.is_autocommit() {
        anyhow::bail!("a transaction is open on the database");
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if let Some(mut intent) = read_intent(&tx, key)? {
        intent.landed = true;
        rewrite_intent(&tx, key, &intent)?;
    }
    tx.commit()?;
    Ok(())
}

/// Witness as landed every intent of an update into `skill_dir` whose folder
/// is there now, before another update replaces it: once it is gone, nothing
/// else tells that its row is true. Only the intents of this store,
/// `own_owner`, and of stores that are closed. Inside `conn`'s open
/// transaction, under the repo lock, so no attempt is between keeping its
/// intent and its last write.
pub(crate) fn latch_landed(
    conn: &Connection,
    state_dir: &Path,
    own_owner: Option<&str>,
    skill_dir: &str,
) -> rusqlite::Result<()> {
    for (key, mut intent) in read_intents(conn)? {
        let Some(applied) = &intent.applied else {
            continue;
        };
        if intent.landed || applied.skill_dir != skill_dir {
            continue;
        }
        let ours_to_witness =
            own_owner == Some(intent.owner.as_str()) || owner_is_closed(state_dir, &intent.owner);
        if !ours_to_witness {
            continue;
        }
        let recorded = recorded_hash(conn, intent.draft.skill_id.as_deref())?;
        if intent.folder_landed(applied, recorded.as_deref()) {
            intent.landed = true;
            rewrite_intent(conn, &key, &intent)?;
        }
    }
    Ok(())
}

/// The content hash the database records for the folder of `skill_id`.
fn recorded_hash(conn: &Connection, skill_id: Option<&str>) -> rusqlite::Result<Option<String>> {
    let Some(skill_id) = skill_id else {
        return Ok(None);
    };
    let hash: Option<Option<String>> = conn
        .query_row(
            "SELECT content_hash FROM skills WHERE id = ?1",
            params![skill_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(hash.flatten())
}

/// Settle the intent `key` of an update attempt that failed after it kept
/// it: its row is written only if it reports an update whose files landed,
/// and the failure the attempt reports stands for the rest.
pub(crate) fn settle_failed_attempt(store: &SkillStore, key: &str) -> anyhow::Result<()> {
    let journal = Journal::lock(store)?;
    if !journal.connection()?.is_autocommit() {
        anyhow::bail!("a transaction is open on the database");
    }
    let Some(intent) = read_intent(&*journal.connection()?, key)? else {
        return Ok(());
    };
    journal.settle(key, &intent, Settling::AttemptFailed)
}

/// `draft` without what it says about holds: its hold was settled when its
/// attempt decided.
fn settled(mut draft: AuditDraft) -> AuditDraft {
    draft.hold = HoldMark::Unrelated;
    draft.decided_at = None;
    draft
}

/// Write `draft`'s row in the place of the intent `key`, inside `conn`'s
/// open transaction, if the intent is still there and the row is news
/// ([`Intent::row_is_news`]).
fn replace_intent(
    conn: &Connection,
    key: &str,
    ts: i64,
    draft: &AuditDraft,
) -> rusqlite::Result<()> {
    if let Some(intent) = read_intent(conn, key)? {
        if intent.row_is_news(conn, draft)? {
            super::audit_policy::write(conn, ts, draft)?;
        }
        delete_intent(conn, key)?;
    }
    Ok(())
}

/// Note in the intent `key`, inside `conn`'s open transaction, that a later
/// attempt's row of the hold episode it began was written first, holding
/// the skill as `identity`: once the episode is over, the intent's own row
/// is then news only if its attempt's final word differs. Once the intent
/// is settled, nothing changes.
pub(crate) fn supersede_intent(
    conn: &Connection,
    key: &str,
    identity: &str,
) -> rusqlite::Result<()> {
    if let Some(mut intent) = read_intent(conn, key)? {
        intent.superseded_by = Some(identity.to_string());
        rewrite_intent(conn, key, &intent)?;
    }
    Ok(())
}

fn has_intents(store: &SkillStore) -> anyhow::Result<bool> {
    let conn = store
        .conn
        .lock()
        .map_err(|_| anyhow::anyhow!("the database connection is poisoned"))?;
    let found = conn
        .query_row(
            "SELECT 1 FROM settings WHERE key >= ?1 AND key < ?2 LIMIT 1",
            params![INTENT_KEY_PREFIX, INTENT_KEYS_END],
            |_| Ok(()),
        )
        .optional()?;
    Ok(found.is_some())
}

/// Every intent, by key, oldest first. One that does not parse is no
/// intent of ours, and left as it is.
fn read_intents(conn: &Connection) -> rusqlite::Result<Vec<(String, Intent)>> {
    let mut stmt =
        conn.prepare("SELECT key, value FROM settings WHERE key >= ?1 AND key < ?2 ORDER BY key")?;
    let rows = stmt.query_map(params![INTENT_KEY_PREFIX, INTENT_KEYS_END], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut intents = Vec::new();
    for row in rows {
        let (key, value) = row?;
        if let Ok(intent) = serde_json::from_str(&value) {
            intents.push((key, intent));
        }
    }
    Ok(intents)
}

fn read_intent(conn: &Connection, key: &str) -> rusqlite::Result<Option<Intent>> {
    let value: Option<String> = conn
        .query_row(
            "SELECT value FROM settings WHERE key = ?1",
            params![key],
            |row| row.get(0),
        )
        .optional()?;
    Ok(value.and_then(|value| serde_json::from_str(&value).ok()))
}

/// Write `intent` back under `key`, if it is still there.
fn rewrite_intent(conn: &Connection, key: &str, intent: &Intent) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE settings SET value = ?2 WHERE key = ?1",
        params![key, intent_value(intent)?],
    )?;
    Ok(())
}

fn intent_value(intent: &Intent) -> rusqlite::Result<String> {
    serde_json::to_string(intent)
        .map_err(|err| rusqlite::Error::ToSqlConversionFailure(Box::new(err)))
}

fn delete_intent(conn: &Connection, key: &str) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM settings WHERE key = ?1", params![key])?;
    Ok(())
}

// ── who may still write an intent's row ──

/// A store's claim on the intents its update attempts keep: a file it keeps
/// locked while it is open, so another store can tell whether it is still
/// there to write their rows. Made with the first one.
#[derive(Default)]
pub(crate) struct AuditOwner(std::sync::Mutex<Option<OwnerClaim>>);

struct OwnerClaim {
    id: String,
    path: PathBuf,
    file: Option<File>,
}

impl AuditOwner {
    /// The claim's id, made now if there is none yet: under the journal lock,
    /// as every stale claim is removed under it, so a claim being made is
    /// never taken for one left behind. The journal lock comes first, as
    /// everywhere it is taken with this claim.
    pub(crate) fn claim(&self, state_dir: &Path) -> anyhow::Result<String> {
        if let Some(id) = self.id() {
            return Ok(id);
        }
        let _journal = lock_file(&state_dir.join(JOURNAL_LOCK_FILE))?;
        let mut claim = self
            .0
            .lock()
            .map_err(|_| anyhow::anyhow!("the audit claim is poisoned"))?;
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

const CLAIM_FILE_PREFIX: &str = "pending-audit-events.";
const CLAIM_FILE_SUFFIX: &str = ".owner";

fn owner_path(state_dir: &Path, owner: &str) -> PathBuf {
    state_dir.join(format!("{CLAIM_FILE_PREFIX}{owner}{CLAIM_FILE_SUFFIX}"))
}

/// The owner a claim file named `file_name` is for, if it is one.
fn owner_of_claim_file(file_name: &str) -> Option<&str> {
    let owner = file_name
        .strip_prefix(CLAIM_FILE_PREFIX)?
        .strip_suffix(CLAIM_FILE_SUFFIX)?;
    is_owner_id(owner).then_some(owner)
}

/// An id is a UUIDv7 in its simple form, 32 lowercase hex digits, as
/// [`OwnerClaim::new`] makes it: anything else names no file of ours.
fn is_owner_id(owner: &str) -> bool {
    owner.len() == 32
        && owner
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        && uuid::Uuid::try_parse(owner)
            .is_ok_and(|id| id.get_version_num() == 7 && id.get_variant() == uuid::Variant::RFC4122)
}

/// Whether the store that claimed `owner` is closed: its file is gone, or
/// nobody holds it locked.
fn owner_is_closed(state_dir: &Path, owner: &str) -> bool {
    if !is_owner_id(owner) {
        return true;
    }
    match OpenOptions::new()
        .write(true)
        .open(owner_path(state_dir, owner))
    {
        // Closing the file releases the lock taken to tell.
        Ok(file) => file.try_lock_exclusive().is_ok(),
        Err(err) => err.kind() == io::ErrorKind::NotFound,
    }
}

/// [`owner_is_closed`], removing a closed store's file. Under the journal
/// lock only, under which every claim is made, so a claim being made is
/// never taken for a closed one.
fn owner_is_gone(state_dir: &Path, owner: &str) -> bool {
    if !owner_is_closed(state_dir, owner) {
        return false;
    }
    if is_owner_id(owner) {
        let _ = fs::remove_file(owner_path(state_dir, owner));
    }
    true
}
