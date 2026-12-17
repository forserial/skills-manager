//! The `.gitignore` files an update replaced in the library, kept until every
//! deployed copy has the new ones (sm-21g, Codex #21).
//!
//! The content hash leaves `.gitignore` out, so a copy whose rules are out of
//! date still reads as current by its recorded hash. After an update changes
//! the library's rules, the copies still holding the rules it replaced are
//! rewritten; a copy with any other rules was edited where it is deployed and
//! keeps them. If that refresh stops part way, the library already holds the
//! new rules, and a retry could no longer tell which copies are behind. So
//! the replaced rules are written down before the library is swapped and
//! forgotten once every copy has been refreshed.
//!
//! Copies are deployed per device, so the file lives in the app's cache, out
//! of the library and its backup. It holds paths and hashes, never rule text.

use anyhow::{bail, Context, Result};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use super::BaselineFile;
use crate::core::central_repo;

/// The `.gitignore` files of a skill folder, as [`super::ignore_manifest_of`]
/// lists them.
pub type IgnoreManifest = Vec<BaselineFile>;

/// The `.gitignore` files the library held before each update of `skill_id`
/// whose new ones have not reached every copy yet.
pub fn replaced_ignore_files(skill_id: &str) -> Result<Vec<IgnoreManifest>> {
    let path = path_for(skill_id)?;
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err).with_context(|| format!("failed to read {}", path.display())),
    };
    serde_json::from_slice(&bytes).with_context(|| format!("invalid {}", path.display()))
}

/// Before an update replaces the library's `.gitignore` files `before` with
/// `after`: copies holding `before` are behind until they are refreshed.
pub fn remember_replaced_ignore_files(
    skill_id: &str,
    before: &[BaselineFile],
    after: &[BaselineFile],
) -> Result<()> {
    let mut replaced = replaced_ignore_files(skill_id)?;
    replaced.retain(|rules| rules != after);
    if !replaced.iter().any(|rules| rules == before) {
        replaced.push(before.to_vec());
    }
    write_atomically(&path_for(skill_id)?, &serde_json::to_vec(&replaced)?)
}

/// Every copy of `skill_id` has the library's `.gitignore` files.
pub fn forget_replaced_ignore_files(skill_id: &str) -> Result<()> {
    let path = path_for(skill_id)?;
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).with_context(|| format!("failed to remove {}", path.display())),
    }
}

/// The skill id becomes part of a file name: refuse anything that could
/// escape the cache folder.
fn path_for(skill_id: &str) -> Result<PathBuf> {
    let is_safe = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    if skill_id.is_empty() || !skill_id.chars().all(is_safe) {
        bail!("invalid skill id: {skill_id:?}");
    }
    Ok(central_repo::cache_dir().join(format!("pending-copy-gitignores.{skill_id}.json")))
}

/// A crash leaves the old file or the new one, never half of either.
fn write_atomically(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let temporary = path.with_extension(format!("json.tmp.{}", uuid::Uuid::new_v4()));
    let written = (|| -> std::io::Result<()> {
        {
            let mut file = fs::File::create(&temporary)?;
            file.write_all(bytes)?;
            file.sync_all()?;
        }
        fs::rename(&temporary, path)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    written.with_context(|| format!("failed to write {}", path.display()))
}

#[cfg(test)]
mod tests;
