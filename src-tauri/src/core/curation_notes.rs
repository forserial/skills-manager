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
//!   deletion and validated/remapped on first-connect clone).
//! - Pack scope:   `.skills-manager/fork-pack-note.<sha256_hex_16(pack_key)>.json`
//!   (preserved when skills are deleted; cleared explicitly or pruned via
//!   `prune_unused_pack_notes`).
//! - Preset scope: `.skills-manager/fork-preset-note.<preset_id>.json`
//!   (removed on preset deletion, swept on orphan sweep when `deletions_allowed`,
//!   and remapped by preset ID during first-connect clone carry).
//!
//! Security & integrity invariants:
//! - Every operation preflights both the skills library root and `.skills-manager`
//!   via `symlink_metadata`, failing closed on symlinks, Windows junctions, or
//!   reparse points before reading, writing, or unlinking (`CODEX-W10-W1-19`).
//! - Every file open refuses links (`O_NOFOLLOW` / `FILE_FLAG_OPEN_REPARSE_POINT`)
//!   and reads via `Read::take(MAX_CURATION_NOTE_FILE_BYTES + 1)` (`CODEX-W10-W1-17`).
//! - Every read, list, write, clear, carry, and prune verifies embedded
//!   `(schema_version, scope, target_key)` against the file address (`AGY-W10-W1-5`,
//!   `CODEX-W10-W1-8`), preserving conflicting files and returning explicit errors
//!   or diagnostics.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};

use super::central_repo;
use super::fork_files::{self, ForkConcern};
use super::packs;
use super::repo_lock::RepoLock;
use super::skill_store::{SkillRecord, SkillStore};
use super::sync_metadata;

pub const CURATION_NOTE_SCHEMA_VERSION: u32 = 1;
pub const MAX_CURATION_NOTE_CHARS: usize = 4000;
/// Maximum raw JSON file size accepted for a single portable curation note.
pub const MAX_CURATION_NOTE_FILE_BYTES: u64 = 64 * 1024;

pub(crate) const SKILL_NOTE_STEM: &str = "fork-curation-note";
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

/// Returns true when `meta` (from `fs::symlink_metadata` or an open handle)
/// represents a symlink or Windows reparse point / junction.
pub(crate) fn is_symlink_or_reparse(meta: &fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Verify that `path`, if present, is a plain real directory (never a symlink,
/// Windows junction/reparse point, or non-directory). Returns `Ok(true)` if it
/// exists as a real directory, `Ok(false)` if absent.
pub(crate) fn preflight_real_dir(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if is_symlink_or_reparse(&meta) || !meta.is_dir() {
                bail!(
                    "Refusing curation note operation: '{}' is a symlink, junction, or non-directory",
                    path.display()
                );
            }
            Ok(true)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err).with_context(|| format!("Failed to inspect '{}'", path.display())),
    }
}

/// Fail closed if either the skills library root or `.skills-manager` metadata
/// root is a symlink, Windows junction/reparse point, or non-directory
/// (`CODEX-W10-W1-19`). Returns `Ok(true)` when `.skills-manager` exists as a
/// verified real directory, `Ok(false)` when `.skills-manager` does not exist.
pub(crate) fn preflight_metadata_root() -> Result<bool> {
    let skills_root = central_repo::skills_dir();
    preflight_real_dir(&skills_root)?;
    let meta_dir = sync_metadata::metadata_dir();
    preflight_real_dir(&meta_dir)
}

/// Open a regular file without following leaf symlinks or Windows reparse points,
/// using platform `libc::O_NOFOLLOW` on Unix and `FILE_FLAG_OPEN_REPARSE_POINT`
/// on Windows. Returns `Ok(None)` when absent.
pub(crate) fn open_regular_file_no_follow_io(path: &Path) -> std::io::Result<Option<(File, fs::Metadata)>> {
    let pre_meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    if is_symlink_or_reparse(&pre_meta) || !pre_meta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "path is a symlink, reparse point, or non-regular file",
        ));
    }

    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }

    let file = match opts.open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let handle_meta = file.metadata()?;
    if is_symlink_or_reparse(&handle_meta) || !handle_meta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "open handle is a symlink, reparse point, or non-regular file",
        ));
    }
    Ok(Some((file, handle_meta)))
}

/// Open a regular file without following symlinks or Windows reparse points.
fn open_regular_file_no_follow(path: &Path) -> Result<Option<(File, fs::Metadata)>> {
    open_regular_file_no_follow_io(path)
        .with_context(|| format!("Refusing to read curation note file {}", path.display()))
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

/// Validate target key syntax for the given scope without touching disk (`AGY-W10-W2-6`).
pub fn validate_target_key_syntax(scope: CurationNoteScope, target_key: &str) -> Result<String> {
    normalize_target_key(scope, target_key)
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

pub(crate) fn parse_preset_note_file_name(file_name: &str) -> Option<&str> {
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

fn remove_regular_file_no_follow(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if is_symlink_or_reparse(&meta) || !meta.is_file() {
                bail!(
                    "Refusing to remove non-regular curation note file {}",
                    path.display()
                );
            }
            match fs::remove_file(path) {
                Ok(()) => Ok(true),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
                Err(err) => Err(err.into()),
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err.into()),
    }
}

/// Validate a deserialized curation note payload against schema, bounds, and
/// expected file address (`AGY-W10-W1-5`, `CODEX-W10-W1-8`, `CODEX-W10-W1-17`).
fn validate_record_for_address(
    path: &Path,
    record: &CurationNoteRecord,
    expected_scope: CurationNoteScope,
    address_token: &str,
) -> Result<()> {
    if record.schema_version != CURATION_NOTE_SCHEMA_VERSION {
        bail!(
            "Unsupported curation note schema_version {} in {} (expected {})",
            record.schema_version,
            path.display(),
            CURATION_NOTE_SCHEMA_VERSION
        );
    }
    if record.scope != expected_scope {
        bail!(
            "Curation note scope mismatch in {}: expected {:?}, found {:?}",
            path.display(),
            expected_scope,
            record.scope
        );
    }
    let normalized_key = normalize_target_key(expected_scope, &record.target_key)
        .with_context(|| format!("Invalid target_key in {}", path.display()))?;
    if normalized_key != record.target_key {
        bail!(
            "Non-canonical target_key {:?} in {}",
            record.target_key,
            path.display()
        );
    }

    match expected_scope {
        CurationNoteScope::Skill | CurationNoteScope::Preset => {
            if record.target_key != address_token {
                bail!(
                    "Curation note ownership mismatch in {}: filename targets {:?} but payload targets {:?}",
                    path.display(),
                    address_token,
                    record.target_key
                );
            }
        }
        CurationNoteScope::Pack => {
            let computed = pack_key_hash_16(&record.target_key);
            if !computed.eq_ignore_ascii_case(address_token) {
                bail!(
                    "Pack curation note ownership mismatch in {}: filename hash {:?} does not match hash {:?} for {:?}",
                    path.display(),
                    address_token,
                    computed,
                    record.target_key
                );
            }
        }
    }

    let trimmed_note = record.note.trim();
    if trimmed_note.is_empty() {
        bail!("Empty curation note in {}", path.display());
    }
    let char_count = trimmed_note.chars().count();
    if char_count > MAX_CURATION_NOTE_CHARS {
        bail!(
            "Curation note in {} exceeds maximum length ({char_count} > {MAX_CURATION_NOTE_CHARS} characters)",
            path.display()
        );
    }
    Ok(())
}

/// Bounded no-follow read + full schema/size/address validation of one note file.
fn read_validated_note_file(
    path: &Path,
    expected_scope: CurationNoteScope,
    address_token: &str,
) -> Result<Option<CurationNoteRecord>> {
    let Some((file, meta)) = open_regular_file_no_follow(path)? else {
        return Ok(None);
    };
    if meta.len() > MAX_CURATION_NOTE_FILE_BYTES {
        bail!(
            "Curation note file {} exceeds maximum size ({} > {} bytes)",
            path.display(),
            meta.len(),
            MAX_CURATION_NOTE_FILE_BYTES
        );
    }
    let mut raw = Vec::with_capacity((meta.len() as usize).min(MAX_CURATION_NOTE_FILE_BYTES as usize));
    file.take(MAX_CURATION_NOTE_FILE_BYTES + 1)
        .read_to_end(&mut raw)
        .with_context(|| format!("Failed to read {}", path.display()))?;
    if raw.len() as u64 > MAX_CURATION_NOTE_FILE_BYTES {
        bail!(
            "Curation note file {} grew past maximum size ({} bytes)",
            path.display(),
            MAX_CURATION_NOTE_FILE_BYTES
        );
    }

    let parsed: CurationNoteRecord = serde_json::from_slice(&raw)
        .with_context(|| format!("Invalid curation note file {}", path.display()))?;
    validate_record_for_address(path, &parsed, expected_scope, address_token)?;
    Ok(Some(parsed))
}

fn address_token_for(scope: CurationNoteScope, key: &str) -> String {
    match scope {
        CurationNoteScope::Skill | CurationNoteScope::Preset => key.to_string(),
        CurationNoteScope::Pack => pack_key_hash_16(key),
    }
}

/// Verify an existing file at `path` (if any) belongs to `(scope, key)` before
/// overwriting or unlinking it (`CODEX-W10-W1-8`).
fn verify_existing_ownership_before_mutation(
    path: &Path,
    scope: CurationNoteScope,
    key: &str,
) -> Result<bool> {
    let token = address_token_for(scope, key);
    let Some(existing) = read_validated_note_file(path, scope, &token).with_context(|| {
        format!(
            "Refusing to overwrite or remove conflicting/corrupt curation note file {}",
            path.display()
        )
    })?
    else {
        return Ok(false);
    };
    if existing.scope != scope || existing.target_key != key {
        bail!(
            "Refusing curation note mutation on {}: existing file belongs to ({:?}, {:?}), not ({:?}, {:?})",
            path.display(),
            existing.scope,
            existing.target_key,
            scope,
            key
        );
    }
    Ok(true)
}

/// Read a single curation note. Returns `Ok(None)` when absent; returns `Err`
/// on linked metadata roots, oversized/malformed files, or ownership conflicts.
pub fn get_curation_note(
    scope: CurationNoteScope,
    target_key: &str,
) -> Result<Option<CurationNoteRecord>> {
    let key = normalize_target_key(scope, target_key)?;
    if !preflight_metadata_root()? {
        return Ok(None);
    }
    let path = note_path_for(scope, &key)?;
    let token = address_token_for(scope, &key);
    let Some(record) = read_validated_note_file(&path, scope, &token)? else {
        return Ok(None);
    };
    if record.target_key != key {
        bail!(
            "Curation note ownership conflict in {}: expected target_key {:?}, found {:?}",
            path.display(),
            key,
            record.target_key
        );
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
    preflight_metadata_root()?;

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
    verify_existing_ownership_before_mutation(&path, scope, &key)?;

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
    if !preflight_metadata_root()? {
        return Ok(false);
    }
    let path = note_path_for(scope, &key)?;
    if !verify_existing_ownership_before_mutation(&path, scope, &key)? {
        return Ok(false);
    }
    remove_regular_file_no_follow(&path)
}

/// List all valid portable curation notes together with diagnostic strings for
/// any conflicting, oversized, linked, or malformed note files skipped on disk
/// (`CODEX-W10-W1-8`, `CODEX-W10-W1-17`).
pub fn list_curation_notes_with_diagnostics(
    scope_filter: Option<CurationNoteScope>,
) -> Result<(Vec<CurationNoteRecord>, Vec<String>)> {
    if !preflight_metadata_root()? {
        return Ok((Vec::new(), Vec::new()));
    }
    let dir = sync_metadata::metadata_dir();

    let mut notes = Vec::new();
    let mut diagnostics = Vec::new();
    let mut entries: Vec<(String, PathBuf)> = Vec::new();
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        if let Some(name) = entry.file_name().to_str().map(str::to_string) {
            entries.push((name, entry.path()));
        }
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    for (name, path) in entries {
        let parsed_addr = if let Some(skill_id) = parse_skill_note_file_name(&name) {
            Some((CurationNoteScope::Skill, skill_id.to_string()))
        } else if let Some(hash) = parse_pack_note_file_name(&name) {
            Some((CurationNoteScope::Pack, hash.to_string()))
        } else if let Some(preset_id) = parse_preset_note_file_name(&name) {
            Some((CurationNoteScope::Preset, preset_id.to_string()))
        } else {
            None
        };
        let Some((detected_scope, addr_token)) = parsed_addr else {
            continue;
        };
        if scope_filter.is_some_and(|want| want != detected_scope) {
            continue;
        }

        match read_validated_note_file(&path, detected_scope, &addr_token) {
            Ok(Some(record)) => notes.push(record),
            Ok(None) => {}
            Err(err) => {
                let diag = format!("Skipped invalid/conflicting curation note {name}: {err:#}");
                log::warn!("curation_notes: {diag}");
                diagnostics.push(diag);
            }
        }
    }

    notes.sort_by(|a, b| a.scope.cmp(&b.scope).then_with(|| a.target_key.cmp(&b.target_key)));
    Ok((notes, diagnostics))
}

/// List all valid portable curation notes, optionally filtered to one scope.
pub fn list_curation_notes(scope_filter: Option<CurationNoteScope>) -> Result<Vec<CurationNoteRecord>> {
    let (notes, _diagnostics) = list_curation_notes_with_diagnostics(scope_filter)?;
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

/// Strict `target_key -> note` lookup map for one scope that fails closed if
/// any note file in that scope is unreadable, oversized, malformed, linked, or
/// fails address-vs-payload ownership verification (`CODEX-W10-W1-13`).
pub fn curation_notes_map_strict(scope: CurationNoteScope) -> Result<HashMap<String, String>> {
    let (notes, diagnostics) = list_curation_notes_with_diagnostics(Some(scope))?;
    if !diagnostics.is_empty() {
        bail!(
            "Failed to read {} {:?} curation note file(s): {}",
            diagnostics.len(),
            scope,
            diagnostics.join("; ")
        );
    }
    Ok(notes
        .into_iter()
        .map(|rec| (rec.target_key, rec.note))
        .collect())
}

/// Remove a preset's curation note file when the preset is deleted.
/// Caller holds `RepoLock`.
pub(crate) fn on_preset_deleted_curation_note_unlocked(preset_id: &str) -> Result<()> {
    let Ok(key) = normalize_target_key(CurationNoteScope::Preset, preset_id) else {
        return Ok(());
    };
    if !preflight_metadata_root()? {
        return Ok(());
    }
    let path = note_path_for(CurationNoteScope::Preset, &key)?;
    match read_validated_note_file(&path, CurationNoteScope::Preset, &key) {
        Ok(Some(rec)) if rec.target_key == key => {
            remove_regular_file_no_follow(&path)?;
        }
        Ok(None) => {}
        Ok(Some(_)) | Err(_) => {
            // Preserve conflicting or non-regular files rather than blindly unlinking.
            log::warn!(
                "curation_notes: preserving conflicting/unreadable preset note {} during delete",
                path.display()
            );
        }
    }
    Ok(())
}

/// Lossless SQLite query for all live preset IDs, propagating every query and
/// row-decode error so malformed optional columns never cause false orphan
/// deletion (`CODEX-W10-W1-18`).
fn query_live_preset_ids_strict(store: &SkillStore) -> Result<HashSet<String>> {
    let ids = store.in_read_transaction(|conn| {
        let mut stmt = conn.prepare("SELECT id FROM scenarios")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<HashSet<String>>>()
    })?;
    Ok(ids)
}

/// Lossless SQLite query for live pack keys from `skills` identity columns,
/// propagating every query/row error (`CODEX-W10-W1-18`).
fn query_live_pack_keys_strict(store: &SkillStore) -> Result<HashSet<String>> {
    let keys = store.in_read_transaction(|conn| {
        let mut stmt = conn.prepare(
            "SELECT id, name, source_type, source_ref, source_ref_resolved, central_path
             FROM skills",
        )?;
        let rows = stmt.query_map([], |row| {
            let rec = SkillRecord {
                id: row.get(0)?,
                name: row.get(1)?,
                description: None,
                source_type: row.get(2)?,
                source_ref: row.get(3)?,
                source_ref_resolved: row.get(4)?,
                source_subpath: None,
                source_branch: None,
                source_revision: None,
                remote_revision: None,
                central_path: row.get(5)?,
                content_hash: None,
                enabled: true,
                created_at: 0,
                updated_at: 0,
                status: "ok".to_string(),
                update_status: "unknown".to_string(),
                last_checked_at: None,
                last_check_error: None,
            };
            Ok(packs::derive_skill_pack(&rec).pack_key)
        })?;
        rows.collect::<rusqlite::Result<HashSet<String>>>()
    })?;
    Ok(keys)
}

/// Remove `fork-preset-note.<id>.json` files whose preset no longer exists in
/// `scenarios`. Caller holds `RepoLock` and verifies `deletions_allowed`.
pub(crate) fn sweep_orphan_preset_notes_unlocked(store: &SkillStore) -> Result<()> {
    if !preflight_metadata_root()? {
        return Ok(());
    }
    let live = query_live_preset_ids_strict(store)?;
    let dir = sync_metadata::metadata_dir();

    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if is_symlink_or_reparse(&meta) || !meta.is_file() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let Some(preset_id) = parse_preset_note_file_name(&name) else {
            continue;
        };
        if live.contains(preset_id) {
            continue;
        }
        match read_validated_note_file(&path, CurationNoteScope::Preset, preset_id) {
            Ok(Some(rec)) if rec.target_key == preset_id => {
                remove_regular_file_no_follow(&path)?;
            }
            Ok(_) | Err(_) => {
                log::warn!(
                    "curation_notes: preserving conflicting/invalid preset note {} during orphan sweep",
                    path.display()
                );
            }
        }
    }
    Ok(())
}

/// Explicitly prune pack curation notes whose `pack_key` currently has zero
/// skills in the library. Pack notes are never swept automatically so a note
/// explaining why a rejected pack was removed stays intact until pruned.
///
/// Acquires `RepoLock` BEFORE querying live packs or scanning disk when
/// `dry_run == false` (`CODEX-W10-W1-14`), uses lossless SQL (`CODEX-W10-W1-18`),
/// and verifies ownership on every file before unlinking (`CODEX-W10-W1-8`).
pub fn prune_unused_pack_notes(store: &SkillStore, dry_run: bool) -> Result<Vec<String>> {
    let _lock = if dry_run {
        None
    } else {
        Some(RepoLock::acquire_foreground("prune unused pack notes")?)
    };

    if !preflight_metadata_root()? {
        return Ok(Vec::new());
    }
    let live_packs = query_live_pack_keys_strict(store)?;
    let dir = sync_metadata::metadata_dir();

    let mut to_prune: Vec<(String, PathBuf)> = Vec::new();
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if is_symlink_or_reparse(&meta) || !meta.is_file() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let Some(file_hash) = parse_pack_note_file_name(&name) else {
            continue;
        };
        match read_validated_note_file(&path, CurationNoteScope::Pack, file_hash) {
            Ok(Some(record)) if !live_packs.contains(&record.target_key) => {
                to_prune.push((record.target_key, path));
            }
            Ok(_) => {}
            Err(err) => {
                log::warn!(
                    "curation_notes: preserving conflicting/invalid pack note {} during prune: {err:#}",
                    path.display()
                );
            }
        }
    }
    to_prune.sort_by(|a, b| a.0.cmp(&b.0));

    if !dry_run {
        for (_, path) in &to_prune {
            remove_regular_file_no_follow(path)?;
        }
    }

    Ok(to_prune.into_iter().map(|(key, _)| key).collect())
}

/// First-connect clone carry helper called by `core/clone_metadata_carry.rs`:
/// - Preflights both `local_meta_dir` and `theirs_meta_dir` as real non-link
///   directories (`CODEX-W10-W1-19`).
/// - Validates every carried skill, pack, and preset note (schema, size,
///   ownership, bounds) before writing (`CODEX-W10-W1-17`, `CODEX-W10-W1-8`).
/// - Carries skill curation notes for both local-only skills AND same-path
///   remapped skills (`local_id != theirs_id`, `CODEX-W10-W1-16`), updating
///   `target_key` to the destination ID when absent on `theirs`.
/// - Canonicalizes pack note filenames to lowercase hex and checks existing
///   destination filenames case-insensitively (`AGY-W10-W1-5`).
pub(crate) fn carry_local_curation_notes(
    local_meta_dir: &Path,
    theirs_meta_dir: &Path,
    skill_id_map: &BTreeMap<String, String>,
    preset_id_map: &HashMap<String, (String, bool)>,
) -> Result<()> {
    if !preflight_real_dir(local_meta_dir)? {
        return Ok(());
    }
    if !preflight_real_dir(theirs_meta_dir)? {
        bail!(
            "Refusing curation note carry: destination {} does not exist as a real directory",
            theirs_meta_dir.display()
        );
    }

    // Pre-index existing destination filenames case-insensitively so Linux and
    // Windows behave identically and case-variant duplicates cannot be written.
    let mut existing_lower: HashSet<String> = HashSet::new();
    for entry in fs::read_dir(theirs_meta_dir)
        .with_context(|| format!("Failed to read {}", theirs_meta_dir.display()))?
    {
        let entry = entry?;
        if let Some(name) = entry.file_name().to_str() {
            existing_lower.insert(name.to_ascii_lowercase());
        }
    }

    let mut entries: Vec<(String, PathBuf)> = Vec::new();
    for entry in fs::read_dir(local_meta_dir)
        .with_context(|| format!("Failed to read {}", local_meta_dir.display()))?
    {
        let entry = entry?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .with_context(|| format!("Failed to inspect {}", path.display()))?;
        if is_symlink_or_reparse(&meta) || !meta.is_file() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        entries.push((name, path));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    for (name, src_path) in entries {
        if let Some(local_skill_id) = parse_skill_note_file_name(&name) {
            let Some(mapped_skill_id) = skill_id_map.get(local_skill_id) else {
                continue;
            };
            validate_safe_id_token("skill id", mapped_skill_id)?;
            let dst_name = format!("{SKILL_NOTE_PREFIX}{mapped_skill_id}{FILE_SUFFIX}");
            if existing_lower.contains(&dst_name.to_ascii_lowercase()) {
                continue;
            }
            let Some(mut record) =
                read_validated_note_file(&src_path, CurationNoteScope::Skill, local_skill_id)?
            else {
                continue;
            };
            record.scope = CurationNoteScope::Skill;
            record.target_key = mapped_skill_id.clone();
            sync_metadata::atomic_write_json(&theirs_meta_dir.join(&dst_name), &record)?;
            existing_lower.insert(dst_name.to_ascii_lowercase());
            continue;
        }

        if let Some(file_hash) = parse_pack_note_file_name(&name) {
            let Some(record) =
                read_validated_note_file(&src_path, CurationNoteScope::Pack, file_hash)?
            else {
                continue;
            };
            let canonical_name = format!(
                "{PACK_NOTE_PREFIX}{}{FILE_SUFFIX}",
                pack_key_hash_16(&record.target_key)
            );
            if existing_lower.contains(&canonical_name.to_ascii_lowercase()) {
                continue;
            }
            sync_metadata::atomic_write_json(&theirs_meta_dir.join(&canonical_name), &record)?;
            existing_lower.insert(canonical_name.to_ascii_lowercase());
            continue;
        }

        if let Some(local_preset_id) = parse_preset_note_file_name(&name) {
            let Some((mapped_preset_id, _from_local)) = preset_id_map.get(local_preset_id) else {
                continue;
            };
            validate_safe_id_token("preset id", mapped_preset_id)?;
            let dst_name = format!("{PRESET_NOTE_PREFIX}{mapped_preset_id}{FILE_SUFFIX}");
            if existing_lower.contains(&dst_name.to_ascii_lowercase()) {
                continue;
            }
            let Some(mut record) =
                read_validated_note_file(&src_path, CurationNoteScope::Preset, local_preset_id)?
            else {
                continue;
            };
            record.scope = CurationNoteScope::Preset;
            record.target_key = mapped_preset_id.clone();
            sync_metadata::atomic_write_json(&theirs_meta_dir.join(&dst_name), &record)?;
            existing_lower.insert(dst_name.to_ascii_lowercase());
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::skill_store::ScenarioRecord;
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

    fn create_dir_link_for_test(target: &Path, link: &Path) {
        #[cfg(windows)]
        {
            junction::create(target, link).unwrap();
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).unwrap();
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
    fn pack_notes_survive_skill_deletion_and_prune_respects_live_packs() {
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

        // If the pack becomes live again before apply, prune preserves its note (CODEX-W10-W1-14).
        insert_skill(&repo.store, "skill-2", "https://github.com/acme/tools.git");
        let after_revive = prune_unused_pack_notes(&repo.store, false).unwrap();
        assert!(after_revive.is_empty());
        assert!(get_curation_note(CurationNoteScope::Pack, pack_key)
            .unwrap()
            .is_some());

        // Removing the live skill again allows apply to prune cleanly.
        crate::commands::skills::delete_managed_skills_by_ids(
            &repo.store,
            &["skill-2".to_string()],
        )
        .unwrap();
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
    fn linked_metadata_root_refuses_all_curation_operations_and_preserves_outside_files() {
        let repo = test_repo();
        insert_preset(&repo.store, "p1", "Preset 1");

        let outside = repo._tmp.path().join("outside-meta");
        fs::create_dir_all(&outside).unwrap();
        let sentinel_preset = outside.join("fork-preset-note.orphan.json");
        let sentinel_pack_key = "repo:github.com/outside/pack";
        let sentinel_pack = outside.join(format!(
            "{PACK_NOTE_PREFIX}{}{FILE_SUFFIX}",
            pack_key_hash_16(sentinel_pack_key)
        ));
        let sentinel_skill = outside.join("fork-curation-note.s1.json");

        sync_metadata::atomic_write_json(
            &sentinel_preset,
            &CurationNoteRecord {
                schema_version: 1,
                scope: CurationNoteScope::Preset,
                target_key: "orphan".to_string(),
                note: "outside preset sentinel".to_string(),
                updated_at: 1,
            },
        )
        .unwrap();
        sync_metadata::atomic_write_json(
            &sentinel_pack,
            &CurationNoteRecord {
                schema_version: 1,
                scope: CurationNoteScope::Pack,
                target_key: sentinel_pack_key.to_string(),
                note: "outside pack sentinel".to_string(),
                updated_at: 1,
            },
        )
        .unwrap();
        sync_metadata::atomic_write_json(
            &sentinel_skill,
            &CurationNoteRecord {
                schema_version: 1,
                scope: CurationNoteScope::Skill,
                target_key: "s1".to_string(),
                note: "outside skill sentinel".to_string(),
                updated_at: 1,
            },
        )
        .unwrap();

        let meta_dir = sync_metadata::metadata_dir();
        if meta_dir.exists() {
            fs::remove_dir_all(&meta_dir).unwrap();
        }
        create_dir_link_for_test(&outside, &meta_dir);

        // Every read/write/clear/list/prune/sweep/carry operation must fail closed.
        assert!(get_curation_note(CurationNoteScope::Skill, "s1").is_err());
        assert!(list_curation_notes(None).is_err());
        assert!(set_curation_note(CurationNoteScope::Skill, "s1", "overwrite").is_err());
        assert!(clear_curation_note(CurationNoteScope::Skill, "s1").is_err());
        assert!(prune_unused_pack_notes(&repo.store, false).is_err());
        assert!(sweep_orphan_preset_notes_unlocked(&repo.store).is_err());
        assert!(on_preset_deleted_curation_note_unlocked("orphan").is_err());
        assert!(carry_local_curation_notes(
            &meta_dir,
            &repo._tmp.path().join("dst"),
            &BTreeMap::new(),
            &HashMap::new()
        )
        .is_err());

        // All outside sentinel files survive untouched.
        assert!(sentinel_preset.exists());
        assert!(sentinel_pack.exists());
        assert!(sentinel_skill.exists());
    }

    #[test]
    fn ownership_conflict_and_oversized_or_unsupported_notes_are_rejected_and_preserved() {
        let _repo = test_repo();
        let meta_dir = sync_metadata::metadata_dir();
        fs::create_dir_all(&meta_dir).unwrap();

        // 1. Misplaced skill note: filename says `skill-a`, payload says `skill-b`.
        let bad_skill_path = meta_dir.join("fork-curation-note.skill-a.json");
        sync_metadata::atomic_write_json(
            &bad_skill_path,
            &CurationNoteRecord {
                schema_version: 1,
                scope: CurationNoteScope::Skill,
                target_key: "skill-b".to_string(),
                note: "impersonation".to_string(),
                updated_at: 1,
            },
        )
        .unwrap();

        // 2. Pack note with conflicting embedded target_key at `pack-a`'s hash slot.
        let pack_a = "repo:github.com/acme/pack-a";
        let pack_b = "repo:github.com/acme/pack-b";
        let bad_pack_path = note_path_for(CurationNoteScope::Pack, pack_a).unwrap();
        sync_metadata::atomic_write_json(
            &bad_pack_path,
            &CurationNoteRecord {
                schema_version: 1,
                scope: CurationNoteScope::Pack,
                target_key: pack_b.to_string(),
                note: "conflicting owner".to_string(),
                updated_at: 1,
            },
        )
        .unwrap();

        // 3. Oversized note (> 4000 chars) and unsupported schema_version (99).
        let over_path = meta_dir.join("fork-curation-note.oversized.json");
        sync_metadata::atomic_write_json(
            &over_path,
            &CurationNoteRecord {
                schema_version: 1,
                scope: CurationNoteScope::Skill,
                target_key: "oversized".to_string(),
                note: "z".repeat(MAX_CURATION_NOTE_CHARS + 5),
                updated_at: 1,
            },
        )
        .unwrap();
        let future_path = meta_dir.join("fork-curation-note.future.json");
        sync_metadata::atomic_write_json(
            &future_path,
            &CurationNoteRecord {
                schema_version: 99,
                scope: CurationNoteScope::Skill,
                target_key: "future".to_string(),
                note: "future version".to_string(),
                updated_at: 1,
            },
        )
        .unwrap();

        // get/set/clear refuse to touch conflicting or invalid records and preserve them.
        assert!(get_curation_note(CurationNoteScope::Skill, "skill-a").is_err());
        assert!(set_curation_note(CurationNoteScope::Skill, "skill-a", "new").is_err());
        assert!(clear_curation_note(CurationNoteScope::Skill, "skill-a").is_err());
        assert!(get_curation_note(CurationNoteScope::Pack, pack_a).is_err());
        assert!(set_curation_note(CurationNoteScope::Pack, pack_a, "new").is_err());
        assert!(clear_curation_note(CurationNoteScope::Pack, pack_a).is_err());
        assert!(get_curation_note(CurationNoteScope::Skill, "oversized").is_err());
        assert!(get_curation_note(CurationNoteScope::Skill, "future").is_err());

        // list_curation_notes_with_diagnostics skips all 4 and emits diagnostics for each.
        let (valid, diags) = list_curation_notes_with_diagnostics(None).unwrap();
        assert!(valid.is_empty(), "none of the conflicting/invalid notes should load: {valid:?}");
        assert_eq!(diags.len(), 4, "{diags:?}");

        // Conflicting files are still preserved intact on disk.
        assert!(bad_skill_path.exists());
        assert!(bad_pack_path.exists());
        assert!(over_path.exists());
        assert!(future_path.exists());
    }

    #[test]
    fn orphan_preset_sweep_preserves_note_when_optional_scenario_column_is_malformed() {
        let repo = test_repo();
        insert_preset(&repo.store, "p-malformed", "Good");
        set_curation_note(CurationNoteScope::Preset, "p-malformed", "Keep despite bad col")
            .unwrap();

        // Corrupt a non-identity optional column (`sort_order`) with wrong SQLite storage
        // class (TEXT instead of INTEGER): `get_all_scenarios()` drops the row, but our
        // lossless `SELECT id FROM scenarios` query still sees `p-malformed` as live!
        repo.store
            .in_write_transaction(|conn| {
                conn.execute(
                    "UPDATE scenarios SET sort_order = 'not-an-int' WHERE id = 'p-malformed'",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        assert!(
            repo.store.get_all_scenarios().unwrap().is_empty(),
            "sanity check: lossy get_all_scenarios drops the row"
        );

        sweep_orphan_preset_notes_unlocked(&repo.store).unwrap();
        assert!(
            get_curation_note(CurationNoteScope::Preset, "p-malformed")
                .unwrap()
                .is_some(),
            "lossless orphan sweep must preserve p-malformed's preset note"
        );
    }

    #[test]
    fn carry_local_curation_notes_canonicalizes_hex_and_remaps_skills_and_presets() {
        let tmp = tempdir().unwrap();
        let local = tmp.path().join("local");
        let theirs = tmp.path().join("theirs");
        fs::create_dir_all(&local).unwrap();
        fs::create_dir_all(&theirs).unwrap();

        let pack_key = "repo:github.com/owner/pack";
        let upper_pack_file = format!(
            "{PACK_NOTE_PREFIX}{}{FILE_SUFFIX}",
            pack_key_hash_16(pack_key).to_ascii_uppercase()
        );
        let canonical_pack_file =
            format!("{PACK_NOTE_PREFIX}{}{FILE_SUFFIX}", pack_key_hash_16(pack_key));
        sync_metadata::atomic_write_json(
            &local.join(&upper_pack_file),
            &CurationNoteRecord {
                schema_version: 1,
                scope: CurationNoteScope::Pack,
                target_key: pack_key.to_string(),
                note: "Local pack rationale".to_string(),
                updated_at: 100,
            },
        )
        .unwrap();

        // Same-path skill merged from local-s1 -> remote-s9 (theirs has no note).
        sync_metadata::atomic_write_json(
            &local.join("fork-curation-note.local-s1.json"),
            &CurationNoteRecord {
                schema_version: 1,
                scope: CurationNoteScope::Skill,
                target_key: "local-s1".to_string(),
                note: "Local skill rationale".to_string(),
                updated_at: 150,
            },
        )
        .unwrap();

        // Same-path skill where theirs ALREADY has a note (must not be overwritten).
        sync_metadata::atomic_write_json(
            &local.join("fork-curation-note.local-s2.json"),
            &CurationNoteRecord {
                schema_version: 1,
                scope: CurationNoteScope::Skill,
                target_key: "local-s2".to_string(),
                note: "Local should lose".to_string(),
                updated_at: 160,
            },
        )
        .unwrap();
        sync_metadata::atomic_write_json(
            &theirs.join("fork-curation-note.remote-s2.json"),
            &CurationNoteRecord {
                schema_version: 1,
                scope: CurationNoteScope::Skill,
                target_key: "remote-s2".to_string(),
                note: "Remote wins".to_string(),
                updated_at: 100,
            },
        )
        .unwrap();

        sync_metadata::atomic_write_json(
            &local.join("fork-preset-note.local-p1.json"),
            &CurationNoteRecord {
                schema_version: 1,
                scope: CurationNoteScope::Preset,
                target_key: "local-p1".to_string(),
                note: "Local preset rationale".to_string(),
                updated_at: 200,
            },
        )
        .unwrap();

        let mut skill_map = BTreeMap::new();
        skill_map.insert("local-s1".to_string(), "remote-s9".to_string());
        skill_map.insert("local-s2".to_string(), "remote-s2".to_string());
        let mut preset_map = HashMap::new();
        preset_map.insert("local-p1".to_string(), ("remote-p9".to_string(), true));

        carry_local_curation_notes(&local, &theirs, &skill_map, &preset_map).unwrap();

        let carried_pack: CurationNoteRecord =
            serde_json::from_slice(&fs::read(theirs.join(&canonical_pack_file)).unwrap()).unwrap();
        assert_eq!(carried_pack.note, "Local pack rationale");

        let carried_skill: CurationNoteRecord = serde_json::from_slice(
            &fs::read(theirs.join("fork-curation-note.remote-s9.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(carried_skill.target_key, "remote-s9");
        assert_eq!(carried_skill.note, "Local skill rationale");

        let kept_remote_skill: CurationNoteRecord = serde_json::from_slice(
            &fs::read(theirs.join("fork-curation-note.remote-s2.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(kept_remote_skill.note, "Remote wins");

        let carried_preset: CurationNoteRecord = serde_json::from_slice(
            &fs::read(theirs.join("fork-preset-note.remote-p9.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(carried_preset.target_key, "remote-p9");
        assert_eq!(carried_preset.note, "Local preset rationale");
        assert!(!theirs.join("fork-preset-note.local-p1.json").exists());
    }
}
