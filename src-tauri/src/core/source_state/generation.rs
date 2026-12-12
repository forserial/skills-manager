//! How many answers have been saved for each skill (sm-2eo.4).
//!
//! An update attempt notes the count when it starts reading the skill's
//! source and saves nothing if the count has moved by the time it answers.
//! Two attempts that read the same revision with nothing held look the same
//! in the skill's row, so without the count the one that answers second
//! (a stale network failure, say) would overwrite the newer answer.
//!
//! The count is kept in the database beside the rows it orders, because the
//! desktop app and the CLI update one library from separate processes. It
//! is one `settings` value, so no migration.
//!
//! Every write that answers for a skill counts: a recorded update, an update
//! held for review or a held merge, a failure, `source_gone`,
//! `source_unreachable`, a new source and keeping the skill as local.
//! Marking a skill as updating does not, since it answers nothing. Count
//! with the repo lock held, before the write it answers for: a count with no
//! write after it (the write failed) only makes an older attempt give up,
//! while a write with no count could let one overwrite it.

use std::collections::{BTreeMap, HashSet};

use anyhow::{Context, Result};

use crate::core::skill_store::SkillStore;

const SETTING: &str = "source_answer_generations";

/// Answers saved for `skill_id` so far.
pub(crate) fn current(store: &SkillStore, skill_id: &str) -> Result<u64> {
    Ok(saved(store)?.get(skill_id).copied().unwrap_or(0))
}

/// Count one more answer for `skill_id`, and return the new count. Counts
/// of skills no longer in the library are dropped on the way.
pub(crate) fn advance(store: &SkillStore, skill_id: &str) -> Result<u64> {
    let live: HashSet<String> = store.get_all_skills()?.into_iter().map(|skill| skill.id).collect();
    let mut saved = saved(store)?;
    saved.retain(|id, _| live.contains(id));
    let count = saved.entry(skill_id.to_string()).or_default();
    *count += 1;
    let count = *count;
    store.set_setting(SETTING, &serde_json::to_string(&saved)?)?;
    Ok(count)
}

fn saved(store: &SkillStore) -> Result<BTreeMap<String, u64>> {
    let Some(json) = store.get_setting(SETTING)? else {
        return Ok(BTreeMap::new());
    };
    serde_json::from_str(&json).with_context(|| format!("the {SETTING} setting is unreadable"))
}
