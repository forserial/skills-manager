//! Portable multi-scope curation notes (`B-14` / `F26`).
//!
//! Strictly separate from `ForkConcern::Notes` (`fork-notes.<skill_id>.json`),
//! which stores per-file local-diff reasons in `core/change_notes.rs` and
//! auto-deletes them once a file matches baseline.
//!
//! Curation notes persist as flat residual JSON files in `.skills-manager/` so
//! they travel across machines via Git Backup without touching SQLite's
//! `user_version`:
//!
//! - Skill scope:  `.skills-manager/fork-curation-note.<skill_id>.json`
//!   (registered as `ForkConcern::CurationNote`, automatically removed on skill
//!   deletion and carried on first-connect clone).
//! - Pack scope:   `.skills-manager/fork-pack-note.<sha256_hex_16(pack_key)>.json`
//!   (preserved when skills are deleted; cleared explicitly or pruned via
//!   `prune_unused_pack_notes`).
//! - Preset scope: `.skills-manager/fork-preset-note.<preset_id>.json`
//!   (removed on preset deletion, swept on orphan sweep when `deletions_allowed`,
//!   and remapped by preset ID during first-connect clone carry).

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use super::fork_files::{self, ForkConcern};
use super::packs;
use super::repo_lock::RepoLock;
use super::skill_store::SkillStore;
use super::sync_metadata;

pub const CURATION_NOTE_SCHEMA_VERSION: u32 = 1;
pub const MAX_CURATION_NOTE_CHARS: usize = 4000;

pub(crate) const PACK_NOTE_STEM: &str = "fork-pack-note";
pub(crate) const PRESET_NOTE_STEM: &str = "fork-preset-note";

const SKILL_NOTE_PREFIX: &str = "fork-curation-note.";
const PACK_NOTE_PREFIX: &str = "fork-pack-note.";
const PRESET_NOTE_PREFIX: &str = "fork-preset-note.";
const FILE_SUFFIX: &str = ".json";

/// Entity scope for a portable curation note.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CurationNoteScope {
    Skill,
    Pack,
    Preset,
}

impl CurationNoteScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Skill => "skill",
            Self::Pack => "pack",
            Self::Preset => "preset",
        }
    }

    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "skill" => Ok(Self::Skill),
            "pack" => Ok(Self::Pack),
            "preset" => Ok(Self::Preset),
            other => bail!("Invalid curation note scope: {other:?} (expected skill, pack, or preset)"),
        }
    }
}

/// On-disk and wire representation of one portable curation note.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CurationNoteRecord {
    pub schema_version: u32,
    pub scope: CurationNoteScope,
    pub target_key: String,
    pub note: String,
    pub updated_at: i64,
}

/// Stable 16-char lowercase SHA-256 prefix used in `fork-pack-note.<hash>.json`.
pub fn pack_key_hash_16(pack_key: &str) -> String {
    let digest = Sha256::digest(pack_key.as_bytes());
    hex::encode(&digest[..8])
}

fn validate_safe_id_token(label: &str, value: &str) -> Result<String> {
    let trimmed = value.trim();
    if trimmed.is_empty()
        || !trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        bail!("Invalid {label} for curation note: {value:?}");
    }
    Ok(trimmed.to_string())
}

fn validate_pack_key(pack_key: &str) -> Result<String> {
    let trimmed = pack_key.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_control()) {
        bail!("Invalid pack key for curation note: {pack_key:?}");
    }
    Ok(trimmed.to_string())
}

fn normalize_target_key(scope: CurationNoteScope, target_key: &str) -> Result<String> {
    match scope {
        CurationNoteScope::Skill => validate_safe_id_token("skill id", target_key),
        CurationNoteScope::Preset => validate_safe_id_token("preset id", target_key),
        CurationNoteScope::Pack => validate_pack_key(target_key),
    }
}

/// File path inside `.skills-manager/` for the given scope and key.
pub fn note_path_for(scope: CurationNoteScope, target_key: &str) -> Result<PathBuf> {
    let key = normalize_target_key(scope, target_key)?;
    match scope {
        CurationNoteScope::Skill => fork_files::path_for(ForkConcern::CurationNote, &key),
        CurationNoteScope::Pack => Ok(sync_metadata::metadata_dir().join(format!(
            "{PACK_NOTE_PREFIX}{}{FILE_SUFFIX}",
            pack_key_hash_16(&key)
        ))),
        CurationNoteScope::Preset => Ok(sync_metadata::metadata_dir().join(format!(
            "{PRESET_NOTE_PREFIX}{key}{FILE_SUFFIX}"
        ))),
    }
}

fn parse_preset_note_file_name(file_name: &str) -> Option<&str> {
    let preset_id = file_name
        .strip_prefix(PRESET_NOTE_PREFIX)?
        .strip_suffix(FILE_SUFFIX)?;
    validate_safe_id_token("preset id", preset_id).ok()?;
    Some(preset_id)
}

fn parse_pack_note_file_name(file_name: &str) -> Option<&str> {
    let hash = file_name
        .strip_prefix(PACK_NOTE_PREFIX)?
        .strip_suffix(FILE_SUFFIX)?;
    if hash.len() == 16 && hash.chars().all(|c| c.is_ascii_hexdigit()) {
        Some(hash)
    } else {
        None
    }
}

fn parse_skill_note_file_name(file_name: &str) -> Option<&str> {
    let skill_id = file_name
        .strip_prefix(SKILL_NOTE_PREFIX)?
        .strip_suffix(FILE_SUFFIX)?;
    validate_safe_id_token("skill id", skill_id).ok()?;
    Some(skill_id)
}

fn is_regular_file_no_follow(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(!meta.file_type().is_symlink() && meta.is_file()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err.into()),
    }
}

fn remove_if_present(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}

fn read_note_file(path: &Path) -> Result<Option<CurationNoteRecord>> {
    match fs::symlink_metadata(path) {
        Ok(meta) if !meta.file_type().is_symlink() && meta.is_file() => {}
        Ok(_) => bail!("Refusing to read non-regular curation note file {}", path.display()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    }
    let raw = fs::read(path).with_context(|| format!("Failed to read {}", path.display()))?;
    let parsed: CurationNoteRecord = serde_json::from_slice(&raw)
        .with_context(|| format!("Invalid curation note file {}", path.display()))?;
    Ok(Some(parsed))
}

/// Read a single curation note. Returns `Ok(None)` when absent.
pub fn get_curation_note(
    scope: CurationNoteScope,
    target_key: &str,
) -> Result<Option<CurationNoteRecord>> {
    let key = normalize_target_key(scope, target_key)?;
    let path = note_path_for(scope, &key)?;
    let Some(record) = read_note_file(&path)? else {
        return Ok(None);
    };
    if record.scope != scope {
        return Ok(None);
    }
    if scope == CurationNoteScope::Pack && record.target_key != key {
        return Ok(None);
    }
    Ok(Some(record))
}

/// Set (or clear if empty/whitespace) a curation note atomically under `RepoLock`.
/// Returns `Ok(None)` when an empty note cleared the file.
pub fn set_curation_note(
    scope: CurationNoteScope,
    target_key: &str,
    note: &str,
) -> Result<Option<CurationNoteRecord>> {
    let _lock = RepoLock::acquire_foreground("set curation note")?;
    set_curation_note_unlocked(scope, target_key, note)
}

/// [`set_curation_note`] for callers already holding `RepoLock`.
pub fn set_curation_note_unlocked(
    scope: CurationNoteScope,
    target_key: &str,
    note: &str,
) -> Result<Option<CurationNoteRecord>> {
    let key = normalize_target_key(scope, target_key)?;
    let trimmed = note.trim();
    if trimmed.is_empty() {
        clear_curation_note_unlocked(scope, &key)?;
        return Ok(None);
    }
    let char_count = trimmed.chars().count();
    if char_count > MAX_CURATION_NOTE_CHARS {
        bail!(
            "Curation note is too long ({char_count} characters; maximum is {MAX_CURATION_NOTE_CHARS})"
        );
    }

    let path = note_path_for(scope, &key)?;
    if let Ok(meta) = fs::symlink_metadata(&path) {
        if meta.file_type().is_symlink() || !meta.is_file() {
            bail!(
                "Refusing to write curation note to non-regular file {}",
                path.display()
            );
        }
    }

    let record = CurationNoteRecord {
        schema_version: CURATION_NOTE_SCHEMA_VERSION,
        scope,
        target_key: key,
        note: trimmed.to_string(),
        updated_at: chrono::Utc::now().timestamp_millis(),
    };
    sync_metadata::atomic_write_json(&path, &record)?;
    Ok(Some(record))
}

/// Remove a curation note file under `RepoLock`. Missing files are not an error.
pub fn clear_curation_note(scope: CurationNoteScope, target_key: &str) -> Result<bool> {
    let _lock = RepoLock::acquire_foreground("clear curation note")?;
    clear_curation_note_unlocked(scope, target_key)
}

/// [`clear_curation_note`] for callers already holding `RepoLock`.
pub fn clear_curation_note_unlocked(scope: CurationNoteScope, target_key: &str) -> Result<bool> {
    let key = normalize_target_key(scope, target_key)?;
    let path = note_path_for(scope, &key)?;
    let existed = is_regular_file_no_follow(&path)?;
    if existed {
        remove_if_present(&path)?;
    }
    Ok(existed)
}

/// List all portable curation notes, optionally filtered to one scope.
/// Unreadable or corrupt files are logged and skipped rather than failing reads.
pub fn list_curation_notes(scope_filter: Option<CurationNoteScope>) -> Result<Vec<CurationNoteRecord>> {
    let dir = sync_metadata::metadata_dir();
    if !dir.is_dir() {
        return Ok(Vec::new());
    }

    let mut notes = Vec::new();
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let detected_scope = if parse_skill_note_file_name(&name).is_some() {
            Some(CurationNoteScope::Skill)
        } else if parse_pack_note_file_name(&name).is_some() {
            Some(CurationNoteScope::Pack)
        } else if parse_preset_note_file_name(&name).is_some() {
            Some(CurationNoteScope::Preset)
        } else {
            None
        };
        let Some(detected_scope) = detected_scope else {
            continue;
        };
        if scope_filter.is_some_and(|want| want != detected_scope) {
            continue;
        }

        match read_note_file(&path) {
            Ok(Some(record)) if record.scope == detected_scope && !record.note.trim().is_empty() => {
                notes.push(record);
            }
            Ok(_) => {}
            Err(err) => {
                log::warn!("curation_notes: skipping unreadable file {}: {err:#}", path.display());
            }
        }
    }

    notes.sort_by(|a, b| a.scope.cmp(&b.scope).then_with(|| a.target_key.cmp(&b.target_key)));
    Ok(notes)
}

/// Fast `target_key -> note` lookup map for one scope.
pub fn curation_notes_map(scope: CurationNoteScope) -> Result<HashMap<String, String>> {
    let notes = list_curation_notes(Some(scope))?;
    Ok(notes
        .into_iter()
        .map(|rec| (rec.target_key, rec.note))
        .collect())
}

/// Remove a preset's curation note file when the preset is deleted.
/// Caller holds `RepoLock`.
pub(crate) fn on_preset_deleted_curation_note_unlocked(preset_id: &str) -> Result<()> {
    if let Ok(path) = note_path_for(CurationNoteScope::Preset, preset_id) {
        if is_regular_file_no_follow(&path)? {
            remove_if_present(&path)?;
        }
    }
    Ok(())
}

/// Remove `fork-preset-note.<id>.json` files whose preset no longer exists in
/// `scenarios`. Caller holds `RepoLock` and verifies `deletions_allowed`.
pub(crate) fn sweep_orphan_preset_notes_unlocked(store: &SkillStore) -> Result<()> {
    let dir = sync_metadata::metadata_dir();
    if !dir.is_dir() {
        return Ok(());
    }
    let live: HashSet<String> = store
        .get_all_scenarios()?
        .into_iter()
        .map(|s| s.id)
        .collect();
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if let Some(preset_id) = parse_preset_note_file_name(&name) {
            if !live.contains(preset_id) {
                remove_if_present(&path)?;
            }
        }
    }
    Ok(())
}

/// Explicitly prune pack curation notes whose `pack_key` currently has zero
/// skills in the library. Pack notes are never swept automatically so a note
/// explaining why a rejected pack was removed stays intact until pruned.
pub fn prune_unused_pack_notes(store: &SkillStore, dry_run: bool) -> Result<Vec<String>> {
    let live_packs: HashSet<String> = store
        .get_all_skills()?
        .iter()
        .map(|skill| packs::derive_skill_pack(skill).pack_key)
        .collect();

    let dir = sync_metadata::metadata_dir();
    if !dir.is_dir() {
        return Ok(Vec::new());
    }

    let mut to_prune: Vec<(String, PathBuf)> = Vec::new();
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if parse_pack_note_file_name(&name).is_none() {
            continue;
        }
        if let Ok(Some(record)) = read_note_file(&path) {
            if record.scope == CurationNoteScope::Pack && !live_packs.contains(&record.target_key) {
                to_prune.push((record.target_key, path));
            }
        }
    }
    to_prune.sort_by(|a, b| a.0.cmp(&b.0));

    if !dry_run && !to_prune.is_empty() {
        let _lock = RepoLock::acquire_foreground("prune unused pack notes")?;
        for (_, path) in &to_prune {
            remove_if_present(path)?;
        }
    }

    Ok(to_prune.into_iter().map(|(key, _)| key).collect())
}

/// First-connect clone carry helper called by `core/clone_metadata_carry.rs`:
/// - Copies local `fork-pack-note.<hash>.json` files into `theirs` when absent.
/// - Copies local `fork-preset-note.<local_id>.json` files into `theirs` under
///   the remapped `mapped_preset_id` (updating `target_key` inside the payload
///   when a same-name preset merged into a remote ID) when absent on `theirs`.
/// Never follows symlinks and never overwrites an existing remote note.
pub(crate) fn carry_local_curation_notes(
    local_meta_dir: &Path,
    theirs_meta_dir: &Path,
    preset_id_map: &HashMap<String, (String, bool)>,
) -> Result<()> {
    match fs::symlink_metadata(local_meta_dir) {
        Ok(meta) if !meta.file_type().is_symlink() && meta.is_dir() => {}
        Ok(_) => bail!("{} is not a regular folder", local_meta_dir.display()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    }

    let mut entries: Vec<(String, PathBuf)> = Vec::new();
    for entry in fs::read_dir(local_meta_dir)
        .with_context(|| format!("Failed to read {}", local_meta_dir.display()))?
    {
        let entry = entry?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .with_context(|| format!("Failed to inspect {}", path.display()))?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        entries.push((name, path));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    for (name, src_path) in entries {
        if parse_pack_note_file_name(&name).is_some() {
            let dst_path = theirs_meta_dir.join(&name);
            if fs::symlink_metadata(&dst_path).is_ok() {
                continue;
            }
            let record = read_note_file(&src_path)?
                .ok_or_else(|| anyhow::anyhow!("Missing pack note {}", src_path.display()))?;
            sync_metadata::atomic_write_json(&dst_path, &record)?;
            continue;
        }

        if let Some(local_preset_id) = parse_preset_note_file_name(&name) {
            let Some((mapped_preset_id, _from_local)) = preset_id_map.get(local_preset_id) else {
                continue;
            };
            validate_safe_id_token("preset id", mapped_preset_id)?;
            let dst_path = theirs_meta_dir.join(format!(
                "{PRESET_NOTE_PREFIX}{mapped_preset_id}{FILE_SUFFIX}"
            ));
            if fs::symlink_metadata(&dst_path).is_ok() {
                continue;
            }
            let mut record = read_note_file(&src_path)?
                .ok_or_else(|| anyhow::anyhow!("Missing preset note {}", src_path.display()))?;
            record.scope = CurationNoteScope::Preset;
            record.target_key = mapped_preset_id.clone();
            sync_metadata::atomic_write_json(&dst_path, &record)?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::central_repo;
    use crate::core::skill_store::{ScenarioRecord, SkillRecord};
    use std::sync::MutexGuard;
    use tempfile::{tempdir, TempDir};

    struct TestRepo {
        _lock: MutexGuard<'static, ()>,
        _tmp: TempDir,
        store: SkillStore,
    }

    impl Drop for TestRepo {
        fn drop(&mut self) {
            central_repo::set_test_base_dir_override(None);
        }
    }

    fn test_repo() -> TestRepo {
        let lock = central_repo::test_base_dir_lock();
        let tmp = tempdir().unwrap();
        let base = tmp.path().join("repo");
        central_repo::set_test_base_dir_override(Some(base.clone()));
        fs::create_dir_all(central_repo::skills_dir()).unwrap();
        let store = SkillStore::new(&base.join("test.db")).unwrap();
        TestRepo {
            _lock: lock,
            _tmp: tmp,
            store,
        }
    }

    fn insert_skill(store: &SkillStore, id: &str, source_ref: &str) {
        let dir = central_repo::skills_dir().join(id);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("SKILL.md"), "---\nname: x\n---\n").unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        store
            .insert_skill(&SkillRecord {
                id: id.to_string(),
                name: id.to_string(),
                description: None,
                source_type: "git".to_string(),
                source_ref: Some(source_ref.to_string()),
                source_ref_resolved: None,
                source_subpath: None,
                source_branch: None,
                source_revision: None,
                remote_revision: None,
                central_path: dir.to_string_lossy().to_string(),
                content_hash: None,
                enabled: true,
                created_at: now,
                updated_at: now,
                status: "ok".to_string(),
                update_status: "unknown".to_string(),
                last_checked_at: None,
                last_check_error: None,
            })
            .unwrap();
    }

    fn insert_preset(store: &SkillStore, id: &str, name: &str) {
        let now = chrono::Utc::now().timestamp_millis();
        store
            .insert_scenario(&ScenarioRecord {
                id: id.to_string(),
                name: name.to_string(),
                description: None,
                icon: None,
                sort_order: 0,
                created_at: now,
                updated_at: now,
            })
            .unwrap();
    }

    #[test]
    fn round_trip_all_three_scopes_and_clear_on_empty() {
        let _repo = test_repo();

        let skill_rec = set_curation_note(CurationNoteScope::Skill, "skill-a", "  Keep for audit  ")
            .unwrap()
            .unwrap();
        assert_eq!(skill_rec.note, "Keep for audit");
        assert_eq!(
            get_curation_note(CurationNoteScope::Skill, "skill-a").unwrap(),
            Some(skill_rec.clone())
        );

        let pack_key = "repo:github.com/hkuds/cli-anything";
        let pack_rec = set_curation_note(CurationNoteScope::Pack, pack_key, "Dormant archive pack")
            .unwrap()
            .unwrap();
        assert_eq!(pack_rec.target_key, pack_key);
        let pack_path = note_path_for(CurationNoteScope::Pack, pack_key).unwrap();
        assert!(pack_path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("fork-pack-note."));

        let preset_rec =
            set_curation_note(CurationNoteScope::Preset, "preset-1", "Shared core skills")
                .unwrap()
                .unwrap();
        assert_eq!(
            get_curation_note(CurationNoteScope::Preset, "preset-1").unwrap(),
            Some(preset_rec)
        );

        let all = list_curation_notes(None).unwrap();
        assert_eq!(all.len(), 3);

        // Whitespace-only note deletes the file cleanly.
        assert!(set_curation_note(CurationNoteScope::Skill, "skill-a", "   \n\t ")
            .unwrap()
            .is_none());
        assert!(!note_path_for(CurationNoteScope::Skill, "skill-a")
            .unwrap()
            .exists());
    }

    #[test]
    fn enforces_max_length_and_rejects_path_traversal_keys() {
        let _repo = test_repo();
        let over = "x".repeat(MAX_CURATION_NOTE_CHARS + 1);
        assert!(set_curation_note(CurationNoteScope::Skill, "skill-a", &over).is_err());

        let exact = "x".repeat(MAX_CURATION_NOTE_CHARS);
        assert!(set_curation_note(CurationNoteScope::Skill, "skill-a", &exact).is_ok());

        for bad in ["", "..", "../escape", "a/b", "a\\b", "a.b"] {
            assert!(note_path_for(CurationNoteScope::Skill, bad).is_err(), "{bad:?}");
            assert!(note_path_for(CurationNoteScope::Preset, bad).is_err(), "{bad:?}");
        }
        assert!(note_path_for(CurationNoteScope::Pack, "   ").is_err());
        assert!(note_path_for(CurationNoteScope::Pack, "bad\0key").is_err());
    }

    #[test]
    fn pack_notes_survive_skill_deletion_and_prune_only_when_explicitly_requested() {
        let repo = test_repo();
        let pack_key = "repo:github.com/acme/tools";
        insert_skill(&repo.store, "skill-1", "https://github.com/acme/tools.git");
        set_curation_note(CurationNoteScope::Skill, "skill-1", "Skill rationale").unwrap();
        set_curation_note(CurationNoteScope::Pack, pack_key, "Why we evaluated acme/tools")
            .unwrap();

        crate::commands::skills::delete_managed_skills_by_ids(
            &repo.store,
            &["skill-1".to_string()],
        )
        .unwrap();

        // Skill note is swept by ForkConcern::CurationNote; pack note stays.
        assert!(get_curation_note(CurationNoteScope::Skill, "skill-1")
            .unwrap()
            .is_none());
        assert!(get_curation_note(CurationNoteScope::Pack, pack_key)
            .unwrap()
            .is_some());

        // Dry-run prune reports it without deleting.
        let dry = prune_unused_pack_notes(&repo.store, true).unwrap();
        assert_eq!(dry, vec![pack_key.to_string()]);
        assert!(get_curation_note(CurationNoteScope::Pack, pack_key)
            .unwrap()
            .is_some());

        // Applying prune deletes it.
        let pruned = prune_unused_pack_notes(&repo.store, false).unwrap();
        assert_eq!(pruned, vec![pack_key.to_string()]);
        assert!(get_curation_note(CurationNoteScope::Pack, pack_key)
            .unwrap()
            .is_none());
    }

    #[test]
    fn preset_note_sweeps_orphans_on_write_all_from_db_and_respects_deferred_reindex() {
        let repo = test_repo();
        insert_preset(&repo.store, "alive-preset", "Alive");
        set_curation_note(CurationNoteScope::Preset, "alive-preset", "Keep me").unwrap();
        set_curation_note(CurationNoteScope::Preset, "orphan-preset", "Sweep me").unwrap();

        // While a reindex failure blocks deletions, orphan preset notes stay intact.
        crate::core::reindex_guard::record_reindex_outcome(&Err(anyhow::anyhow!("simulated")));
        sync_metadata::write_all_from_db(&repo.store).unwrap();
        assert!(get_curation_note(CurationNoteScope::Preset, "orphan-preset")
            .unwrap()
            .is_some());

        // Once reindex succeeds and deletions are allowed, orphan preset note is swept.
        crate::core::reindex_guard::record_reindex_outcome(&Ok(()));
        sync_metadata::write_all_from_db(&repo.store).unwrap();
        assert!(get_curation_note(CurationNoteScope::Preset, "alive-preset")
            .unwrap()
            .is_some());
        assert!(get_curation_note(CurationNoteScope::Preset, "orphan-preset")
            .unwrap()
            .is_none());
    }

    #[test]
    fn carry_local_curation_notes_copies_pack_notes_and_remaps_preset_notes() {
        let tmp = tempdir().unwrap();
        let local = tmp.path().join("local");
        let theirs = tmp.path().join("theirs");
        fs::create_dir_all(&local).unwrap();
        fs::create_dir_all(&theirs).unwrap();

        let pack_key = "repo:github.com/owner/pack";
        let pack_file = format!("{PACK_NOTE_PREFIX}{}{FILE_SUFFIX}", pack_key_hash_16(pack_key));
        let pack_rec = CurationNoteRecord {
            schema_version: 1,
            scope: CurationNoteScope::Pack,
            target_key: pack_key.to_string(),
            note: "Local pack rationale".to_string(),
            updated_at: 100,
        };
        sync_metadata::atomic_write_json(&local.join(&pack_file), &pack_rec).unwrap();

        let local_preset_rec = CurationNoteRecord {
            schema_version: 1,
            scope: CurationNoteScope::Preset,
            target_key: "local-p1".to_string(),
            note: "Local preset rationale".to_string(),
            updated_at: 200,
        };
        sync_metadata::atomic_write_json(
            &local.join("fork-preset-note.local-p1.json"),
            &local_preset_rec,
        )
        .unwrap();

        let mut preset_map = HashMap::new();
        preset_map.insert("local-p1".to_string(), ("remote-p9".to_string(), true));

        carry_local_curation_notes(&local, &theirs, &preset_map).unwrap();

        let carried_pack: CurationNoteRecord =
            serde_json::from_slice(&fs::read(theirs.join(&pack_file)).unwrap()).unwrap();
        assert_eq!(carried_pack.note, "Local pack rationale");

        let carried_preset: CurationNoteRecord = serde_json::from_slice(
            &fs::read(theirs.join("fork-preset-note.remote-p9.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(carried_preset.target_key, "remote-p9");
        assert_eq!(carried_preset.note, "Local preset rationale");
        assert!(!theirs.join("fork-preset-note.local-p1.json").exists());
    }
}
