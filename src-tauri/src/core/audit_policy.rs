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
//! table, so pruning cannot forget it and another process sees it. It ends
//! when an update finishes any other way, and when the skill is pinned or
//! unpinned, its held merge aborted, its source changed, or the skill
//! removed or installed again: the next hold after that is news.

use rusqlite::types::Value;
use rusqlite::{params, params_from_iter, Connection, OptionalExtension, Transaction};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::commands::skills::{
    AttemptedSource, PendingRemoval, ReimportSkillResult, UpdateSkillResult,
};
use crate::core::audit_log::{AuditDraft, HoldMark};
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

/// Prefix of the `settings` key holding the hold a skill is in.
const ACTIVE_HOLD_KEY_PREFIX: &str = "audit_active_hold:";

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

/// Write `draft` inside `tx` as this policy says: not at all when it repeats
/// the hold its skill is in, and with both kinds pruned after it.
pub(crate) fn write(tx: &Transaction, ts: i64, draft: &AuditDraft) -> rusqlite::Result<()> {
    if let Some(skill_id) = &draft.skill_id {
        match &draft.hold {
            HoldMark::Holds(identity) => {
                if active_hold(tx, skill_id)?.as_deref() == Some(identity.as_str()) {
                    return Ok(());
                }
                set_active_hold(tx, skill_id, identity)?;
            }
            HoldMark::Ends => end_active_hold(tx, skill_id)?,
            HoldMark::Unrelated => {}
        }
    }
    tx.execute(
        "INSERT INTO audit_log (ts, action, skill_id, skill_name, tool, success, detail)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            ts,
            draft.action,
            draft.skill_id,
            draft.skill_name,
            draft.tool,
            draft.success as i32,
            draft.detail,
        ],
    )?;
    // Best effort: a prune that fails leaves the row written.
    let _ = prune(tx);
    Ok(())
}

/// End the hold `skill_id` is in, writing no row. Best effort, like every
/// audit write.
pub fn end_hold(store: &SkillStore, skill_id: &str) {
    let _ = store.in_immediate_transaction(|tx| end_active_hold(tx, skill_id));
}

fn active_hold_key(skill_id: &str) -> String {
    format!("{ACTIVE_HOLD_KEY_PREFIX}{skill_id}")
}

fn active_hold(conn: &Connection, skill_id: &str) -> rusqlite::Result<Option<String>> {
    conn.query_row(
        "SELECT value FROM settings WHERE key = ?1",
        params![active_hold_key(skill_id)],
        |row| row.get(0),
    )
    .optional()
}

fn set_active_hold(conn: &Connection, skill_id: &str, identity: &str) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO settings (key, value) VALUES (?1, ?2)",
        params![active_hold_key(skill_id), identity],
    )?;
    Ok(())
}

fn end_active_hold(conn: &Connection, skill_id: &str) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM settings WHERE key = ?1",
        params![active_hold_key(skill_id)],
    )?;
    Ok(())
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

/// What makes two holds the same one, as kept in the `settings` table.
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

/// The canonical JSON identity of a hold decided against `attempted`.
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
    serde_json::to_string(&identity).unwrap_or_default()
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
