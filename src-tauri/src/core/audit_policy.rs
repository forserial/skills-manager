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
//! epoch that left it there; meeting the same hold again moves it on to the
//! newer epoch. A row whose attempt decided before that epoch is out of
//! date: it is written if it was news when decided, but it changes the
//! skill's hold no longer, so a slow attempt can neither end a newer hold
//! nor bring back one an owner ended. The row an attempt decided on is
//! journaled under the lock, so the app stopping before it is written does
//! not lose it ([`journal_decided`]).
//!
//! Every row's detail is cut free of URL credentials, query strings and
//! fragments before it is journaled or written.

use std::sync::OnceLock;

use regex::Regex;
use rusqlite::types::Value;
use rusqlite::{params, params_from_iter, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::commands::skills::{
    AttemptedSource, PendingRemoval, ReimportSkillResult, UpdateSkillResult,
};
use crate::core::audit_log::{AuditDraft, DecidedAt, HoldMark};
use crate::core::backup_health;
use crate::core::baseline::{OverwriteReason, PendingOverwrite};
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
#[derive(Debug, Default, Serialize, Deserialize)]
struct HoldSlot {
    /// The SHA-256 digest of the hold's identity; `None` between holds.
    hold: Option<String>,
    /// The epoch of the decision or owner action that left `hold`.
    epoch: u64,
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
/// skill is in: when the attempt starts, and again under the repo lock when
/// it decides its outcome. Best effort: `None` when the database does not
/// answer, and the attempt's entry is then settled as of its writing.
pub fn decide(store: &SkillStore, skill_id: &str) -> Option<DecidedAt> {
    store
        .in_write_transaction(|conn| {
            Ok(DecidedAt {
                epoch: issue_epoch(conn, skill_id)?,
                hold: hold_slot(conn, skill_id)?.hold,
            })
        })
        .ok()
}

/// End the hold `skill_id` is in, writing no row: an owner's action, taken
/// now. Best effort, like every audit write.
pub fn end_hold(store: &SkillStore, skill_id: &str) {
    let _ = store.in_write_transaction(|conn| end_active_hold(conn, skill_id));
}

/// End the hold of `skill_id` for an update attempt that decided at
/// `decided` and changed nothing, writing no row. Best effort.
pub fn end_hold_as_decided(store: &SkillStore, skill_id: &str, decided: Option<&DecidedAt>) {
    let _ = store.in_write_transaction(|conn| settle(conn, skill_id, &HoldMark::Ends, decided));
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

/// Journal the row a git update's `result` deserves as the attempt decided
/// it, while the repo lock still holds what it decided: before the reason
/// of a hold over local edits is refined off the lock. The attempt's
/// [`crate::commands::skills::log_update_outcome`] then logs its final row
/// in its place. Should the app stop first, the next store to open the
/// library, or to read its log, writes this one. Best effort.
pub fn journal_decided(store: &SkillStore, source_label: &str, result: &UpdateSkillResult) {
    let Some(decided) = result.attempted.decided.clone() else {
        return;
    };
    let Some(draft) = update_entry(source_label, result) else {
        return;
    };
    if let Err(err) = crate::core::audit_log::defer(store, draft.decided_at(Some(decided))) {
        log::warn!(
            "cannot journal the decided audit row of {}: {err:#}",
            result.skill.id
        );
    }
}

/// `detail` as it may be kept: free of URL credentials, of the query and
/// fragment of any URL, and of the user, query and fragment of git's
/// scp-like `user@host:path` form, which [`backup_health::sanitize`] keeps
/// the path of.
pub(crate) fn sanitize_detail(detail: &str) -> String {
    static SCP_QUERY: OnceLock<Regex> = OnceLock::new();
    let scp_query = SCP_QUERY.get_or_init(|| {
        Regex::new(
            r#"(?m)((?:^|[\s'"(\[=,])[A-Za-z0-9._~%+\-]+@[A-Za-z0-9](?:[A-Za-z0-9.\-]*[A-Za-z0-9])?:[^\s?#'"<>]*)[?#][^\s'"<>]*"#,
        )
        .unwrap()
    });
    backup_health::sanitize(&scp_query.replace_all(detail, "${1}"))
}

/// End the hold of `skill_id` inside `conn`'s open transaction, as an action
/// taken now. A skill no attempt ever decided for has no hold to end.
pub(crate) fn end_active_hold(conn: &Connection, skill_id: &str) -> rusqlite::Result<()> {
    if read_setting(conn, &hold_epoch_key(skill_id))?.is_none() {
        return Ok(());
    }
    let epoch = issue_epoch(conn, skill_id)?;
    set_hold_slot(conn, skill_id, &HoldSlot { hold: None, epoch })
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
    settle(conn, skill_id, &draft.hold, draft.decided_at.as_ref())
}

/// Apply `mark` to the hold of `skill_id` for an attempt that decided at
/// `decided` (now, when `None`), and say whether the row it comes with is
/// news: a hold the skill is in already is not, though meeting it again
/// moves it on to this attempt's epoch. An attempt that decided before the
/// epoch that left the skill's hold changes nothing, and its hold is news
/// only if it was when the attempt decided and is not the one the skill is
/// in. The same goes for a skill no longer in the library.
fn settle(
    conn: &Connection,
    skill_id: &str,
    mark: &HoldMark,
    decided: Option<&DecidedAt>,
) -> rusqlite::Result<bool> {
    let identity = match mark {
        HoldMark::Unrelated => return Ok(true),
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
    let hold = identity.map(str::to_string);
    set_hold_slot(conn, skill_id, &HoldSlot { hold, epoch })?;
    Ok(!met_again)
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
fn hold_slot(conn: &Connection, skill_id: &str) -> rusqlite::Result<HoldSlot> {
    let value = read_setting(conn, &active_hold_key(skill_id))?;
    Ok(value
        .and_then(|value| serde_json::from_str(&value).ok())
        .unwrap_or_default())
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
