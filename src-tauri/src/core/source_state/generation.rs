//! How many answers have been saved for each skill in this process
//! (sm-2eo.4).
//!
//! An update attempt notes the count when it starts reading the skill's
//! source and saves nothing if the count has moved by the time it answers.
//! Two attempts that read the same revision with nothing held look the same
//! in the skill's row, so without the count the one that answers second
//! (a stale network failure, say) would overwrite the newer answer.
//!
//! Every write that answers for a skill counts: a recorded update, an update
//! held for review or a held merge, a failure, `source_gone`,
//! `source_unreachable`, a new source and keeping the skill as local.
//! Marking a skill as updating does not, since it answers nothing. Count
//! with the repo lock held, after the write, so an attempt checking under
//! the lock sees the write and the count together.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};

static SAVED: LazyLock<Mutex<HashMap<String, u64>>> = LazyLock::new(Default::default);

/// Answers saved for `skill_id` so far.
pub(crate) fn current(skill_id: &str) -> u64 {
    saved().get(skill_id).copied().unwrap_or(0)
}

/// Count one more answer saved for `skill_id`.
pub(crate) fn advance(skill_id: &str) {
    *saved().entry(skill_id.to_string()).or_default() += 1;
}

fn saved() -> MutexGuard<'static, HashMap<String, u64>> {
    SAVED.lock().unwrap_or_else(PoisonError::into_inner)
}
