//! Append-only audit log of user/system actions.
//!
//! Stored in the existing SQLite database (table `audit_log`). Writes are
//! best-effort: failures are swallowed so they never block the user action
//! they accompany. Reads return newest-first.
//!
//! The log is auto-pruned on each write so the table cannot grow unbounded.
//! What is kept, per kind of row, is set in `audit_policy` (sm-2eo.2).

use serde::Serialize;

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
#[derive(Debug, Default, Clone)]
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
#[derive(Debug, Default, Clone, PartialEq, Eq)]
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
#[derive(Debug, Clone, PartialEq, Eq)]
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
