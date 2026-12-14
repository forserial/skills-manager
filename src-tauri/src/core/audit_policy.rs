//! What the audit log records and keeps (sm-2eo.2). Fork-only.
//!
//! Rows come in two kinds. Results of updates and checks repeat with every
//! batch and round: the high-volume kind. Installs, removals, deployments,
//! preset changes, backups, restores and settings changes are the rare kind,
//! and they are the history worth keeping. Each insert prunes only its own
//! kind against that kind's limit, so high-volume rows can never push out a
//! rare one, and the table stays bounded by the sum of the two limits.
//!
//! An update writes a row only when something happened: nothing for an
//! update that changed nothing and holds nothing, and one row for a hold
//! however often it is attempted at the same remote revision.

use rusqlite::types::Value;
use rusqlite::{params, params_from_iter, Connection, OptionalExtension};
use serde::Serialize;

use crate::commands::skills::{ReimportSkillResult, UpdateSkillResult};
use crate::core::audit_log::AuditDraft;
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowKind {
    HighVolume,
    Rare,
}

impl RowKind {
    fn of(action: &str) -> Self {
        if HIGH_VOLUME_ACTIONS.contains(&action) {
            Self::HighVolume
        } else {
            Self::Rare
        }
    }

    fn limit(self) -> i64 {
        match self {
            Self::HighVolume => HIGH_VOLUME_ROWS,
            Self::Rare => RARE_ROWS,
        }
    }
}

/// Delete the oldest rows of `action`'s kind beyond that kind's limit. Rows
/// of the other kind are never touched. Returns how many rows went.
pub fn prune_kind_of(conn: &Connection, action: &str) -> rusqlite::Result<usize> {
    let kind = RowKind::of(action);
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

/// Whether `draft` says exactly what the latest row of its action about the
/// same skill says: then writing it would repeat that row. A draft about no
/// skill is never a repeat, and neither is one whose lookup fails, so an
/// unreadable log errs towards recording.
pub fn repeats_latest(conn: &Connection, draft: &AuditDraft) -> bool {
    let Some(skill_id) = &draft.skill_id else {
        return false;
    };
    let latest = conn
        .query_row(
            "SELECT success, detail FROM audit_log
             WHERE action = ?1 AND skill_id = ?2
             ORDER BY id DESC LIMIT 1",
            params![draft.action, skill_id],
            |row| Ok((row.get::<_, i32>(0)? != 0, row.get::<_, Option<String>>(1)?)),
        )
        .optional();
    matches!(latest, Ok(Some((success, detail))) if success == draft.success && detail == draft.detail)
}

/// The row a git update's result deserves, or `None` when it changed nothing
/// and holds nothing. A hold names its outcome, what it holds and the remote
/// revision it holds at, and is written once while that stays the same.
pub fn update_entry(source_label: &str, result: &UpdateSkillResult) -> Option<AuditDraft> {
    let skill = &result.skill;
    let draft = AuditDraft::new("update").skill(skill.id.clone(), skill.name.clone());
    let outcome = UpdateOutcome::from_git_update(result);
    let draft = match outcome {
        UpdateOutcome::Unchanged => return None,
        UpdateOutcome::SourceGone | UpdateOutcome::SourceUnreachable => {
            let draft = draft.detail(format!("{source_label}; {}", skill.update_status));
            match &skill.last_check_error {
                Some(error) => draft.fail(error.clone()),
                None => draft.ok(),
            }
        }
        UpdateOutcome::HeldRemovals
        | UpdateOutcome::HeldOverwrites
        | UpdateOutcome::HeldMergeConflict => draft
            .detail(format!(
                "{source_label}; {}; remote {}",
                describe_hold(outcome, result),
                held_revision(result)
            ))
            .ok()
            .unless_repeat(),
        _ => draft
            .detail(format!("{source_label}; {}", wire_name(outcome)))
            .ok(),
    };
    Some(draft)
}

/// The row a local skill's re-import deserves. A re-import always swaps in
/// its source, so it is applied unless removals hold it.
pub fn reimport_entry(result: &ReimportSkillResult) -> AuditDraft {
    let skill = &result.skill;
    let draft = AuditDraft::new("update").skill(skill.id.clone(), skill.name.clone());
    let outcome = UpdateOutcome::from_reimport(result);
    if outcome == UpdateOutcome::HeldRemovals {
        return draft
            .detail(format!(
                "local; {} — would remove {} path(s)",
                wire_name(outcome),
                result.pending_removals.len()
            ))
            .ok()
            .unless_repeat();
    }
    draft.detail(format!("local; {}", wire_name(outcome))).ok()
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

/// The remote revision a hold is at, shortened as merge rows shorten it.
fn held_revision(result: &UpdateSkillResult) -> String {
    let revision = result
        .skill
        .remote_revision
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
