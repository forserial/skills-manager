//! sm-m4g / sm-z65: opening a library never chooses a preset.
//!
//! "No preset is active" is a normal state: it is what deleting the active
//! preset leaves behind. Opening the library used to end it by activating the
//! first preset in the list, and at an app start by deploying that preset's
//! skills too, although the owner had chosen neither.

use super::error::AppError;
use super::reindex_guard;
use super::skill_store::{ScenarioRecord, SkillStore};
use super::sync_metadata;

/// Whether opening the library has to leave its presets as they are: none is
/// active, or the one recorded as active no longer exists. The exception is a
/// new library, which gets its "Default" preset.
pub(crate) fn must_stay_without_active_preset(store: &SkillStore) -> Result<bool, AppError> {
    let presets = store.get_all_scenarios().map_err(AppError::db)?;
    if is_new_library(&presets) {
        return Ok(false);
    }

    let active = store.get_active_scenario_id().map_err(AppError::db)?;
    let active_preset_exists = presets
        .iter()
        .any(|preset| Some(&preset.id) == active.as_ref());
    Ok(!active_preset_exists)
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
