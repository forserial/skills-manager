//! The per-skill result shared by update reporting, independent of the caller.
use crate::commands::skills::{ReimportSkillResult, UpdateSkillResult};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateOutcome {
    Applied,
    Merged,
    Unchanged,
    Skipped,
    Pinned,
    HeldRemovals,
    HeldOverwrites,
    HeldMergeConflict,
    SourceGone,
    SourceUnreachable,
    Failed,
}

impl UpdateOutcome {
    pub fn from_git_update(result: &UpdateSkillResult) -> Self {
        // A hold was decided under the lock. The skill's status is read again
        // afterwards, when another writer may have changed it (sm-2eo.2).
        if result.merge.as_ref().is_some_and(|merge| merge.is_held()) {
            return Self::HeldMergeConflict;
        }
        // One approval can cover both. Report the deletion risk first and
        // leave both path lists available to the owner.
        if !result.pending_removals.is_empty() {
            return Self::HeldRemovals;
        }
        if !result.pending_overwrites.is_empty() {
            return Self::HeldOverwrites;
        }
        if let Some(state) = Self::from_source_state(&result.skill.update_status) {
            return state;
        }
        if let Some(merge) = &result.merge {
            // Preparing a merge can find only the same local edits as last
            // time. A carried edit alone doesn't mean an update took place.
            if result.content_changed || !merge.merged.is_empty() || !merge.resolved.is_empty() {
                return Self::Merged;
            }
        }
        if result.content_changed {
            Self::Applied
        } else {
            Self::Unchanged
        }
    }

    /// The outcome for a skill left in a source state (sm-2eo.4), if it is in one.
    pub fn from_source_state(update_status: &str) -> Option<Self> {
        match update_status {
            crate::core::source_state::SOURCE_GONE => Some(Self::SourceGone),
            crate::core::source_state::SOURCE_UNREACHABLE => Some(Self::SourceUnreachable),
            _ => None,
        }
    }

    pub fn from_reimport(result: &ReimportSkillResult) -> Self {
        if !result.pending_removals.is_empty() {
            Self::HeldRemovals
        } else if result.content_changed {
            Self::Applied
        } else {
            // The source matched the library copy (sm-2eo.2).
            Self::Unchanged
        }
    }

    pub fn needs_owner(self) -> bool {
        match self {
            Self::Applied | Self::Merged | Self::Unchanged | Self::Skipped | Self::Pinned => false,
            Self::HeldRemovals
            | Self::HeldOverwrites
            | Self::HeldMergeConflict
            | Self::SourceGone
            | Self::SourceUnreachable
            | Self::Failed => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::UpdateOutcome::*;

    #[test]
    fn wire_names_and_owner_actions_include_reserved_source_states() {
        for (outcome, name, needs_owner) in [
            (Applied, "applied", false),
            (Merged, "merged", false),
            (Unchanged, "unchanged", false),
            (Skipped, "skipped", false),
            (Pinned, "pinned", false),
            (HeldRemovals, "held_removals", true),
            (HeldOverwrites, "held_overwrites", true),
            (HeldMergeConflict, "held_merge_conflict", true),
            (SourceGone, "source_gone", true),
            (SourceUnreachable, "source_unreachable", true),
            (Failed, "failed", true),
        ] {
            assert_eq!(serde_json::to_value(outcome).unwrap(), name);
            assert_eq!(outcome.needs_owner(), needs_owner, "{name}");
        }
    }
}
