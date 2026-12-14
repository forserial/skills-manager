//! What the audit log records and keeps (sm-2eo.2). Fork-only.
//!
//! Rows come in two kinds. Results of updates and checks repeat with every
//! batch and round: the high-volume kind. Installs, removals, deployments,
//! preset changes, backups, restores and settings changes are the rare kind,
//! and they are the history worth keeping. Every insert prunes each kind
//! against its own limit, so high-volume rows can never push out a rare one,
//! and the table stays bounded by the sum of the two limits.
//!
//! An update writes a row only when something happened: nothing for an
//! update that changed nothing and holds nothing, and one row per hold. A
//! hold is the same hold while the source and full remote revision the
//! attempt decided against, the outcome, its reason and every path it holds
//! over stay the same. The hold each skill is in lives in the `settings`
//! table, so pruning cannot forget it and another process sees it; only a
//! digest of it is kept there, never the source URL, which can carry a
//! token. It ends when an update finishes any other way, and when the skill
//! is pinned or unpinned, its held merge aborted, its source changed, its
//! library conflict resolved, a library sync changed it, or the skill was
//! removed or installed again, by whoever deletes its row: the next hold
//! after that is news. A sync that changed nothing ends no hold.
//!
//! An attempt decides its outcome under the repo lock but writes its row
//! later, after work off the lock. So each decision and each owner action
//! takes the next epoch of its skill, and the hold a skill is in records the
//! epoch that left it there. An update settles the skill's hold as it
//! decides, in decision order, and keeps the row it decided on as an intent
//! in the same transaction, before it changes anything ([`reserve`]): its
//! final row only takes that one's place, so two attempts that meet one hold
//! write one row whatever order they finish in, and the app stopping before
//! the row is written does not lose it. A row settled when it is written
//! instead, as a failure's, is out of date if its attempt started before
//! the epoch that left the skill's hold: it is written if it was news then,
//! but it changes the skill's hold no longer, so a slow attempt can neither
//! end a newer hold nor bring back one an owner ended.
//!
//! Off the lock, an attempt can find a better reason for its hold than the
//! one it decided on. Each stay of a skill in one hold is an episode, which
//! keeps what its rows say in the order its attempts decided: an attempt's
//! final row is news only if no row written of the decision just before or
//! just after its own says the same ([`publish`]). Whatever order they are
//! written in, the rows tell each reason found where it changes, and an
//! attempt that finds the newest decision's reason again writes none. Once
//! the episode is over, only the attempt that began it still writes its
//! row, unless a later attempt's row written before it said the same.
//!
//! A pull ends the holds of the skills whose library folders it changed,
//! on every route that pulls ([`HeldBeforePull`]).
//!
//! Every row's detail is cut free of URL credentials, query strings and
//! fragments, and of the user of git's scp-like addresses, before it is
//! journaled or written.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::OnceLock;

use regex::Regex;
use rusqlite::types::Value;
use rusqlite::{params, params_from_iter, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::commands::skills::{
    AttemptedSource, PendingRemoval, ReimportSkillResult, UpdateSkillResult,
};
use crate::core::audit_log::{
    self, AppliedUpdate, AuditDraft, DecidedAt, EpisodeRow, HoldMark, Reserved,
};
use crate::core::backup_health;
use crate::core::baseline::{OverwriteReason, PendingOverwrite};
use crate::core::merge::MergeSummary;
use crate::core::skill_store::SkillStore;
use crate::core::skill_update_merge::MergeConflict;
use crate::core::update_outcome::UpdateOutcome;

/// Rows of the high-volume kind kept, newest first.
pub const HIGH_VOLUME_ROWS: i64 = 5_000;
/// Rows of the rare kind kept, newest first.
pub const RARE_ROWS: i64 = 5_000;
/// The most rows the table holds once both kinds are pruned.
pub const MAX_ROWS: i64 = HIGH_VOLUME_ROWS + RARE_ROWS;

/// Actions that record the result of an update or a check. Every other
/// action is a rare event. A "merge" row is written only by an update.
const HIGH_VOLUME_ACTIONS: &[&str] = &["update", "check", "merge"];

/// Actions that change a skill's library files outside an update: they end
/// the hold of the skill they name. A library sync ends the holds of the
/// skills it changed itself ([`end_holds_for`]).
const HOLD_ENDING_ACTIONS: &[&str] = &["resolve_conflict"];

/// Prefix of the `settings` key holding the hold a skill is in.
const ACTIVE_HOLD_KEY_PREFIX: &str = "audit_active_hold:";

/// Prefix of the `settings` key holding the last epoch a skill handed out.
/// It outlives the skill's row, so an attempt that decided before the skill
/// was deleted stays out of date for one brought back under its id.
const HOLD_EPOCH_KEY_PREFIX: &str = "audit_hold_epoch:";

/// The hold a skill is in, as the `settings` table keeps it.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(default)]
struct HoldSlot {
    /// The SHA-256 digest of the hold's identity as its attempts decide it;
    /// `None` between holds.
    hold: Option<String>,
    /// The epoch of the decision or owner action that left `hold`.
    epoch: u64,
    /// The episode `hold` is: the epoch of the decision that began it.
    episode: u64,
    /// What the episode's rows written so far hold the skill as, by the
    /// epochs of their decisions, oldest first ([`HoldSlot::settle_row`]).
    /// Empty until one of them is written.
    runs: Vec<PublishedRun>,
    /// The epochs of the attempts that met the episode and have not written
    /// their rows yet ([`reserve`]). One that never does stays until the
    /// episode ends: it only keeps the runs on either side of it apart.
    awaited: Vec<u64>,
    /// The intent of the attempt that began the episode, until a row of the
    /// episode is written.
    opened_by: Option<String>,
    /// The identity the episode's rows hold the skill as, in a slot kept
    /// before `runs`: read only to give it its runs ([`hold_slot`]).
    #[serde(skip_serializing)]
    published: Option<String>,
    /// The epoch of the decision whose row set `published`.
    #[serde(skip_serializing)]
    published_epoch: u64,
    /// The held outcome `hold` is, as the row of the decision that left it
    /// named it: `held_removals`, `held_overwrites` or `held_merge_conflict`.
    /// An identity is one outcome, so it holds for the slot's whole `hold`.
    /// `None` in a slot kept before slots named it (sm-2eo.7).
    #[serde(skip_serializing_if = "Option::is_none")]
    held_as: Option<String>,
}

/// Decisions of a hold episode whose rows, written, hold its skill as
/// `identity`: from the one at `start_epoch` to the one at `end_epoch`, with
/// no row of another identity between them, written or still awaited.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PublishedRun {
    start_epoch: u64,
    end_epoch: u64,
    identity: String,
}

impl PublishedRun {
    /// The run of the one row of the decision at `epoch`.
    fn at(epoch: u64, identity: &str) -> Self {
        Self {
            start_epoch: epoch,
            end_epoch: epoch,
            identity: identity.to_string(),
        }
    }
}

impl HoldSlot {
    /// The slot once a decision or owner action at `epoch` leaves its skill
    /// in `hold` (`None`: in none). The hold it is in already stays the same
    /// episode; any other begins one, whose rows hold the skill as `hold`
    /// from `epoch` on, as the row written with the decision does.
    fn moved_on(&self, hold: Option<String>, epoch: u64) -> Self {
        match hold {
            Some(identity) if self.hold.as_ref() == Some(&identity) => Self {
                epoch,
                ..self.clone()
            },
            Some(identity) => Self {
                runs: vec![PublishedRun::at(epoch, &identity)],
                hold: Some(identity),
                epoch,
                episode: epoch,
                ..Self::default()
            },
            None => Self {
                epoch,
                ..Self::default()
            },
        }
    }

    /// The episode this slot just began, opened by an attempt that kept its
    /// row as the intent `key`: none of the episode's rows is written yet,
    /// so they say nothing until one is ([`settle_episode_row`]).
    fn opened_by_intent(mut self, key: &str) -> Self {
        self.runs.clear();
        self.opened_by = Some(key.to_string());
        self
    }

    /// Whether the skill is still in the hold episode `episode`.
    fn in_episode(&self, episode: u64) -> bool {
        self.hold.is_some() && self.episode == episode
    }

    /// Settle the row of the decision at `epoch`, holding the skill as
    /// `identity`, among the episode's rows written, and say whether it is
    /// news: it is unless the row written of the decision just before or
    /// just after its own holds the skill as `identity` too. A decision
    /// whose row was settled already changes nothing.
    fn settle_row(&mut self, epoch: u64, identity: &str) -> bool {
        self.awaited.retain(|&awaited| awaited != epoch);
        let at = self.runs.partition_point(|run| run.end_epoch < epoch);
        let settled_already = self
            .runs
            .get(at)
            .is_some_and(|run| run.start_epoch <= epoch);
        if settled_already {
            return false;
        }
        let before = at.checked_sub(1).and_then(|before| self.runs.get(before));
        let news = ![before, self.runs.get(at)]
            .into_iter()
            .flatten()
            .any(|run| run.identity == identity);
        self.runs.insert(at, PublishedRun::at(epoch, identity));
        self.join_next(at);
        if let Some(before) = at.checked_sub(1) {
            self.join_next(before);
        }
        news
    }

    /// Join the run at `at` with the next one when both hold the skill as
    /// one identity and no row still awaited lies between them.
    fn join_next(&mut self, at: usize) {
        let (Some(run), Some(next)) = (self.runs.get(at), self.runs.get(at + 1)) else {
            return;
        };
        let joins = run.identity == next.identity
            && !self
                .awaited
                .iter()
                .any(|&epoch| run.end_epoch < epoch && epoch < next.start_epoch);
        if joins {
            let next = self.runs.remove(at + 1);
            self.runs[at].end_epoch = next.end_epoch;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowKind {
    HighVolume,
    Rare,
}

impl RowKind {
    fn limit(self) -> i64 {
        match self {
            Self::HighVolume => HIGH_VOLUME_ROWS,
            Self::Rare => RARE_ROWS,
        }
    }
}

/// Write `draft` inside `conn`'s open transaction as this policy says: not
/// at all when it repeats the hold its skill is in, and with both kinds
/// pruned after it.
pub(crate) fn write(conn: &Connection, ts: i64, draft: &AuditDraft) -> rusqlite::Result<()> {
    if !settle_holds(conn, draft)? {
        return Ok(());
    }
    conn.execute(
        "INSERT INTO audit_log (ts, action, skill_id, skill_name, tool, success, detail)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            ts,
            draft.action,
            draft.skill_id,
            draft.skill_name,
            draft.tool,
            draft.success as i32,
            draft.detail.as_deref().map(sanitize_detail),
        ],
    )?;
    // Best effort: a prune that fails leaves the row written.
    let _ = prune(conn);
    Ok(())
}

/// Take the next epoch of `skill_id` for an update attempt, with the hold the
/// skill is in, when the attempt starts: a failure it reports later is
/// settled as of then. Best effort: `None` when the database does not
/// answer, and the attempt's entry is then settled as of its writing.
pub fn decide(store: &SkillStore, skill_id: &str) -> Option<DecidedAt> {
    store
        .in_write_transaction(|conn| {
            Ok(DecidedAt {
                epoch: issue_epoch(conn, skill_id)?,
                hold: hold_slot(conn, skill_id)?.hold,
                reserved: None,
            })
        })
        .ok()
}

/// Settle the hold of `skill_id` as an update attempt decides its outcome,
/// under the repo lock and before it changes anything for the skill, and
/// keep `row`, the row that outcome deserves (`None` for none), as an intent
/// in the same transaction; `applied` says what an update that replaces the
/// skill's folder puts there. A hold the skill is in already is not news:
/// it keeps no intent, but the hold moves on to this decision, and the
/// attempt's final row is written only if it changes what the hold's rows
/// say ([`Reserved::Confirming`]). The attempt's final row takes the
/// intent's place ([`publish`]); should the app stop first, the next store
/// to open the library writes it. An error means nothing was kept or
/// settled, and the attempt must stop before it changes anything.
pub fn reserve(
    store: &SkillStore,
    skill_id: &str,
    row: Option<AuditDraft>,
    applied: Option<AppliedUpdate>,
) -> anyhow::Result<DecidedAt> {
    // Claimed first: the claim takes the journal lock, which comes before
    // the connection.
    let owner = match &row {
        Some(_) => Some(store.audit_owner.claim(store.state_dir())?),
        None => None,
    };
    let mut conn = store
        .conn
        .lock()
        .map_err(|_| anyhow::anyhow!("the database connection is poisoned"))?;
    if !conn.is_autocommit() {
        // Its rollback would take the intent the attempt relies on.
        anyhow::bail!("a transaction is open on the database: the audit row cannot be kept");
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if let Some(applied) = &applied {
        // This update is to replace the folder an earlier one may have put
        // there: that one's row is known to be true before it does.
        audit_log::latch_landed(&tx, store.state_dir(), owner.as_deref(), &applied.skill_dir)?;
    }
    let epoch = issue_epoch(&tx, skill_id)?;
    let slot = hold_slot(&tx, skill_id)?;
    let identity = row.as_ref().and_then(|row| match &row.hold {
        HoldMark::Holds(identity) => Some(identity.clone()),
        _ => None,
    });
    let met_again = identity.is_some() && slot.hold == identity;
    let mut moved = slot.moved_on(identity, epoch);
    moved.held_as = named_hold(moved.held_as, met_again, row.as_ref().and_then(held_as));
    let reserved = match (row, owner) {
        (Some(_), _) if met_again => {
            // Its row is settled among the episode's by this epoch, later.
            moved.awaited.push(epoch);
            Reserved::Confirming {
                episode: moved.episode,
            }
        }
        (Some(row), Some(owner)) => {
            // A hold not met again begins an episode, with this row first.
            let opens = moved.hold.clone().map(|identity| EpisodeRow {
                episode: moved.episode,
                epoch,
                identity,
            });
            let begins_episode = opens.is_some();
            let key = audit_log::insert_intent(&tx, &owner, row, applied, opens)?;
            if begins_episode {
                moved = moved.opened_by_intent(&key);
            }
            Reserved::Intent {
                key,
                episode: moved.episode,
            }
        }
        _ => Reserved::NoRow,
    };
    set_hold_slot(&tx, skill_id, &moved)?;
    tx.commit()?;
    Ok(DecidedAt {
        epoch,
        hold: slot.hold,
        reserved: Some(reserved),
    })
}

/// Write the final row of an attempt that reserved its row when it decided
/// ([`reserve`]): `row`, refined off the lock since, or the reserved one
/// itself when its last word is no row, in the place of the intent it kept.
/// An attempt that met the hold episode its skill was in kept none. While
/// the episode is the skill's, either row is written only if it is news
/// among the episode's rows ([`settle_episode_row`]). After, the row of the
/// attempt that began the episode is written unless a later attempt's row,
/// written first, said the same, and an attempt that met it writes none. An
/// attempt that reserved no row writes none. Best effort: a row kept as an
/// intent and not written now is written once this store is closed.
pub fn publish(store: &SkillStore, decided: &DecidedAt, row: Option<AuditDraft>) {
    match &decided.reserved {
        Some(Reserved::Intent { key, episode }) => {
            let row = row.map(|row| in_episode(row, *episode, decided.epoch, HoldMark::Begins));
            if let Err(err) = audit_log::publish(store, key, row) {
                log::warn!("audit row not written yet, kept until this store closes: {err:#}");
            }
        }
        Some(Reserved::Confirming { episode }) => {
            let Some(row) = row.filter(|row| matches!(row.hold, HoldMark::Holds(_))) else {
                return;
            };
            let row = in_episode(row, *episode, decided.epoch, HoldMark::Confirms);
            if let Err(err) = audit_log::record(store, row) {
                log::warn!("audit row of a hold whose reason changed not written: {err:#}");
            }
        }
        Some(Reserved::NoRow) | None => {}
    }
}

/// `row`, the final row of an attempt that decided at `epoch` in the hold
/// episode `episode`: what it holds the skill as, as `mark` says it of that
/// episode. A row that is no hold settles none.
fn in_episode(
    mut row: AuditDraft,
    episode: u64,
    epoch: u64,
    mark: fn(EpisodeRow) -> HoldMark,
) -> AuditDraft {
    row.hold = match row.hold {
        HoldMark::Holds(identity) => mark(EpisodeRow {
            episode,
            epoch,
            identity,
        }),
        _ => HoldMark::Unrelated,
    };
    row.decided_at = None;
    row
}

/// Witness that the folder an attempt that reserved its row at `decided`
/// puts in place has landed: its row is true from now on, whatever replaces
/// that folder later. Call right after the folder is swapped in. Best
/// effort: should it fail, the next update into the folder, or the next
/// store to settle the row, tells from the folder itself.
pub fn note_landed(store: &SkillStore, decided: &DecidedAt) {
    if let Some(Reserved::Intent { key, .. }) = &decided.reserved {
        if let Err(err) = audit_log::note_landed(store, key) {
            log::warn!("could not note that an update's files landed: {err:#}");
        }
    }
}

/// Undo what an attempt at `skill_id` that failed after it reserved its row
/// settled when it decided at `decided`: its row is written only if it
/// reports an update whose files landed, and the hold it left ends, unless
/// a newer decision or owner action moved it on. The failure the attempt
/// reports stands for the rest. Best effort.
pub fn abandon(store: &SkillStore, skill_id: &str, decided: &DecidedAt) {
    if let Some(Reserved::Intent { key, .. }) = &decided.reserved {
        if let Err(err) = audit_log::settle_failed_attempt(store, key) {
            log::warn!("audit row of a failed update kept until this store closes: {err:#}");
        }
    }
    let _ = store.in_write_transaction(|conn| {
        let slot = hold_slot(conn, skill_id)?;
        if slot.epoch == decided.epoch && slot.hold.is_some() {
            set_hold_slot(conn, skill_id, &slot.moved_on(None, slot.epoch))?;
        }
        Ok(())
    });
}

/// End the hold `skill_id` is in, writing no row: an owner's action, taken
/// now. Best effort, like every audit write.
pub fn end_hold(store: &SkillStore, skill_id: &str) {
    let _ = store.in_write_transaction(|conn| end_active_hold(conn, skill_id));
}

/// End the hold of `skill_id` for an update attempt that decided at
/// `decided` and changed nothing, writing no row. Best effort.
pub fn end_hold_as_decided(store: &SkillStore, skill_id: &str, decided: Option<&DecidedAt>) {
    let _ =
        store.in_write_transaction(|conn| settle(conn, skill_id, &HoldMark::Ends, None, decided));
}

/// End the holds of `skill_ids`, as one owner action taken now: what a
/// library sync does for the skills it changed. Best effort.
pub fn end_holds_for<'a>(store: &SkillStore, skill_ids: impl IntoIterator<Item = &'a str>) {
    let _ = store.in_write_transaction(|conn| {
        for skill_id in skill_ids {
            end_active_hold(conn, skill_id)?;
        }
        Ok(())
    });
}

/// `detail` as it may be kept: free of URL credentials, of the query and
/// fragment of any URL, and of the user, query and fragment of git's
/// scp-like `[user@]host:path` form, which [`backup_health::sanitize`] keeps
/// the path of. Scp-like addresses are scrubbed before and after it, so
/// none survives whatever it leaves.
pub(crate) fn sanitize_detail(detail: &str) -> String {
    let scrubbed = scrub_scp_addresses(detail);
    scrub_scp_addresses(&backup_health::sanitize(&scrubbed))
}

/// `text` with every scp-like `[user@]host:path` in it cut down to its host
/// and path, without its user, query and fragment. The host is a bracketed
/// IPv6 literal, interface zone included, or a name; without a user, a name
/// of two characters or more, so a Windows drive (`C:\`) is none. The path
/// starts right after the colon and an optional slash, with neither a colon,
/// a slash nor a backslash, so `scheme://`, `a::b` and `C:\` are none.
fn scrub_scp_addresses(text: &str) -> String {
    static SCP_ADDRESS: OnceLock<Regex> = OnceLock::new();
    let scp_address = SCP_ADDRESS.get_or_init(|| {
        Regex::new(concat!(
            // Where a word starts.
            r#"(?m)(?P<start>^|[\s'"(\[=,])"#,
            // A user, cut, and the host it is at.
            r#"(?:[^\s'"<>@:/\\\[\]]+@"#,
            r#"(?P<host_of_user>\[[0-9A-Za-z:%._\-]+\]|[A-Za-z0-9][A-Za-z0-9._\-]*)"#,
            // Or a host alone.
            r#"|(?P<host>\[[0-9A-Za-z:%._\-]+\]|[A-Za-z0-9][A-Za-z0-9._\-]+))"#,
            // The path.
            r#"(?P<path>:/?[^\s'"<>?#:/\\][^\s'"<>?#]*)"#,
            // The query and fragment, cut.
            r#"(?:[?#][^\s'"<>]*)?"#,
        ))
        .unwrap()
    });
    scp_address
        .replace_all(text, "${start}${host_of_user}${host}${path}")
        .into_owned()
}

// ── what a pull changed ──

/// The skills in a hold as a pull is about to run, each with what its
/// library folder holds then: a pull ends the holds of the skills it
/// changes, and only theirs (sm-2eo.2). Taken under the repo lock before
/// the pull and settled after its reindex, on every route that pulls
/// ([`crate::commands::git_backup::pull_and_reconcile_unlocked`]).
pub(crate) struct HeldBeforePull(Vec<(String, Option<String>)>);

impl HeldBeforePull {
    pub(crate) fn snapshot(store: &SkillStore) -> Self {
        let held = held_skill_ids(store).unwrap_or_default();
        Self(
            held.into_iter()
                .map(|skill_id| {
                    let contents = folder_contents(store, &skill_id);
                    (skill_id, contents)
                })
                .collect(),
        )
    }

    /// End the hold of every skill in it that the pull changed: one its
    /// `summary` says the merge took from the remote, kept local over a
    /// conflicting remote one or left in conflict, and one whose library
    /// folder holds something else now, or is gone with the skill. Best
    /// effort.
    pub(crate) fn end_holds_it_changed(self, store: &SkillStore, summary: Option<&MergeSummary>) {
        let mut named: BTreeSet<&str> = BTreeSet::new();
        if let Some(summary) = summary {
            named.extend(summary.updated.iter().map(|skill| skill.skill_id.as_str()));
            named.extend(summary.kept_local.iter().map(String::as_str));
            named.extend(summary.new_conflicts.iter().map(String::as_str));
        }
        // Read before the holds are ended: that holds the connection.
        let changed: Vec<&str> = self
            .0
            .iter()
            .filter(|(skill_id, before)| {
                named.contains(skill_id.as_str()) || folder_contents(store, skill_id) != *before
            })
            .map(|(skill_id, _)| skill_id.as_str())
            .collect();
        end_holds_for(store, changed);
    }
}

/// The skills in a hold.
fn held_skill_ids(store: &SkillStore) -> anyhow::Result<Vec<String>> {
    let conn = store
        .conn
        .lock()
        .map_err(|_| anyhow::anyhow!("the database connection is poisoned"))?;
    let mut stmt = conn.prepare("SELECT key, value FROM settings WHERE substr(key, 1, ?2) = ?1")?;
    let rows = stmt.query_map(
        params![ACTIVE_HOLD_KEY_PREFIX, ACTIVE_HOLD_KEY_PREFIX.len()],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
    )?;
    let mut held = Vec::new();
    for row in rows {
        let (key, value) = row?;
        let slot: HoldSlot = serde_json::from_str(&value).unwrap_or_default();
        if slot.hold.is_some() {
            held.push(key[ACTIVE_HOLD_KEY_PREFIX.len()..].to_string());
        }
    }
    Ok(held)
}

/// What the library folder of `skill_id` holds, as its content hash: `None`
/// once the skill or its folder is gone.
fn folder_contents(store: &SkillStore, skill_id: &str) -> Option<String> {
    let skill = store.get_skill_by_id(skill_id).ok().flatten()?;
    crate::core::content_hash::hash_directory(Path::new(&skill.central_path)).ok()
}

/// End the hold of `skill_id` inside `conn`'s open transaction, as an action
/// taken now. A skill no attempt ever decided for has no hold to end.
pub(crate) fn end_active_hold(conn: &Connection, skill_id: &str) -> rusqlite::Result<()> {
    if read_setting(conn, &hold_epoch_key(skill_id))?.is_none() {
        return Ok(());
    }
    let epoch = issue_epoch(conn, skill_id)?;
    let slot = HoldSlot {
        epoch,
        ..HoldSlot::default()
    };
    set_hold_slot(conn, skill_id, &slot)
}

/// Settle what `draft` says about holds, and say whether its row is news.
fn settle_holds(conn: &Connection, draft: &AuditDraft) -> rusqlite::Result<bool> {
    let Some(skill_id) = &draft.skill_id else {
        return Ok(true);
    };
    if HOLD_ENDING_ACTIONS.contains(&draft.action.as_str()) {
        end_active_hold(conn, skill_id)?;
        return Ok(true);
    }
    settle(
        conn,
        skill_id,
        &draft.hold,
        held_as(draft),
        draft.decided_at.as_ref(),
    )
}

/// The held outcome `row` names, for a row that holds its skill.
fn held_as(row: &AuditDraft) -> Option<String> {
    match row.hold {
        HoldMark::Holds(_) => held_outcome_named(row.detail.as_deref()?).map(wire_name),
        _ => None,
    }
}

/// Apply `mark` to the hold of `skill_id` for an attempt that decided at
/// `decided` (now, when `None`), with `held_as` the held outcome its row
/// names, and say whether the row it comes with is
/// news: a hold the skill is in already is not, though meeting it again
/// moves it on to this attempt's epoch. An attempt that decided before the
/// epoch that left the skill's hold changes nothing, and its hold is news
/// only if it was when the attempt decided and is not the one the skill is
/// in. The same goes for a skill no longer in the library. The final row of
/// an attempt that settled its hold as it decided is settled as a row of its
/// hold episode ([`settle_episode_row`]).
fn settle(
    conn: &Connection,
    skill_id: &str,
    mark: &HoldMark,
    held_as: Option<String>,
    decided: Option<&DecidedAt>,
) -> rusqlite::Result<bool> {
    let identity = match mark {
        HoldMark::Unrelated => return Ok(true),
        HoldMark::Begins(row) => return settle_episode_row(conn, skill_id, row, true),
        HoldMark::Confirms(row) => return settle_episode_row(conn, skill_id, row, false),
        HoldMark::Holds(identity) => Some(identity.as_str()),
        HoldMark::Ends => None,
    };
    let news_when_decided =
        identity.is_none() || decided.map_or(true, |d| d.hold.as_deref() != identity);
    if !skill_exists(conn, skill_id)? {
        return Ok(news_when_decided);
    }
    let slot = hold_slot(conn, skill_id)?;
    let met_again = identity.is_some() && slot.hold.as_deref() == identity;
    let epoch = match decided {
        Some(decided) => decided.epoch,
        None => issue_epoch(conn, skill_id)?,
    };
    if epoch < slot.epoch {
        return Ok(news_when_decided && !met_again);
    }
    let mut moved = slot.moved_on(identity.map(str::to_string), epoch);
    moved.held_as = named_hold(moved.held_as, met_again, held_as);
    set_hold_slot(conn, skill_id, &moved)?;
    Ok(!met_again)
}

/// The held outcome a slot names once a row naming `row_held_as` settles
/// it. A hold met again keeps the outcome its slot names, and a slot kept
/// before slots named it learns it from the row (sm-2eo.7).
fn named_hold(
    slot_held_as: Option<String>,
    met_again: bool,
    row_held_as: Option<String>,
) -> Option<String> {
    if met_again {
        slot_held_as.or(row_held_as)
    } else {
        row_held_as
    }
}

/// Settle `row`, the final row of an attempt in a hold episode, and say
/// whether it is news. While the episode is its skill's, the episode's rows
/// decide, in the order their attempts decided ([`HoldSlot::settle_row`]).
/// The first of them written, if a later attempt's, is noted in the intent
/// of the attempt that began the episode ([`audit_log::supersede_intent`]).
/// Once the episode is over, the row of the attempt that `began` it is
/// news, in its intent's place, and a later attempt's is not.
fn settle_episode_row(
    conn: &Connection,
    skill_id: &str,
    row: &EpisodeRow,
    began: bool,
) -> rusqlite::Result<bool> {
    let mut slot = hold_slot(conn, skill_id)?;
    if !slot.in_episode(row.episode) {
        return Ok(began);
    }
    let news = slot.settle_row(row.epoch, &row.identity);
    // The episode's first row is written now: a later attempt's is noted in
    // the intent that began it.
    if let Some(opened_by) = slot.opened_by.take() {
        if !began {
            audit_log::supersede_intent(conn, &opened_by, &row.identity)?;
        }
    }
    set_hold_slot(conn, skill_id, &slot)?;
    Ok(news)
}

/// The skills an update attempt left in a hold, manual or automatic, each
/// with the held outcome the hold's own episode named: `None` for a hold
/// kept before holds named it, or whose record cannot be read, which is held
/// all the same (sm-2eo.7). Reads only; a database that does not answer is
/// an error, never a library with no holds.
pub(crate) fn active_holds(
    store: &SkillStore,
) -> Result<std::collections::BTreeMap<String, Option<UpdateOutcome>>, crate::core::error::AppError>
{
    let conn = store
        .conn
        .lock()
        .map_err(|_| crate::core::error::AppError::db("the database connection is poisoned"))?;
    read_active_holds(&conn).map_err(crate::core::error::AppError::db)
}

fn read_active_holds(
    conn: &Connection,
) -> rusqlite::Result<std::collections::BTreeMap<String, Option<UpdateOutcome>>> {
    let mut slots = conn.prepare("SELECT key, value FROM settings WHERE substr(key, 1, ?2) = ?1")?;
    let rows = slots.query_map(
        params![ACTIVE_HOLD_KEY_PREFIX, ACTIVE_HOLD_KEY_PREFIX.len() as i64],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
    )?;
    let mut holds = std::collections::BTreeMap::new();
    for row in rows {
        let (key, value) = row?;
        let Some(skill_id) = key.strip_prefix(ACTIVE_HOLD_KEY_PREFIX) else {
            continue;
        };
        let held_as = match serde_json::from_str::<HoldSlot>(&value) {
            Ok(slot) if slot.hold.is_none() => continue,
            Ok(slot) => slot.held_as.as_deref().and_then(held_outcome_called),
            Err(_) => None,
        };
        holds.insert(skill_id.to_string(), held_as);
    }
    Ok(holds)
}

/// The held outcome whose wire name is `name`.
fn held_outcome_called(name: &str) -> Option<UpdateOutcome> {
    HELD_OUTCOMES
        .into_iter()
        .find(|outcome| wire_name(outcome) == name)
}

const HELD_OUTCOMES: [UpdateOutcome; 3] = [
    UpdateOutcome::HeldRemovals,
    UpdateOutcome::HeldOverwrites,
    UpdateOutcome::HeldMergeConflict,
];

/// The held outcome a hold row's detail names: `<source>; <outcome> — …`.
fn held_outcome_named(detail: &str) -> Option<UpdateOutcome> {
    HELD_OUTCOMES.into_iter().find(|outcome| {
        let name = wire_name(outcome);
        detail
            .split("; ")
            .any(|part| part == name || part.starts_with(&format!("{name} ")))
    })
}

/// Whether `skill_id` is still in the hold episode `episode`.
pub(crate) fn in_hold_episode(
    conn: &Connection,
    skill_id: &str,
    episode: u64,
) -> rusqlite::Result<bool> {
    Ok(hold_slot(conn, skill_id)?.in_episode(episode))
}

fn skill_exists(conn: &Connection, skill_id: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM skills WHERE id = ?1)",
        params![skill_id],
        |row| row.get(0),
    )
}

fn active_hold_key(skill_id: &str) -> String {
    format!("{ACTIVE_HOLD_KEY_PREFIX}{skill_id}")
}

fn hold_epoch_key(skill_id: &str) -> String {
    format!("{HOLD_EPOCH_KEY_PREFIX}{skill_id}")
}

fn read_setting(conn: &Connection, key: &str) -> rusqlite::Result<Option<String>> {
    conn.query_row(
        "SELECT value FROM settings WHERE key = ?1",
        params![key],
        |row| row.get(0),
    )
    .optional()
}

fn write_setting(conn: &Connection, key: &str, value: &str) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO settings (key, value) VALUES (?1, ?2)",
        params![key, value],
    )?;
    Ok(())
}

/// Hand out the next epoch of `skill_id`.
fn issue_epoch(conn: &Connection, skill_id: &str) -> rusqlite::Result<u64> {
    let key = hold_epoch_key(skill_id);
    let last = read_setting(conn, &key)?.and_then(|value| value.parse::<u64>().ok());
    let epoch = last.unwrap_or(0) + 1;
    write_setting(conn, &key, &epoch.to_string())?;
    Ok(epoch)
}

/// The hold `skill_id` is in. A value that does not read as one is none.
/// A slot kept before runs has its episode's rows hold the skill as it says
/// they do. One kept before hold episodes, all of episode 0, has them hold
/// the skill as its hold: each was written as its attempt decided.
fn hold_slot(conn: &Connection, skill_id: &str) -> rusqlite::Result<HoldSlot> {
    let value = read_setting(conn, &active_hold_key(skill_id))?;
    let mut slot: HoldSlot = value
        .and_then(|value| serde_json::from_str(&value).ok())
        .unwrap_or_default();
    if slot.runs.is_empty() {
        let published = match slot.published.take() {
            Some(identity) => Some((slot.published_epoch, identity)),
            None if slot.episode == 0 => slot.hold.clone().map(|hold| (slot.epoch, hold)),
            None => None,
        };
        slot.runs
            .extend(published.map(|(epoch, identity)| PublishedRun::at(epoch, &identity)));
    }
    Ok(slot)
}

fn set_hold_slot(conn: &Connection, skill_id: &str, slot: &HoldSlot) -> rusqlite::Result<()> {
    let value = serde_json::to_string(slot).unwrap_or_default();
    write_setting(conn, &active_hold_key(skill_id), &value)
}

/// Delete the oldest rows of each kind beyond its limit. Both kinds are
/// pruned on every insert, so a table written before they were kept apart is
/// within bounds after its first new row.
fn prune(conn: &Connection) -> rusqlite::Result<()> {
    for kind in [RowKind::HighVolume, RowKind::Rare] {
        prune_kind(conn, kind)?;
    }
    Ok(())
}

fn prune_kind(conn: &Connection, kind: RowKind) -> rusqlite::Result<usize> {
    let membership = match kind {
        RowKind::HighVolume => "IN",
        RowKind::Rare => "NOT IN",
    };
    let placeholders = vec!["?"; HIGH_VOLUME_ACTIONS.len()].join(", ");
    let sql = format!(
        "DELETE FROM audit_log WHERE id IN (
             SELECT id FROM audit_log WHERE action {membership} ({placeholders})
             ORDER BY id DESC LIMIT -1 OFFSET ?
         )"
    );
    let mut values: Vec<Value> = HIGH_VOLUME_ACTIONS
        .iter()
        .map(|action| Value::Text(action.to_string()))
        .collect();
    values.push(Value::Integer(kind.limit()));
    conn.execute(&sql, params_from_iter(values))
}

/// The row a git update's result deserves, or `None` when it changed nothing
/// and holds nothing. A hold names its outcome, what it holds and the remote
/// revision it holds at; every other row ends the skill's hold.
pub fn update_entry(source_label: &str, result: &UpdateSkillResult) -> Option<AuditDraft> {
    let skill = &result.skill;
    let draft = AuditDraft::new("update").skill(skill.id.clone(), skill.name.clone());
    let outcome = UpdateOutcome::from_git_update(result);
    if outcome == UpdateOutcome::Unchanged {
        return None;
    }
    if is_hold(outcome) {
        let held_over = HeldOver {
            removals: &result.pending_removals,
            overwrites: &result.pending_overwrites,
            conflicts: result
                .merge
                .as_ref()
                .map_or(&[], |merge| merge.conflicts.as_slice()),
        };
        let identity = hold_identity(
            &result.attempted,
            outcome,
            result.overwrite_reason,
            &held_over,
        );
        let detail = format!(
            "{source_label}; {}; remote {}",
            describe_hold(outcome, result),
            held_revision(result)
        );
        return Some(draft.detail(detail).ok().holds(identity));
    }
    let draft = match outcome {
        UpdateOutcome::SourceGone | UpdateOutcome::SourceUnreachable => {
            let state = format!("{source_label}; {}", skill.update_status);
            match &skill.last_check_error {
                Some(error) => draft.fail(format!("{state}; {error}")),
                None => draft.detail(state).ok(),
            }
        }
        _ => draft
            .detail(format!("{source_label}; {}", wire_name(outcome)))
            .ok(),
    };
    Some(draft.ends_hold())
}

/// The row a local skill's re-import deserves, or `None` when its source
/// matched the library copy and nothing changed.
pub fn reimport_entry(result: &ReimportSkillResult) -> Option<AuditDraft> {
    let skill = &result.skill;
    let draft = AuditDraft::new("update").skill(skill.id.clone(), skill.name.clone());
    let outcome = UpdateOutcome::from_reimport(result);
    match outcome {
        UpdateOutcome::Unchanged => None,
        UpdateOutcome::HeldRemovals => {
            let held_over = HeldOver {
                removals: &result.pending_removals,
                overwrites: &[],
                conflicts: &[],
            };
            let identity = hold_identity(&result.attempted, outcome, None, &held_over);
            let detail = format!(
                "local; {} — would remove {} path(s)",
                wire_name(outcome),
                result.pending_removals.len()
            );
            Some(draft.detail(detail).ok().holds(identity))
        }
        _ => Some(
            draft
                .detail(format!("local; {}", wire_name(outcome)))
                .ok()
                .ends_hold(),
        ),
    }
}

fn is_hold(outcome: UpdateOutcome) -> bool {
    matches!(
        outcome,
        UpdateOutcome::HeldRemovals
            | UpdateOutcome::HeldOverwrites
            | UpdateOutcome::HeldMergeConflict
    )
}

/// Every path a hold is over.
struct HeldOver<'a> {
    removals: &'a [PendingRemoval],
    overwrites: &'a [PendingOverwrite],
    conflicts: &'a [MergeConflict],
}

impl HeldOver<'_> {
    /// SHA-256 over every path with what holds it and where, sorted so the
    /// same paths always give the same digest.
    fn digest(&self) -> String {
        let mut paths: Vec<[String; 3]> = Vec::new();
        paths.extend(self.removals.iter().map(|removal| {
            [
                "removal".to_string(),
                removal.location.clone(),
                removal.path.clone(),
            ]
        }));
        paths.extend(self.overwrites.iter().map(|overwrite| {
            [
                "overwrite".to_string(),
                overwrite.location.clone(),
                overwrite.path.clone(),
            ]
        }));
        paths.extend(self.conflicts.iter().map(|conflict| {
            [
                "conflict".to_string(),
                wire_name(conflict.kind),
                conflict.path.clone(),
            ]
        }));
        paths.sort();
        let bytes = serde_json::to_vec(&paths).unwrap_or_default();
        format!("{:x}", Sha256::digest(bytes))
    }
}

/// What makes two holds the same one. The `settings` table keeps only its
/// digest: the source can be a URL with a token in it.
#[derive(Serialize)]
struct HoldIdentity<'a> {
    source_ref: Option<&'a str>,
    source_branch: Option<&'a str>,
    source_subpath: Option<&'a str>,
    full_remote_oid: Option<&'a str>,
    outcome: UpdateOutcome,
    reason: Option<OverwriteReason>,
    removals: usize,
    overwrites: usize,
    conflicts: usize,
    paths_digest: String,
}

/// The SHA-256 digest of the canonical JSON identity of a hold decided
/// against `attempted`.
fn hold_identity(
    attempted: &AttemptedSource,
    outcome: UpdateOutcome,
    reason: Option<OverwriteReason>,
    held_over: &HeldOver,
) -> String {
    let identity = HoldIdentity {
        source_ref: attempted.source_ref.as_deref(),
        source_branch: attempted.source_branch.as_deref(),
        source_subpath: attempted.source_subpath.as_deref(),
        full_remote_oid: attempted.revision.as_deref(),
        outcome,
        reason,
        removals: held_over.removals.len(),
        overwrites: held_over.overwrites.len(),
        conflicts: held_over.conflicts.len(),
        paths_digest: held_over.digest(),
    };
    let json = serde_json::to_vec(&identity).unwrap_or_default();
    format!("{:x}", Sha256::digest(json))
}

/// What a held git update holds back, led by its outcome name.
fn describe_hold(outcome: UpdateOutcome, result: &UpdateSkillResult) -> String {
    let name = wire_name(outcome);
    let overwrites = describe_overwrites(result);
    match outcome {
        UpdateOutcome::HeldRemovals => {
            let removals = format!("would remove {} path(s)", result.pending_removals.len());
            match overwrites {
                Some(overwrites) => format!("{name} — {removals} and {overwrites}"),
                None => format!("{name} — {removals}"),
            }
        }
        UpdateOutcome::HeldOverwrites => {
            format!("{name} — {}", overwrites.unwrap_or_default())
        }
        UpdateOutcome::HeldMergeConflict => {
            let conflicts = result
                .merge
                .as_ref()
                .map_or(0, |merge| merge.conflicts.len());
            format!("{name} — {conflicts} conflict(s) to resolve")
        }
        _ => name,
    }
}

fn describe_overwrites(result: &UpdateSkillResult) -> Option<String> {
    if result.pending_overwrites.is_empty() {
        return None;
    }
    let reason = result
        .overwrite_reason
        .map_or_else(|| "unknown".to_string(), wire_name);
    Some(format!(
        "would replace {} locally edited file(s) ({reason})",
        result.pending_overwrites.len()
    ))
}

/// The remote revision the attempt held at, shortened as merge rows shorten
/// it.
fn held_revision(result: &UpdateSkillResult) -> String {
    let revision = result
        .attempted
        .revision
        .as_deref()
        .or_else(|| {
            result
                .merge
                .as_ref()
                .map(|merge| merge.target_revision.as_str())
        })
        .unwrap_or("unknown");
    revision.chars().take(12).collect()
}

/// The snake_case name a value serializes to, as the CLI's JSON shows it.
fn wire_name(value: impl Serialize) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests;
