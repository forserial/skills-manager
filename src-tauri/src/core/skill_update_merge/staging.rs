//! Where a merge is built (Codex #11). The merged tree carries the owner's
//! files over, files that no backup holds among them, and such a file's
//! privacy can rest on its folder alone. So a merge is built inside the
//! app's own folder, `base_dir()/.merge-staging/`, rather than the shared
//! temp folder, in a folder of its own that only this user can open on
//! Unix before anything is written into it. [`super::Prepared`] removes the
//! folder when dropped, whatever the outcome; one that an interrupted
//! process left behind is removed by a later merge once it is a day old.

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::core::central_repo;

const STAGING_DIR: &str = ".merge-staging";

/// How old a merge's folder is before a later merge takes it as left
/// behind: far longer than any merge runs.
const LEFT_BEHIND_AFTER: Duration = Duration::from_secs(24 * 60 * 60);

/// A new, empty folder to build one merge in, named for when it was made.
pub(super) fn new_folder() -> Result<PathBuf> {
    let parent = central_repo::base_dir().join(STAGING_DIR);
    create_private_dir(&parent)
        .with_context(|| format!("failed to create {}", parent.display()))?;
    let now = seconds_since_epoch(SystemTime::now());
    remove_left_behind(&parent, now);
    let folder = parent.join(format!("{now}-{}", uuid::Uuid::new_v4()));
    create_private_dir(&folder)
        .with_context(|| format!("failed to create {}", folder.display()))?;
    Ok(folder)
}

/// Remove the folders in `parent` made longer than [`LEFT_BEHIND_AFTER`]
/// before `now`. Best-effort: a folder it cannot remove waits for the next
/// merge.
fn remove_left_behind(parent: &Path, now: u64) {
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let made = entry
            .file_name()
            .to_str()
            .and_then(|name| name.split_once('-'))
            .and_then(|(made, _)| made.parse::<u64>().ok());
        let Some(made) = made else {
            continue;
        };
        if now.saturating_sub(made) <= LEFT_BEHIND_AFTER.as_secs() {
            continue;
        }
        if let Err(err) = std::fs::remove_dir_all(entry.path()) {
            log::warn!(
                "could not remove the merge folder {}: {err}",
                entry.path().display()
            );
        }
    }
}

fn seconds_since_epoch(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// Create `dir` and any parent it lacks, for this user only.
#[cfg(unix)]
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    // A folder that was already there keeps its mode otherwise.
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
}

/// Create `dir` and any parent it lacks. A Windows profile folder is the
/// user's own already.
#[cfg(not(unix))]
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)
}

#[cfg(test)]
mod tests;
