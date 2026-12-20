//! sm-m4g / sm-z65 / sm-0c6 / Track 2 Decision 4: opening a library never
//! activates or auto-deploys a preset.
//!
//! Legacy global `active_scenario` activation and startup auto-sync are retired
//! in schema `v12`. The only startup preset step left is seeding an unselected
//! `"Default"` preset atomically when a brand-new empty library opens for the
//! first time.

use super::error::AppError;
use super::reindex_guard;
use super::skill_store::{ScenarioRecord, SkillStore};
use super::sync_metadata;

/// Whether opening the library should seed a brand-new unselected `"Default"`
/// preset (true ONLY for a genuinely new library with zero presets and no
/// incoming/existing sync metadata).
pub(crate) fn should_seed_default_preset(store: &SkillStore) -> Result<bool, AppError> {
    let presets = store.get_all_scenarios().map_err(AppError::db)?;
    Ok(is_new_library(&presets))
}

/// Legacy predicate kept for callers/tests: in `v12`, opening a library ALWAYS
/// stays without an active preset (`sm-0c6`).
#[allow(dead_code)]
pub(crate) fn must_stay_without_active_preset(_store: &SkillStore) -> Result<bool, AppError> {
    Ok(true)
}

/// A library is new when it has no presets and no metadata. Metadata without
/// presets belongs to a library whose owner deleted them all: deleting a preset
/// always writes the metadata.
///
/// A new or lost database on a library whose metadata has no preset records
/// counts as emptied too. Git drops the empty folder that records "no presets",
/// so the two look the same on disk after a clone.
///
/// Nor is one a sync is delivering metadata to, or whose reindex is put off:
/// its presets may be on their way. A skill taken in from the old library
/// whose sync record waits for a snapshot no sync has brought makes none of
/// that so (sm-2eo.7 R12).
///
/// Opening a library can itself write metadata, so the answer is only right if
/// nothing has done that yet.
fn is_new_library(presets: &[ScenarioRecord]) -> bool {
    presets.is_empty()
        && !sync_metadata::snapshot_here_or_arriving()
        && !reindex_guard::is_reindex_deferred()
}

#[cfg(test)]
mod tests;
