//! Tauri IPC commands for Stage 2 Track 4 curation surfaces (`B-9`, `B-10`, `B-14`, `F19`).
//!
//! Thin wrappers over `core::{packs, tag_facets, curation_notes, usage_signals}`
//! executing on blocking threads so UI responsiveness is preserved.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Serialize;
use sha2::{Digest, Sha256};
use tauri::State;

use crate::commands::projects as projects_cmd;
use crate::commands::skills as skills_cmd;
use crate::core::audit_log::AuditDraft;
use crate::core::curation_notes::{
    self, CurationNoteRecord, CurationNoteScope, MAX_CURATION_NOTE_CHARS,
};
use crate::core::error::AppError;
use crate::core::folder_retire;
use crate::core::packs::{self, PackSummaryDto};
use crate::core::pinning;
use crate::core::skill_identity::{self, NonWakingPathStatus};
use crate::core::skill_store::{SkillRecord, SkillStore};
use crate::core::sync_engine::{self, EntryKind};
use crate::core::sync_metadata;
use crate::core::tag_facets::{self, TagFacetMigrationPlan, TagFacetMigrationReport};
use crate::core::target_registry::{self, SkillDeploymentProjection};
use crate::core::usage_signals::{self, HermesUsageSummary};

/// Result payload returned by `prune_unused_pack_curation_notes`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PrunePackNotesResultDto {
    pub dry_run: bool,
    pub pruned_pack_keys: Vec<String>,
    pub pruned_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PackDormantCandidate {
    pub skill_id: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PackSkippedMember {
    pub skill_id: String,
    pub name: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PackRemoveError {
    pub skill_id: String,
    pub name: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PackRemoveDormantReport {
    pub ok: bool,
    pub pack_key: String,
    pub dry_run: bool,
    pub incomplete_project_evidence: bool,
    pub would_remove: Vec<PackDormantCandidate>,
    pub removed: Vec<PackDormantCandidate>,
    pub skipped: Vec<PackSkippedMember>,
    pub errors: Vec<PackRemoveError>,
    pub pack_note_preserved: bool,
}

fn parse_scope(raw: &str) -> Result<CurationNoteScope, AppError> {
    CurationNoteScope::parse(raw).map_err(|err| AppError::invalid_input(format!("{err:#}")))
}

fn parse_optional_scope(raw: Option<&str>) -> Result<Option<CurationNoteScope>, AppError> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        Some(value) => Ok(Some(parse_scope(value)?)),
        None => Ok(None),
    }
}

pub fn list_skill_packs_internal(store: &SkillStore) -> Result<Vec<PackSummaryDto>, AppError> {
    crate::core::target_registry::hermes_profiles::with_wsl_probe_pass(|| {
        projects_cmd::ensure_projects_reconciled_if_needed(store);
        let skills = store.get_all_skills().map_err(AppError::db)?;
        let proj_report =
            projects_cmd::load_authoritative_deployment_projections_read_only(store, &skills)?;
        packs::summarize_packs_with_projections(
            store,
            &skills,
            &proj_report.projections,
            None,
            None,
        )
        .map_err(|err| AppError::internal(format!("{err:#}")))
    })
}

pub fn get_hermes_usage_signals_internal(
    store: &SkillStore,
) -> Result<HashMap<String, HermesUsageSummary>, AppError> {
    let skills = store.get_all_skills().map_err(AppError::db)?;
    Ok(usage_signals::collect_hermes_usage_for_skills(
        store, &skills,
    ))
}

pub fn get_curation_notes_internal(
    scope: Option<&str>,
) -> Result<Vec<CurationNoteRecord>, AppError> {
    let scope_filter = parse_optional_scope(scope)?;
    let (notes, diagnostics) = curation_notes::list_curation_notes_with_diagnostics(scope_filter)
        .map_err(|err| AppError::io(format!("{err:#}")))?;
    if !diagnostics.is_empty() {
        return Err(AppError::io(format!(
            "Failed to read {} curation note file(s): {}",
            diagnostics.len(),
            diagnostics.join("; ")
        )));
    }
    Ok(notes)
}

/// Map typed tag-facet errors cleanly by concrete cause type rather than
/// formatted-string substring heuristics (`AGY-W10-W2-6`).
fn classify_tag_facet_error(err: anyhow::Error) -> AppError {
    let msg = format!("{err:#}");
    for cause in err.chain() {
        if cause.is::<tag_facets::TagFacetValidationError>() {
            return AppError::invalid_input(msg);
        }
        if cause.is::<rusqlite::Error>() {
            return AppError::db(msg);
        }
        if cause.is::<tag_facets::TagFacetIoError>() || cause.is::<std::io::Error>() {
            return AppError::io(msg);
        }
    }
    AppError::internal(msg)
}

pub fn set_curation_note_internal(
    store: &SkillStore,
    scope: &str,
    target_key: &str,
    note: &str,
) -> Result<CurationNoteRecord, AppError> {
    let parsed_scope = parse_scope(scope)?;
    let trimmed_key = curation_notes::validate_target_key_syntax(parsed_scope, target_key)
        .map_err(|err| AppError::invalid_input(format!("{err:#}")))?;
    if parsed_scope == CurationNoteScope::Pack && !packs::is_canonical_pack_key(&trimmed_key) {
        return Err(AppError::invalid_input(format!(
            "Pack curation note key must be a canonical pack key (repo:<host>/<owner>/<repo>, site:<host>, path:<dir>, local:import, local:folder, or unknown); got {trimmed_key:?}"
        )));
    }
    let trimmed_note = note.trim();
    if trimmed_note.is_empty() {
        return Err(AppError::invalid_input(
            "Curation note cannot be empty; use clear_curation_note to remove it",
        ));
    }
    let char_count = trimmed_note.chars().count();
    if char_count > MAX_CURATION_NOTE_CHARS {
        return Err(AppError::invalid_input(format!(
            "Curation note is too long ({char_count} characters; maximum is {MAX_CURATION_NOTE_CHARS})"
        )));
    }

    // Acquire `RepoLock` BEFORE checking skill/preset existence so a concurrent
    // remover cannot delete the target and sweep notes between existence check
    // and write (`CODEX-W10-W2-6`).
    let locked_result: Result<CurationNoteRecord, AppError> =
        sync_metadata::with_repo_lock("set curation note", || {
            match parsed_scope {
                CurationNoteScope::Skill => {
                    match store.get_skill_by_id(&trimmed_key) {
                        Ok(Some(_)) => {}
                        Ok(None) => {
                            return Ok(Err(AppError::not_found(format!(
                                "Skill not found: {trimmed_key}"
                            ))));
                        }
                        Err(err) => return Ok(Err(AppError::db(err))),
                    }
                }
                CurationNoteScope::Preset => {
                    match store.get_all_scenarios() {
                        Ok(scenarios) if scenarios.iter().any(|s| s.id == trimmed_key) => {}
                        Ok(_) => {
                            return Ok(Err(AppError::not_found(format!(
                                "Preset not found: {trimmed_key}"
                            ))));
                        }
                        Err(err) => return Ok(Err(AppError::db(err))),
                    }
                }
                CurationNoteScope::Pack => {
                    // Canonical pack notes are intentionally allowed even after a
                    // pack's last skill was removed (`B-14`).
                }
            }

            match curation_notes::set_curation_note_unlocked(parsed_scope, &trimmed_key, note) {
                Ok(Some(written)) => Ok(Ok(written)),
                Ok(None) => Ok(Err(AppError::internal(
                    "set_curation_note unexpectedly cleared a non-empty note",
                ))),
                Err(err) => Ok(Err(AppError::io(format!("{err:#}")))),
            }
        })
        .map_err(|err| AppError::io(format!("{err:#}")))?;

    locked_result
}

pub fn clear_curation_note_internal(
    scope: &str,
    target_key: &str,
) -> Result<bool, AppError> {
    let parsed_scope = parse_scope(scope)?;
    let trimmed_key = curation_notes::validate_target_key_syntax(parsed_scope, target_key)
        .map_err(|err| AppError::invalid_input(format!("{err:#}")))?;
    curation_notes::clear_curation_note(parsed_scope, &trimmed_key)
        .map_err(|err| AppError::io(format!("{err:#}")))
}

pub fn prune_unused_pack_curation_notes_internal(
    store: &SkillStore,
    dry_run: bool,
) -> Result<PrunePackNotesResultDto, AppError> {
    let pruned_pack_keys = curation_notes::prune_unused_pack_notes(store, dry_run)
        .map_err(|err| AppError::io(format!("{err:#}")))?;
    let pruned_count = pruned_pack_keys.len();
    Ok(PrunePackNotesResultDto {
        dry_run,
        pruned_pack_keys,
        pruned_count,
    })
}

pub fn preview_tag_facet_migration_internal(
    store: &SkillStore,
    drop_profile_tags: bool,
) -> Result<TagFacetMigrationPlan, AppError> {
    tag_facets::plan_tag_facet_migration(store, drop_profile_tags)
        .map_err(classify_tag_facet_error)
}

pub fn apply_tag_facet_migration_internal(
    store: &SkillStore,
    plan: Option<TagFacetMigrationPlan>,
    drop_profile_tags: bool,
    dry_run: bool,
) -> Result<TagFacetMigrationReport, AppError> {
    match (plan, dry_run) {
        (Some(provided), is_dry_run) => {
            tag_facets::apply_tag_facet_migration(store, Some(provided.actions), is_dry_run)
                .map_err(classify_tag_facet_error)
        }
        (None, true) => {
            let computed = tag_facets::plan_tag_facet_migration(store, drop_profile_tags)
                .map_err(classify_tag_facet_error)?;
            tag_facets::apply_tag_facet_migration(store, Some(computed.actions), true)
                .map_err(classify_tag_facet_error)
        }
        (None, false) => tag_facets::plan_and_apply_tag_facet_migration(store, drop_profile_tags)
            .map_err(classify_tag_facet_error),
    }
}

/// Summarize all canonical packs across library skills, deployments, presets,
/// evaluations, watches, strict pack notes, and non-waking Hermes usage signals.
#[tauri::command]
pub async fn list_skill_packs(
    store: State<'_, Arc<SkillStore>>,
) -> Result<Vec<PackSummaryDto>, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || list_skill_packs_internal(&store)).await?
}

/// Return non-waking Hermes `.usage.json` signals keyed by `skill_id`.
#[tauri::command]
pub async fn get_hermes_usage_signals(
    store: State<'_, Arc<SkillStore>>,
) -> Result<HashMap<String, HermesUsageSummary>, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || get_hermes_usage_signals_internal(&store)).await?
}

/// Return validated portable curation notes for all scopes or one scope
/// (`"skill" | "pack" | "preset"`), failing closed on unreadable or mismatched
/// note files.
#[tauri::command]
pub async fn get_curation_notes(
    scope: Option<String>,
) -> Result<Vec<CurationNoteRecord>, AppError> {
    tauri::async_runtime::spawn_blocking(move || get_curation_notes_internal(scope.as_deref()))
        .await?
}

/// Write a portable curation note for a skill, pack, or preset under `RepoLock`.
#[tauri::command]
pub async fn set_curation_note(
    scope: String,
    target_key: String,
    note: String,
    store: State<'_, Arc<SkillStore>>,
) -> Result<CurationNoteRecord, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        set_curation_note_internal(&store, &scope, &target_key, &note)
    })
    .await?
}

/// Remove a portable curation note for a skill, pack, or preset under `RepoLock`.
#[tauri::command]
pub async fn clear_curation_note(
    scope: String,
    target_key: String,
) -> Result<bool, AppError> {
    tauri::async_runtime::spawn_blocking(move || clear_curation_note_internal(&scope, &target_key))
        .await?
}

/// Preview or prune unused pack curation notes whose pack has zero live skills.
#[tauri::command]
pub async fn prune_unused_pack_curation_notes(
    dry_run: Option<bool>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<PrunePackNotesResultDto, AppError> {
    let store = store.inner().clone();
    let dry_run = dry_run.unwrap_or(false);
    tauri::async_runtime::spawn_blocking(move || {
        prune_unused_pack_curation_notes_internal(&store, dry_run)
    })
    .await?
}

/// Read-only preview of tag facet migration actions.
#[tauri::command]
pub async fn preview_tag_facet_migration(
    drop_profile_tags: Option<bool>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<TagFacetMigrationPlan, AppError> {
    let store = store.inner().clone();
    let drop_profile_tags = drop_profile_tags.unwrap_or(false);
    tauri::async_runtime::spawn_blocking(move || {
        preview_tag_facet_migration_internal(&store, drop_profile_tags)
    })
    .await?
}

/// Apply (or dry-run) a tag facet migration plan atomically under `RepoLock`.
#[tauri::command]
pub async fn apply_tag_facet_migration(
    plan: Option<TagFacetMigrationPlan>,
    drop_profile_tags: Option<bool>,
    dry_run: Option<bool>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<TagFacetMigrationReport, AppError> {
    let store = store.inner().clone();
    let drop_profile_tags = drop_profile_tags.unwrap_or(false);
    let dry_run = dry_run.unwrap_or(false);
    tauri::async_runtime::spawn_blocking(move || {
        apply_tag_facet_migration_internal(&store, plan, drop_profile_tags, dry_run)
    })
    .await?
}

#[cfg(test)]
std::thread_local! {
    static TEST_FAIL_DELETE_SKILL_ID: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
    static TEST_FAIL_DEST_CLEANUP_SKILL_ID: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
    static TEST_FAIL_FORK_CLEANUP_SKILL_ID: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
    static TEST_MUTATE_DEST_BEFORE_CLEANUP: std::cell::RefCell<Option<Box<dyn FnOnce(&Path)>>> =
        const { std::cell::RefCell::new(None) };
    static TEST_REPLACE_FILE_AT_UNLINK_BOUNDARY: std::cell::RefCell<
        Option<Box<dyn FnOnce(&Path)>>,
    > = const { std::cell::RefCell::new(None) };
    static TEST_POPULATE_SLOT_BEFORE_RESTORE: std::cell::RefCell<Option<Box<dyn FnOnce(&Path)>>> =
        const { std::cell::RefCell::new(None) };
}

const COPY_VERIFY_CHUNK_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
struct VerifiedCopyFileWitness {
    physical_id: Option<skill_identity::PhysicalEntryId>,
    len: u64,
    exec_mask: u32,
    sha256: [u8; 32],
}

#[derive(Debug, Clone)]
struct VerifiedInactiveCopyPlan {
    root: PathBuf,
    files: Vec<(PathBuf, VerifiedCopyFileWitness)>,
    dirs_bottom_up: Vec<PathBuf>,
}

fn file_exec_mask(meta: &std::fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        0
    }
}

fn read_chunk_up_to(file: &mut std::fs::File, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0usize;
    while filled < buf.len() {
        match file.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(filled)
}

/// Complete no-follow directory tree inventory using native `PathBuf`/`OsString`
/// relative keys (`CODEX-W10-W2-2`).
///
/// Propagates every `read_dir`, `file_type`, `symlink_metadata`, and `entry_kind`
/// error so unreadable/unverifiable entries are never treated as absent or disposable.
fn collect_full_tree_no_follow(
    root: &Path,
) -> anyhow::Result<Option<(BTreeSet<PathBuf>, BTreeMap<PathBuf, PathBuf>)>> {
    let mut dirs = BTreeSet::new();
    let mut files = BTreeMap::new();
    let mut stack = vec![(root.to_path_buf(), PathBuf::new())];

    while let Some((current, rel_prefix)) = stack.pop() {
        let entries = std::fs::read_dir(&current)?;
        for entry_res in entries {
            let entry = entry_res?;
            let path = entry.path();
            let file_type = entry.file_type()?;
            let meta = std::fs::symlink_metadata(&path)?;
            let kind = sync_engine::entry_kind(&path)?;
            if matches!(kind, EntryKind::Symlink | EntryKind::Junction)
                || file_type.is_symlink()
                || meta.file_type().is_symlink()
            {
                return Ok(None);
            }
            let rel = if rel_prefix.as_os_str().is_empty() {
                PathBuf::from(entry.file_name())
            } else {
                rel_prefix.join(entry.file_name())
            };
            if meta.file_type().is_dir() {
                dirs.insert(rel.clone());
                stack.push((path, rel));
            } else if meta.file_type().is_file() {
                files.insert(rel, path);
            } else {
                // Special file (FIFO, socket, device, etc.) — never treat as disposable copy.
                return Ok(None);
            }
        }
    }

    Ok(Some((dirs, files)))
}

/// Compare one pair of regular files no-follow in fixed 64 KiB streaming chunks
/// (zero unbounded allocation), checking size, Unix executable bit, and exact
/// bytes while recording a physical-identity + SHA-256 witness for re-verification
/// at cleanup time (`CODEX-W10-W2-2`).
fn compare_regular_files_streaming(
    dest_path: &Path,
    central_path: &Path,
) -> anyhow::Result<Option<VerifiedCopyFileWitness>> {
    let Some((mut dest_file, dest_meta)) = curation_notes::open_regular_file_no_follow_io(dest_path)?
    else {
        return Ok(None);
    };
    let Some((mut central_file, central_meta)) =
        curation_notes::open_regular_file_no_follow_io(central_path)?
    else {
        return Ok(None);
    };

    let dest_exec = file_exec_mask(&dest_meta);
    let central_exec = file_exec_mask(&central_meta);
    if dest_meta.len() != central_meta.len() || dest_exec != central_exec {
        return Ok(None);
    }

    let expected_len = dest_meta.len();
    let physical_id = skill_identity::physical_entry_id_from_file(&dest_file);
    let mut dest_buf = vec![0u8; COPY_VERIFY_CHUNK_BYTES];
    let mut central_buf = vec![0u8; COPY_VERIFY_CHUNK_BYTES];
    let mut hasher = Sha256::new();
    let mut total_read: u64 = 0;

    loop {
        let dn = read_chunk_up_to(&mut dest_file, &mut dest_buf)?;
        let cn = read_chunk_up_to(&mut central_file, &mut central_buf)?;
        if dn != cn || dest_buf[..dn] != central_buf[..cn] {
            return Ok(None);
        }
        if dn == 0 {
            break;
        }
        hasher.update(&dest_buf[..dn]);
        total_read = total_read.saturating_add(dn as u64);
    }

    if total_read != expected_len {
        return Ok(None);
    }

    Ok(Some(VerifiedCopyFileWitness {
        physical_id,
        len: total_read,
        exec_mask: dest_exec,
        sha256: hasher.finalize().into(),
    }))
}

fn verify_disposable_unmodified_copy_tree(
    dest_dir: &Path,
    central_dir: &Path,
) -> anyhow::Result<Option<VerifiedInactiveCopyPlan>> {
    let Some((dest_dirs, dest_files)) = collect_full_tree_no_follow(dest_dir)? else {
        return Ok(None);
    };
    let Some((central_dirs, central_files)) = collect_full_tree_no_follow(central_dir)? else {
        return Ok(None);
    };
    if dest_dirs != central_dirs || dest_files.len() != central_files.len() {
        return Ok(None);
    }

    let mut verified_files = Vec::with_capacity(dest_files.len());
    for (rel, dest_file) in &dest_files {
        let Some(central_file) = central_files.get(rel) else {
            return Ok(None);
        };
        let Some(witness) = compare_regular_files_streaming(dest_file, central_file)? else {
            return Ok(None);
        };
        verified_files.push((rel.clone(), witness));
    }

    // Sort inventoried subdirectories deepest-first so non-recursive `remove_dir`
    // removes child directories before parents and preserves any newly created entry.
    let mut dirs_bottom_up: Vec<PathBuf> = dest_dirs.into_iter().collect();
    dirs_bottom_up.sort_by(|a, b| {
        b.components()
            .count()
            .cmp(&a.components().count())
            .then_with(|| b.cmp(a))
    });

    Ok(Some(VerifiedInactiveCopyPlan {
        root: dest_dir.to_path_buf(),
        files: verified_files,
        dirs_bottom_up,
    }))
}

fn verify_file_matches_witness(path: &Path, witness: &VerifiedCopyFileWitness) -> anyhow::Result<bool> {
    let Some((mut file, meta)) = curation_notes::open_regular_file_no_follow_io(path)? else {
        return Ok(false);
    };
    if meta.len() != witness.len || file_exec_mask(&meta) != witness.exec_mask {
        return Ok(false);
    }
    if witness.physical_id != skill_identity::physical_entry_id_from_file(&file) {
        return Ok(false);
    }
    let mut buf = vec![0u8; COPY_VERIFY_CHUNK_BYTES];
    let mut hasher = Sha256::new();
    let mut total_read: u64 = 0;
    loop {
        let n = read_chunk_up_to(&mut file, &mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total_read = total_read.saturating_add(n as u64);
    }
    let digest: [u8; 32] = hasher.finalize().into();
    Ok(total_read == witness.len && digest == witness.sha256)
}

/// Atomically move `full_path` into a newly allocated private sibling
/// quarantine path using `sync_engine::rename_noreplace` (never replacing any
/// existing sibling). Returns `Ok(None)` if `full_path` vanished concurrently.
fn acquire_quarantine_sibling(full_path: &Path, parent: &Path) -> anyhow::Result<Option<PathBuf>> {
    for _ in 0..8 {
        let candidate = parent.join(format!(".sm-retire-{}", uuid::Uuid::new_v4().simple()));
        match sync_engine::rename_noreplace(full_path, &candidate) {
            Ok(()) => return Ok(Some(candidate)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err.into()),
        }
    }
    anyhow::bail!(
        "could not allocate unique quarantine filename inside {}",
        parent.display()
    );
}

/// Atomically restore `quarantine_path` back to `original_path` without ever
/// overwriting a newer occupant (`sync_engine::rename_noreplace`, matching
/// `commands/inbox.rs:rollback_quarantined_entry`). When the slot is already
/// occupied or restoration fails, preserves BOTH entries and names the exact
/// quarantine recovery path.
fn restore_quarantined_entry_noreplace(
    quarantine_path: &Path,
    original_path: &Path,
) -> Result<(), String> {
    #[cfg(test)]
    {
        let hook = TEST_POPULATE_SLOT_BEFORE_RESTORE.with(|slot| slot.borrow_mut().take());
        if let Some(mutate) = hook {
            mutate(original_path);
        }
    }

    match sync_engine::rename_noreplace(quarantine_path, original_path) {
        Ok(()) => Ok(()),
        Err(err) => Err(format!(
            "original path '{}' could not be restored ({err}); quarantined entry preserved at '{}'",
            original_path.display(),
            quarantine_path.display()
        )),
    }
}

/// Atomically take `full_path` into a private sibling quarantine name via
/// `sync_engine::rename_noreplace`, re-verify the quarantined entry itself
/// against `witness`, and unlink ONLY when verified. Any interleaving
/// replacement swapped at `full_path` before the take fails the quarantine
/// check and is restored without replacing any newer occupant (`CODEX-W10-W2-2`).
fn dispose_verified_file_via_quarantine(
    full_path: &Path,
    witness: &VerifiedCopyFileWitness,
) -> anyhow::Result<()> {
    match std::fs::symlink_metadata(full_path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
        Ok(_) => {}
    }
    if !verify_file_matches_witness(full_path, witness)? {
        anyhow::bail!(
            "inactive copy file {} changed after preflight; preserving modified destination",
            full_path.display()
        );
    }

    #[cfg(test)]
    {
        let hook = TEST_REPLACE_FILE_AT_UNLINK_BOUNDARY.with(|slot| slot.borrow_mut().take());
        if let Some(mutate) = hook {
            mutate(full_path);
        }
    }

    let parent = full_path.parent().ok_or_else(|| {
        anyhow::anyhow!(
            "inactive copy file {} has no parent directory",
            full_path.display()
        )
    })?;
    let Some(quarantine_path) = acquire_quarantine_sibling(full_path, parent)? else {
        return Ok(());
    };

    let verified = match std::fs::symlink_metadata(&quarantine_path) {
        Ok(meta) if !meta.file_type().is_symlink() && meta.file_type().is_file() => {
            verify_file_matches_witness(&quarantine_path, witness)
        }
        Ok(_) => Ok(false),
        Err(err) => Err(err.into()),
    };

    match verified {
        Ok(true) => {
            std::fs::remove_file(&quarantine_path)?;
            Ok(())
        }
        Ok(false) => match restore_quarantined_entry_noreplace(&quarantine_path, full_path) {
            Ok(()) => anyhow::bail!(
                "inactive copy file {} changed at removal boundary; preserving unverified replacement",
                full_path.display()
            ),
            Err(restore_err) => anyhow::bail!(
                "inactive copy file {} changed at removal boundary; {restore_err}",
                full_path.display()
            ),
        },
        Err(verify_err) => match restore_quarantined_entry_noreplace(&quarantine_path, full_path) {
            Ok(()) => Err(verify_err),
            Err(restore_err) => Err(verify_err.context(restore_err)),
        },
    }
}

fn remove_verified_inactive_copy_plan(plan: &VerifiedInactiveCopyPlan) -> anyhow::Result<()> {
    match std::fs::symlink_metadata(&plan.root) {
        Ok(meta) => {
            let kind = sync_engine::entry_kind(&plan.root)?;
            if matches!(kind, EntryKind::Symlink | EntryKind::Junction)
                || meta.file_type().is_symlink()
                || !meta.file_type().is_dir()
            {
                anyhow::bail!(
                    "inactive copy root {} changed type after preflight; preserving",
                    plan.root.display()
                );
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    }

    crate::core::file_watcher::mute_self_writes(&plan.root);

    // Phase 1: Re-inventory the tree no-follow and verify every inventoried file
    // against its preflight witness BEFORE unlinking anything, so a post-preflight
    // symlink swap, unexpected new entry, or modified file aborts cleanly with
    // zero partial deletions.
    let Some((current_dirs, current_files)) = collect_full_tree_no_follow(&plan.root)? else {
        anyhow::bail!(
            "inactive copy tree {} changed type after preflight; preserving destination",
            plan.root.display()
        );
    };
    let expected_dirs: BTreeSet<&Path> = plan.dirs_bottom_up.iter().map(PathBuf::as_path).collect();
    let expected_files: BTreeSet<&Path> =
        plan.files.iter().map(|(rel, _)| rel.as_path()).collect();
    if current_dirs
        .iter()
        .any(|rel| !expected_dirs.contains(rel.as_path()))
        || current_files
            .keys()
            .any(|rel| !expected_files.contains(rel.as_path()))
    {
        anyhow::bail!(
            "inactive copy tree {} gained unexpected entries after preflight; preserving destination",
            plan.root.display()
        );
    }
    for (rel_path, witness) in &plan.files {
        let full_path = plan.root.join(rel_path);
        match std::fs::symlink_metadata(&full_path) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err.into()),
            Ok(_) => {}
        }
        if !verify_file_matches_witness(&full_path, witness)? {
            anyhow::bail!(
                "inactive copy file {} changed after preflight; preserving modified destination",
                full_path.display()
            );
        }
    }

    // Phase 2: Take each inventoried file via atomic sibling quarantine, verify
    // the quarantined entry itself against `witness` before unlinking (restoring
    // any boundary replacement untouched), then remove directories bottom-up
    // with non-recursive `remove_dir`.
    for (rel_path, witness) in &plan.files {
        let full_path = plan.root.join(rel_path);
        dispose_verified_file_via_quarantine(&full_path, witness)?;
    }

    for rel_dir in &plan.dirs_bottom_up {
        let full_dir = plan.root.join(rel_dir);
        match std::fs::symlink_metadata(&full_dir) {
            Ok(meta) => {
                let kind = sync_engine::entry_kind(&full_dir)?;
                if matches!(kind, EntryKind::Symlink | EntryKind::Junction)
                    || meta.file_type().is_symlink()
                    || !meta.file_type().is_dir()
                {
                    anyhow::bail!(
                        "inactive copy subdir {} changed type after preflight; preserving",
                        full_dir.display()
                    );
                }
                std::fs::remove_dir(&full_dir)?;
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err.into()),
        }
    }

    // 3. Remove the root directory non-recursively.
    match std::fs::remove_dir(&plan.root) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}

fn remove_verified_inactive_destination(dest: &VerifiedCleanDestination) -> anyhow::Result<()> {
    match dest {
        VerifiedCleanDestination::Link { path, mode } => {
            match sync_engine::remove_recorded_target(path, mode) {
                Ok(true) => Ok(()),
                Ok(false) => anyhow::bail!(
                    "destination {} no longer matches recorded mode {mode:?}",
                    path.display()
                ),
                Err(err) => Err(err),
            }
        }
        VerifiedCleanDestination::VerifiedCopy(plan) => remove_verified_inactive_copy_plan(plan),
    }
}

#[derive(Debug, Clone)]
enum VerifiedCleanDestination {
    Link { path: PathBuf, mode: String },
    VerifiedCopy(VerifiedInactiveCopyPlan),
}

impl VerifiedCleanDestination {
    fn display_path(&self) -> &Path {
        match self {
            Self::Link { path, .. } => path.as_path(),
            Self::VerifiedCopy(plan) => plan.root.as_path(),
        }
    }
}

#[derive(Debug, Clone)]
struct PreflightedDormantCandidate {
    skill: SkillRecord,
    central_dir: PathBuf,
    clean_destinations: Vec<VerifiedCleanDestination>,
}

enum DestinationPreflightOutcome {
    Ready(Vec<VerifiedCleanDestination>),
    Skip(&'static str),
}

fn broken_link_points_to_central(
    link_path: &Path,
    first_leaf_link_target: Option<&Path>,
    central_dir: &Path,
    central_canon: Option<&Path>,
) -> bool {
    let Some(target) = first_leaf_link_target else {
        return false;
    };
    let candidate = if target.is_absolute() {
        target.to_path_buf()
    } else {
        link_path
            .parent()
            .map(|parent| parent.join(target))
            .unwrap_or_else(|| target.to_path_buf())
    };
    let cand_key = target_registry::normalize_platform_dir_key(&candidate.to_string_lossy());
    if cand_key == target_registry::normalize_platform_dir_key(&central_dir.to_string_lossy()) {
        return true;
    }
    central_canon.is_some_and(|canon| {
        cand_key == target_registry::normalize_platform_dir_key(&canon.to_string_lossy())
    })
}

/// Inspect all non-active recorded destinations (both unified `deployments` and
/// legacy `skill_targets`) before retiring a dormant candidate so modified
/// copies, offline targets, and foreign files are never lost (`AGY-W10-W2-2`,
/// `CODEX-W10-W2-2`).
fn preflight_dormant_candidate_destinations(
    store: &SkillStore,
    skill: &SkillRecord,
    skill_projections: &[SkillDeploymentProjection],
    central_dir: &Path,
) -> Result<DestinationPreflightOutcome, AppError> {
    let legacy_targets = store
        .get_targets_for_skill(&skill.id)
        .map_err(AppError::db)?;

    // Deduplicate recorded destinations by normalized path (unified projections
    // take precedence over legacy rows for the same path).
    let mut recorded: Vec<(PathBuf, String, String)> = Vec::new();
    let mut seen_keys: HashSet<String> = HashSet::new();
    for proj in skill_projections {
        if proj.target_path.trim().is_empty() {
            continue;
        }
        let key = target_registry::normalize_platform_dir_key(&proj.target_path);
        if seen_keys.insert(key) {
            recorded.push((
                PathBuf::from(&proj.target_path),
                proj.mode.clone(),
                proj.status.clone(),
            ));
        }
    }
    for target in legacy_targets {
        if target.target_path.trim().is_empty() {
            continue;
        }
        let key = target_registry::normalize_platform_dir_key(&target.target_path);
        if seen_keys.insert(key) {
            recorded.push((
                PathBuf::from(&target.target_path),
                target.mode,
                target.status,
            ));
        }
    }

    if recorded.is_empty() {
        return Ok(DestinationPreflightOutcome::Ready(Vec::new()));
    }

    let central_canon = skill_identity::canonicalize_dir_non_waking(central_dir);
    let central_pid = central_canon
        .as_deref()
        .and_then(skill_identity::physical_entry_id_non_waking)
        .or_else(|| skill_identity::physical_entry_id_non_waking(central_dir));
    let mut clean_destinations = Vec::new();

    for (dest_path, mode, status) in recorded {
        if status == "foreign_replaced" {
            // Preserve foreign on-disk content; `store.delete_skill` removes the DB row.
            continue;
        }

        match skill_identity::resolve_path_non_waking(&dest_path, false, true) {
            NonWakingPathStatus::UnavailableOffline { .. }
            | NonWakingPathStatus::HopLimitOrLoop { .. } => {
                return Ok(DestinationPreflightOutcome::Skip(
                    "offline_tracked_deployment",
                ));
            }
            NonWakingPathStatus::MissingTail { .. } => continue,
            NonWakingPathStatus::IoError(_) => {
                return Ok(DestinationPreflightOutcome::Skip(
                    "unverifiable_deployment",
                ));
            }
            NonWakingPathStatus::Broken {
                first_leaf_link_target,
            } => {
                if broken_link_points_to_central(
                    &dest_path,
                    first_leaf_link_target.as_deref(),
                    central_dir,
                    central_canon.as_deref(),
                ) {
                    clean_destinations.push(VerifiedCleanDestination::Link {
                        path: dest_path,
                        mode,
                    });
                }
            }
            NonWakingPathStatus::Resolved {
                entry_kind, is_dir, ..
            } => {
                if matches!(entry_kind, EntryKind::Symlink | EntryKind::Junction) {
                    match skill_identity::resolve_path_non_waking(&dest_path, true, false) {
                        NonWakingPathStatus::UnavailableOffline { .. }
                        | NonWakingPathStatus::HopLimitOrLoop { .. } => {
                            return Ok(DestinationPreflightOutcome::Skip(
                                "offline_tracked_deployment",
                            ));
                        }
                        NonWakingPathStatus::Resolved { resolved_path, .. } => {
                            let dest_pid =
                                skill_identity::physical_entry_id_non_waking(&resolved_path);
                            let same_target = match (central_pid, dest_pid) {
                                (Some(a), Some(b)) => a == b,
                                _ => central_canon
                                    .as_deref()
                                    .is_some_and(|c| c == resolved_path.as_path()),
                            };
                            if same_target {
                                clean_destinations.push(VerifiedCleanDestination::Link {
                                    path: dest_path,
                                    mode,
                                });
                            }
                            // Else: link points elsewhere (foreign) — leave untouched on disk.
                        }
                        NonWakingPathStatus::Broken {
                            first_leaf_link_target,
                        } => {
                            if broken_link_points_to_central(
                                &dest_path,
                                first_leaf_link_target.as_deref(),
                                central_dir,
                                central_canon.as_deref(),
                            ) {
                                clean_destinations.push(VerifiedCleanDestination::Link {
                                    path: dest_path,
                                    mode,
                                });
                            }
                        }
                        NonWakingPathStatus::MissingTail { .. } => {}
                        NonWakingPathStatus::IoError(_) => {
                            return Ok(DestinationPreflightOutcome::Skip(
                                "unverifiable_deployment",
                            ));
                        }
                    }
                } else if is_dir {
                    if mode == "copy" {
                        match verify_disposable_unmodified_copy_tree(&dest_path, central_dir) {
                            Ok(Some(plan)) => {
                                clean_destinations
                                    .push(VerifiedCleanDestination::VerifiedCopy(plan));
                            }
                            Ok(None) | Err(_) => {
                                return Ok(DestinationPreflightOutcome::Skip(
                                    "diverged_inactive_copy",
                                ));
                            }
                        }
                    }
                    // Else: real directory occupies a non-copy slot — treat as foreign, leave untouched.
                }
            }
        }
    }

    Ok(DestinationPreflightOutcome::Ready(clean_destinations))
}

fn classify_pack_members_for_dormant_removal(
    store: &SkillStore,
    member_skills: &[SkillRecord],
    projections: &[SkillDeploymentProjection],
    incomplete_project_evidence: bool,
) -> Result<(Vec<PreflightedDormantCandidate>, Vec<PackSkippedMember>, Vec<PackRemoveError>), AppError> {
    let mut deployments_by_skill: HashMap<&str, Vec<SkillDeploymentProjection>> = HashMap::new();
    for proj in projections {
        deployments_by_skill
            .entry(proj.skill_id.as_str())
            .or_default()
            .push(proj.clone());
    }
    let in_any_preset = packs::compute_skills_in_any_preset(store).map_err(AppError::db)?;

    let mut eligible = Vec::new();
    let mut skipped = Vec::new();
    let mut errors = Vec::new();
    for skill in member_skills {
        let deps = deployments_by_skill
            .get(skill.id.as_str())
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let deployed = packs::is_skill_deployed(deps);
        let in_preset = in_any_preset.contains(&skill.id);
        let pinned = pinning::holds_for(&skill.id, &skill.source_type);

        if deployed {
            skipped.push(PackSkippedMember {
                skill_id: skill.id.clone(),
                name: skill.name.clone(),
                reason: "deployed".to_string(),
            });
            continue;
        }
        if in_preset {
            skipped.push(PackSkippedMember {
                skill_id: skill.id.clone(),
                name: skill.name.clone(),
                reason: "in_preset".to_string(),
            });
            continue;
        }
        if pinned {
            skipped.push(PackSkippedMember {
                skill_id: skill.id.clone(),
                name: skill.name.clone(),
                reason: "pinned".to_string(),
            });
            continue;
        }
        if incomplete_project_evidence {
            // Unreconciled/offline/incomplete project root prevents proving true dormancy (`CODEX-W10-W2-1`, `AGY-W10-W2-1`).
            skipped.push(PackSkippedMember {
                skill_id: skill.id.clone(),
                name: skill.name.clone(),
                reason: "unverifiable_incomplete_project_scan".to_string(),
            });
            continue;
        }

        let central_dir = match skills_cmd::library_dir(&skill.central_path) {
            Ok(path) => path,
            Err(error) => {
                errors.push(PackRemoveError {
                    skill_id: skill.id.clone(),
                    name: skill.name.clone(),
                    reason: error.message,
                });
                continue;
            }
        };

        match preflight_dormant_candidate_destinations(store, skill, deps, &central_dir) {
            Ok(DestinationPreflightOutcome::Ready(clean_destinations)) => {
                eligible.push(PreflightedDormantCandidate {
                    skill: skill.clone(),
                    central_dir,
                    clean_destinations,
                });
            }
            Ok(DestinationPreflightOutcome::Skip(reason)) => {
                skipped.push(PackSkippedMember {
                    skill_id: skill.id.clone(),
                    name: skill.name.clone(),
                    reason: reason.to_string(),
                });
            }
            Err(error) => {
                errors.push(PackRemoveError {
                    skill_id: skill.id.clone(),
                    name: skill.name.clone(),
                    reason: error.message,
                });
            }
        }
    }

    eligible.sort_by(|a, b| a.skill.id.cmp(&b.skill.id));
    skipped.sort_by(|a, b| a.skill_id.cmp(&b.skill_id));
    Ok((eligible, skipped, errors))
}

/// Remove (or preview removal of) truly dormant, unpinned skills in a canonical pack.
///
/// Safety guarantees:
/// - `dry_run = true` performs strictly read-only queries (including authoritative
///   in-memory v9 project/linked-workspace projections) with zero lock/DB/disk writes.
/// - `dry_run = false` reconciles registered projects, acquires `RepoLock`, preflights
///   the metadata root, fails closed if unreconciled/offline projects cannot be inspected,
///   preflights all non-active recorded destinations before retirement, restores retired
///   folders on pre-commit DB errors, never short-circuits post-commit cleanup or
///   `sync_metadata` tombstones, preserves `fork-pack-note.<hash16>.json`, and computes
///   `pack_note_preserved` inside the same `RepoLock` critical section.
pub fn remove_dormant_skills_in_pack_internal(
    store: &SkillStore,
    resolved_pack_key: &str,
    dry_run: bool,
) -> Result<PackRemoveDormantReport, AppError> {
    crate::core::target_registry::hermes_profiles::with_wsl_probe_pass(|| {
        remove_dormant_skills_in_pack_in_pass(store, resolved_pack_key, dry_run)
    })
}

fn remove_dormant_skills_in_pack_in_pass(
    store: &SkillStore,
    resolved_pack_key: &str,
    dry_run: bool,
) -> Result<PackRemoveDormantReport, AppError> {
    if dry_run {
        let all_skills = store.get_all_skills().map_err(AppError::db)?;
        let proj_report =
            projects_cmd::load_authoritative_deployment_projections_read_only(store, &all_skills)?;
        return remove_dormant_skills_in_pack_dry_run_with_snapshot(
            store,
            resolved_pack_key,
            &all_skills,
            &proj_report.projections,
            proj_report.incomplete_project_evidence,
        );
    }

    projects_cmd::ensure_projects_reconciled_if_needed(store);
    let resolved_key = resolved_pack_key.to_string();

    let locked_result: Result<PackRemoveDormantReport, AppError> =
        sync_metadata::with_repo_lock("packs remove-dormant", || {
            if let Err(err) = curation_notes::preflight_metadata_root() {
                return Ok(Err(AppError::io(format!("{err:#}"))));
            }

            let live_skills = match store.get_all_skills() {
                Ok(skills) => skills,
                Err(err) => return Ok(Err(AppError::db(err))),
            };
            let member_skills: Vec<SkillRecord> = live_skills
                .iter()
                .filter(|s| packs::derive_skill_pack(s).pack_key == resolved_key)
                .cloned()
                .collect();
            if member_skills.is_empty() {
                return Ok(Err(AppError::not_found(format!(
                    "Pack has no live skills: {resolved_key}"
                ))));
            }

            let proj_report = match projects_cmd::load_authoritative_deployment_projections_read_only(
                store,
                &live_skills,
            ) {
                Ok(report) => report,
                Err(err) => return Ok(Err(err)),
            };
            if !proj_report.projects_v10_reconciled
                && proj_report.has_uninspected_offline_project_root
            {
                return Ok(Err(AppError::io(format!(
                    "Cannot safely remove dormant skills in {resolved_key} while unreconciled or offline project root(s) remain uninspected: {}",
                    proj_report.uninspected_project_ids.join(", ")
                ))));
            }

            let (candidates, mut skipped, mut errors) =
                match classify_pack_members_for_dormant_removal(
                    store,
                    &member_skills,
                    &proj_report.projections,
                    false,
                ) {
                    Ok(classified) => classified,
                    Err(err) => return Ok(Err(err)),
                };
            for err in &errors {
                store.log_audit(
                    AuditDraft::new("remove")
                        .skill(err.skill_id.clone(), err.name.clone())
                        .fail(err.reason.clone()),
                );
            }

            let mut removed = Vec::new();
            let mut deleted_ids: Vec<String> = Vec::new();
            let mut seen_ids: HashSet<String> = HashSet::new();

            for candidate in candidates {
                if !seen_ids.insert(candidate.skill.id.clone()) {
                    continue;
                }
                let skill = match store.get_skill_by_id(&candidate.skill.id) {
                    Ok(Some(skill)) => skill,
                    Ok(None) => {
                        skipped.push(PackSkippedMember {
                            skill_id: candidate.skill.id,
                            name: candidate.skill.name,
                            reason: "already_removed".to_string(),
                        });
                        continue;
                    }
                    Err(err) => {
                        errors.push(PackRemoveError {
                            skill_id: candidate.skill.id,
                            name: candidate.skill.name,
                            reason: format!("{err:#}"),
                        });
                        continue;
                    }
                };

                let retired = match folder_retire::retire(&candidate.central_dir) {
                    Ok(retired) => retired,
                    Err(err) => {
                        let failure =
                            folder_retire::kept_failure(store, &skill.id, &skill.name, &err);
                        errors.push(PackRemoveError {
                            skill_id: skill.id,
                            name: skill.name,
                            reason: failure.reason,
                        });
                        continue;
                    }
                };

                #[cfg(test)]
                let injected_delete_failure = TEST_FAIL_DELETE_SKILL_ID
                    .with(|slot| slot.borrow().as_deref() == Some(skill.id.as_str()));
                #[cfg(not(test))]
                let injected_delete_failure = false;

                let delete_res = if injected_delete_failure {
                    Err(anyhow::anyhow!("injected pre-commit delete_skill failure"))
                } else {
                    store.delete_skill(&skill.id)
                };
                if let Err(err) = delete_res {
                    retired.restore();
                    store.log_audit(
                        AuditDraft::new("remove")
                            .skill(skill.id.clone(), skill.name.clone())
                            .fail(format!("{err:#}")),
                    );
                    errors.push(PackRemoveError {
                        skill_id: skill.id,
                        name: skill.name,
                        reason: format!("{err:#}"),
                    });
                    continue;
                }

                // Committed deletion: discard retired folder and record receipt immediately.
                retired.discard();
                deleted_ids.push(skill.id.clone());
                removed.push(PackDormantCandidate {
                    skill_id: skill.id.clone(),
                    name: skill.name.clone(),
                });

                for dest in &candidate.clean_destinations {
                    #[cfg(test)]
                    if let Some(hook) =
                        TEST_MUTATE_DEST_BEFORE_CLEANUP.with(|slot| slot.borrow_mut().take())
                    {
                        hook(dest.display_path());
                    }

                    #[cfg(test)]
                    let injected_dest_failure = TEST_FAIL_DEST_CLEANUP_SKILL_ID
                        .with(|slot| slot.borrow().as_deref() == Some(skill.id.as_str()));
                    #[cfg(not(test))]
                    let injected_dest_failure = false;

                    let dest_res = if injected_dest_failure {
                        Err(anyhow::anyhow!(
                            "injected destination unlink failure for {}",
                            dest.display_path().display()
                        ))
                    } else {
                        remove_verified_inactive_destination(dest)
                    };
                    if let Err(err) = dest_res {
                        errors.push(PackRemoveError {
                            skill_id: skill.id.clone(),
                            name: skill.name.clone(),
                            reason: format!(
                                "post-commit destination cleanup failed for {}: {err:#}",
                                dest.display_path().display()
                            ),
                        });
                    }
                }

                #[cfg(test)]
                let injected_fork_failure = TEST_FAIL_FORK_CLEANUP_SKILL_ID
                    .with(|slot| slot.borrow().as_deref() == Some(skill.id.as_str()));
                #[cfg(not(test))]
                let injected_fork_failure = false;

                let fork_res = if injected_fork_failure {
                    Err(anyhow::anyhow!(
                        "injected post-commit fork-file cleanup failure"
                    ))
                } else {
                    crate::core::fork_files::remove_all_for_unlocked(&skill.id)
                };
                if let Err(err) = fork_res {
                    errors.push(PackRemoveError {
                        skill_id: skill.id.clone(),
                        name: skill.name.clone(),
                        reason: format!("post-commit fork cleanup failed: {err:#}"),
                    });
                }

                crate::core::baseline::forget_base_content(&skill.id);
                crate::core::skill_update_merge::cleanup::forget(&skill.id);
                store.log_audit(
                    AuditDraft::new("remove")
                        .skill(skill.id.clone(), skill.name.clone())
                        .ok(),
                );
            }

            if !deleted_ids.is_empty() {
                if let Err(err) = sync_metadata::write_all_from_db_unlocked(store) {
                    errors.push(PackRemoveError {
                        skill_id: resolved_key.clone(),
                        name: resolved_key.clone(),
                        reason: format!("portable metadata flush failed: {err:#}"),
                    });
                }
                for skill_id in &deleted_ids {
                    if let Err(err) = sync_metadata::note_skill_edit_unlocked(
                        store,
                        skill_id,
                        sync_metadata::SkillEdit::Deleted,
                    ) {
                        errors.push(PackRemoveError {
                            skill_id: skill_id.clone(),
                            name: skill_id.clone(),
                            reason: format!("deferred deletion tombstone failed: {err:#}"),
                        });
                    }
                }
            }

            let pack_note_preserved = match curation_notes::get_curation_note(
                CurationNoteScope::Pack,
                &resolved_key,
            ) {
                Ok(note) => note.is_some(),
                Err(err) => {
                    errors.push(PackRemoveError {
                        skill_id: resolved_key.clone(),
                        name: resolved_key.clone(),
                        reason: format!("pack curation note unreadable: {err:#}"),
                    });
                    curation_notes::note_path_for(CurationNoteScope::Pack, &resolved_key)
                        .ok()
                        .is_some_and(|p| std::fs::symlink_metadata(&p).is_ok())
                }
            };

            skipped.sort_by(|a, b| a.skill_id.cmp(&b.skill_id));
            Ok(Ok(PackRemoveDormantReport {
                ok: errors.is_empty(),
                pack_key: resolved_key,
                dry_run: false,
                incomplete_project_evidence: false,
                would_remove: Vec::new(),
                removed,
                skipped,
                errors,
                pack_note_preserved,
            }))
        })
        .map_err(|err| AppError::io(format!("{err:#}")))?;

    locked_result
}

/// Read-only dry-run helper reusing caller-provided `(all_skills, projections)`
/// and scan completeness so read-only CLI verbs perform at most one workspace
/// scan and never mark uncertain skills removable (`AGY-W10-W2-1`, `CODEX-W10-W2-1`,
/// `AGY-W10-W2-7`, `CODEX-W10-W2-8`).
pub fn remove_dormant_skills_in_pack_dry_run_with_snapshot(
    store: &SkillStore,
    resolved_pack_key: &str,
    all_skills: &[SkillRecord],
    projections: &[SkillDeploymentProjection],
    incomplete_project_evidence: bool,
) -> Result<PackRemoveDormantReport, AppError> {
    crate::core::target_registry::hermes_profiles::with_wsl_probe_pass(|| {
        remove_dormant_skills_in_pack_dry_run_with_snapshot_in_pass(
            store,
            resolved_pack_key,
            all_skills,
            projections,
            incomplete_project_evidence,
        )
    })
}

fn remove_dormant_skills_in_pack_dry_run_with_snapshot_in_pass(
    store: &SkillStore,
    resolved_pack_key: &str,
    all_skills: &[SkillRecord],
    projections: &[SkillDeploymentProjection],
    incomplete_project_evidence: bool,
) -> Result<PackRemoveDormantReport, AppError> {
    let member_skills: Vec<SkillRecord> = all_skills
        .iter()
        .filter(|s| packs::derive_skill_pack(s).pack_key == resolved_pack_key)
        .cloned()
        .collect();
    if member_skills.is_empty() {
        return Err(AppError::not_found(format!(
            "Pack has no live skills: {resolved_pack_key}"
        )));
    }
    let (candidates, skipped, mut errors) = classify_pack_members_for_dormant_removal(
        store,
        &member_skills,
        projections,
        incomplete_project_evidence,
    )?;
    let would_remove: Vec<PackDormantCandidate> = candidates
        .into_iter()
        .map(|c| PackDormantCandidate {
            skill_id: c.skill.id,
            name: c.skill.name,
        })
        .collect();
    let pack_note_preserved = match curation_notes::get_curation_note(
        CurationNoteScope::Pack,
        resolved_pack_key,
    ) {
        Ok(note) => note.is_some(),
        Err(err) => {
            errors.push(PackRemoveError {
                skill_id: resolved_pack_key.to_string(),
                name: resolved_pack_key.to_string(),
                reason: format!("pack curation note unreadable: {err:#}"),
            });
            curation_notes::note_path_for(CurationNoteScope::Pack, resolved_pack_key)
                .ok()
                .is_some_and(|p| std::fs::symlink_metadata(&p).is_ok())
        }
    };

    Ok(PackRemoveDormantReport {
        ok: errors.is_empty(),
        pack_key: resolved_pack_key.to_string(),
        dry_run: true,
        incomplete_project_evidence,
        would_remove,
        removed: Vec::new(),
        skipped,
        errors,
        pack_note_preserved,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::central_repo;
    use crate::core::error::ErrorKind;
    use crate::core::skill_store::{ScenarioRecord, SkillRecord};
    use std::fs;
    use std::sync::MutexGuard;
    use tempfile::{tempdir, TempDir};

    struct TestEnv {
        _lock: MutexGuard<'static, ()>,
        _tmp: TempDir,
        store: SkillStore,
    }

    impl Drop for TestEnv {
        fn drop(&mut self) {
            central_repo::set_test_base_dir_override(None);
            central_repo::set_test_home_dir_override(None);
            crate::core::usage_signals::clear_cache_for_tests();
        }
    }

    fn test_env() -> TestEnv {
        let lock = central_repo::test_base_dir_lock();
        crate::core::usage_signals::clear_cache_for_tests();
        let tmp = tempdir().unwrap();
        let base = tmp.path().join("repo");
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        central_repo::set_test_base_dir_override(Some(base.clone()));
        central_repo::set_test_home_dir_override(Some(home));
        fs::create_dir_all(central_repo::skills_dir()).unwrap();
        let store = SkillStore::new(&base.join("test.db")).unwrap();
        TestEnv {
            _lock: lock,
            _tmp: tmp,
            store,
        }
    }

    fn seed_skill(store: &SkillStore, id: &str, repo_url: &str, tags: &[&str]) {
        let dir = central_repo::skills_dir().join(id);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("SKILL.md"), format!("---\nname: {id}\n---\n")).unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        store
            .insert_skill(&SkillRecord {
                id: id.to_string(),
                name: id.to_string(),
                description: None,
                source_type: "git".to_string(),
                source_ref: Some(repo_url.to_string()),
                source_ref_resolved: Some(repo_url.to_string()),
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
        let tag_vec: Vec<String> = tags.iter().map(|t| t.to_string()).collect();
        store.set_tags_for_skill(id, &tag_vec).unwrap();
    }

    #[test]
    fn curation_ipc_handlers_round_trip_notes_packs_prune_and_facet_migration() {
        let env = test_env();
        seed_skill(
            &env.store,
            "s1",
            "https://github.com/lilmgenius/paperthin.git",
            &["paperthin", "acumatica"],
        );
        env.store
            .insert_scenario(&ScenarioRecord {
                id: "p1".to_string(),
                name: "Work".to_string(),
                description: None,
                icon: None,
                sort_order: 0,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();

        // Unknown scope and missing skill/preset targets fail cleanly.
        assert_eq!(
            get_curation_notes_internal(Some("bogus")).unwrap_err().kind,
            ErrorKind::InvalidInput
        );
        assert_eq!(
            set_curation_note_internal(&env.store, "skill", "missing-id", "note")
                .unwrap_err()
                .kind,
            ErrorKind::NotFound
        );
        assert_eq!(
            set_curation_note_internal(&env.store, "preset", "missing-preset", "note")
                .unwrap_err()
                .kind,
            ErrorKind::NotFound
        );
        assert_eq!(
            set_curation_note_internal(&env.store, "skill", "s1", "   ")
                .unwrap_err()
                .kind,
            ErrorKind::InvalidInput
        );

        // Set skill, preset, live-pack, and orphan-pack notes.
        let s_note =
            set_curation_note_internal(&env.store, "skill", "s1", "Keep pinned for ERP").unwrap();
        assert_eq!(s_note.scope, CurationNoteScope::Skill);
        let p_note =
            set_curation_note_internal(&env.store, "preset", "p1", "Daily preset").unwrap();
        assert_eq!(p_note.scope, CurationNoteScope::Preset);
        let pack_note = set_curation_note_internal(
            &env.store,
            "pack",
            "repo:github.com/lilmgenius/paperthin",
            "Audited pack",
        )
        .unwrap();
        assert_eq!(pack_note.scope, CurationNoteScope::Pack);
        set_curation_note_internal(
            &env.store,
            "pack",
            "repo:github.com/old/removed-pack",
            "Removed last month",
        )
        .unwrap();

        let all_notes = get_curation_notes_internal(None).unwrap();
        assert_eq!(all_notes.len(), 4);

        // Packs list surfaces live pack + note + dormancy counts.
        let packs = list_skill_packs_internal(&env.store).unwrap();
        assert_eq!(packs.len(), 1);
        assert_eq!(packs[0].pack_key, "repo:github.com/lilmgenius/paperthin");
        assert_eq!(packs[0].curation_note.as_deref(), Some("Audited pack"));
        assert_eq!(packs[0].dormant_count, 1);

        // Prune unused pack notes dry-run then real run preserves live pack note.
        let dry = prune_unused_pack_curation_notes_internal(&env.store, true).unwrap();
        assert!(dry.dry_run);
        assert_eq!(dry.pruned_pack_keys, vec!["repo:github.com/old/removed-pack"]);
        let real = prune_unused_pack_curation_notes_internal(&env.store, false).unwrap();
        assert!(!real.dry_run);
        assert_eq!(real.pruned_count, 1);
        assert_eq!(get_curation_notes_internal(Some("pack")).unwrap().len(), 1);

        // Clear skill note.
        assert!(clear_curation_note_internal("skill", "s1").unwrap());
        assert!(!clear_curation_note_internal("skill", "s1").unwrap());

        // Preview and race-free apply of tag facet migration (`plan: None, dry_run: false`).
        let preview = preview_tag_facet_migration_internal(&env.store, false).unwrap();
        assert_eq!(preview.total_skills_affected, 1);
        let dry_apply =
            apply_tag_facet_migration_internal(&env.store, None, false, true).unwrap();
        assert!(dry_apply.dry_run);
        let applied =
            apply_tag_facet_migration_internal(&env.store, None, false, false).unwrap();
        assert!(!applied.dry_run);
        assert_eq!(applied.deleted_tags, 1);
        assert_eq!(applied.renamed_tags, 1);
        assert_eq!(
            env.store.get_tags_map().unwrap()["s1"],
            vec!["domain:acumatica".to_string()]
        );

        // Corrupt note file fails closed in `get_curation_notes_internal`.
        fs::write(
            crate::core::sync_metadata::metadata_dir().join("fork-curation-note.s1.json"),
            "{ broken",
        )
        .unwrap();
        assert!(get_curation_notes_internal(Some("skill")).is_err());
    }

    #[test]
    fn managed_skill_dto_surfaces_packs_notes_inherited_presets_and_survives_corrupt_note() {
        let env = test_env();
        seed_skill(
            &env.store,
            "s-direct",
            "https://github.com/acme/tools.git",
            &["domain:tools"],
        );
        seed_skill(
            &env.store,
            "s-dormant",
            "https://github.com/acme/tools.git",
            &[],
        );
        env.store
            .insert_scenario(&ScenarioRecord {
                id: "p-base".to_string(),
                name: "Base".to_string(),
                description: None,
                icon: None,
                sort_order: 0,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();
        env.store
            .insert_scenario(&ScenarioRecord {
                id: "p-child".to_string(),
                name: "Child".to_string(),
                description: None,
                icon: None,
                sort_order: 1,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();
        env.store
            .add_skill_to_scenario("p-base", "s-direct")
            .unwrap();
        crate::core::preset_composition::set_preset_includes(
            &env.store,
            "p-child",
            &["p-base".to_string()],
        )
        .unwrap();

        set_curation_note_internal(&env.store, "skill", "s-direct", "Primary ERP tool").unwrap();
        // Deliberately write one corrupt note file on `s-dormant` to confirm
        // `get_managed_skills_internal` degrades gracefully instead of failing the grid.
        fs::write(
            crate::core::sync_metadata::metadata_dir().join("fork-curation-note.s-dormant.json"),
            "{ malformed",
        )
        .unwrap();

        let dtos = crate::commands::skills::get_managed_skills_internal(&env.store).unwrap();
        let d_direct = dtos.iter().find(|d| d.id == "s-direct").unwrap();
        assert_eq!(d_direct.pack_key, "repo:github.com/acme/tools");
        assert_eq!(d_direct.pack_label, "acme/tools");
        assert_eq!(d_direct.pack_kind, "repo");
        assert!(d_direct.in_any_preset);
        assert_eq!(d_direct.curation_note.as_deref(), Some("Primary ERP tool"));

        let d_dormant = dtos.iter().find(|d| d.id == "s-dormant").unwrap();
        assert_eq!(d_dormant.pack_key, "repo:github.com/acme/tools");
        assert!(!d_dormant.in_any_preset);
        assert_eq!(d_dormant.curation_note, None);
    }

    fn create_dir_link_for_test(target: &Path, link: &Path) {
        if let Some(parent) = link.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        #[cfg(windows)]
        junction::create(target, link).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).unwrap();
    }

    #[test]
    fn r1_v9_unreconciled_project_and_linked_workspace_protect_deployed_skills_and_offline_fails_closed() {
        let env = test_env();
        let pack_url = "https://github.com/acme/v9-pack.git";
        let pack_key = "repo:github.com/acme/v9-pack";
        seed_skill(&env.store, "s-proj", pack_url, &[]);
        seed_skill(&env.store, "s-nested", pack_url, &[]);
        seed_skill(&env.store, "s-dormant", pack_url, &[]);

        // Register an unreconciled v9-like project with a symlink to `s-proj`.
        let proj_root = env._tmp.path().join("v9-project");
        let proj_link = proj_root.join(".claude/skills/s-proj");
        create_dir_link_for_test(&crate::core::central_repo::skills_dir().join("s-proj"), &proj_link);
        env.store
            .insert_project(&crate::core::skill_store::ProjectRecord {
                id: "p-v9-proj".to_string(),
                name: "V9Proj".to_string(),
                path: proj_root.to_string_lossy().to_string(),
                workspace_type: "project".to_string(),
                linked_agent_key: None,
                linked_agent_name: None,
                disabled_path: None,
                sort_order: 0,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();

        // Register an unreconciled linked workspace with a nested category link
        // `cat/s-nested` AND an offline disabled root guarded by `OfflineRootGuard`.
        let linked_enabled = env._tmp.path().join("linked-enabled");
        let linked_disabled_offline = env._tmp.path().join("linked-disabled-offline");
        fs::create_dir_all(&linked_disabled_offline).unwrap();
        create_dir_link_for_test(
            &crate::core::central_repo::skills_dir().join("s-nested"),
            &linked_enabled.join("cat/s-nested"),
        );
        env.store
            .insert_project(&crate::core::skill_store::ProjectRecord {
                id: "p-v9-linked".to_string(),
                name: "V9Linked".to_string(),
                path: linked_enabled.to_string_lossy().to_string(),
                workspace_type: "linked".to_string(),
                linked_agent_key: Some("hermes".to_string()),
                linked_agent_name: Some("Hermes".to_string()),
                disabled_path: Some(linked_disabled_offline.to_string_lossy().to_string()),
                sort_order: 1,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();

        // Ensure `projects_v10_reconciled` is unset.
        assert_ne!(
            env.store.get_setting("projects_v10_reconciled").unwrap().as_deref(),
            Some("1")
        );

        {
            let _offline =
                skill_identity::OfflineRootGuard::new(vec![linked_disabled_offline.clone()]);
            let fs_log = skill_identity::FsAccessLogGuard::start();

            let all_skills = env.store.get_all_skills().unwrap();
            let report =
                projects_cmd::load_authoritative_deployment_projections_read_only(&env.store, &all_skills)
                    .unwrap();
            assert!(report.has_uninspected_offline_project_root);
            assert!(
                report.projections.iter().any(|p| p.skill_id == "s-proj"),
                "must synthesize unreconciled project deployment"
            );
            assert!(
                report.projections.iter().any(|p| p.skill_id == "s-nested"),
                "must recursively synthesize nested linked-workspace deployment even when disabled root is offline"
            );

            // Verify 0 probes inside offline disabled root.
            let offline_norm = target_registry::normalize_platform_dir_key(
                &linked_disabled_offline.to_string_lossy(),
            );
            let touched = fs_log.snapshot();
            assert!(
                touched.iter().all(|p| {
                    !target_registry::normalize_platform_dir_key(&p.to_string_lossy())
                        .starts_with(&offline_norm)
                }),
                "must perform 0 probes inside offline disabled root; touched={touched:?}"
            );

            // Dry-run preview carries `incomplete_project_evidence == true` and
            // MUST NOT mark uncertain candidates removable (`CODEX-W10-W2-1`, `AGY-W10-W2-1`).
            let preview = remove_dormant_skills_in_pack_internal(&env.store, pack_key, true).unwrap();
            assert!(preview.incomplete_project_evidence);
            assert!(
                preview.would_remove.is_empty(),
                "incomplete project scan must leave would_remove empty; got {:?}",
                preview.would_remove
            );
            assert!(preview.skipped.iter().any(|s| {
                s.skill_id == "s-dormant" && s.reason == "unverifiable_incomplete_project_scan"
            }));
            assert_eq!(preview.skipped.len(), 3);

            // Live removal MUST fail closed while an unreconciled offline root exists!
            let blocked =
                remove_dormant_skills_in_pack_internal(&env.store, pack_key, false).unwrap_err();
            assert_eq!(blocked.kind, ErrorKind::Io);
            assert!(crate::core::central_repo::skills_dir().join("s-dormant").exists());
            assert!(crate::core::central_repo::skills_dir().join("s-proj").exists());
            assert!(crate::core::central_repo::skills_dir().join("s-nested").exists());
        }

        // Now all roots are online: `list_skill_packs_internal` and live removal reconcile
        // and protect `s-proj` + `s-nested`, deleting ONLY `s-dormant`.
        let packs = list_skill_packs_internal(&env.store).unwrap();
        let summary = packs.iter().find(|p| p.pack_key == pack_key).unwrap();
        assert_eq!(summary.deployed_count, 2);
        assert_eq!(summary.dormant_count, 1);

        let applied = remove_dormant_skills_in_pack_internal(&env.store, pack_key, false).unwrap();
        assert!(applied.ok);
        assert_eq!(applied.removed.len(), 1);
        assert_eq!(applied.removed[0].skill_id, "s-dormant");
        assert_eq!(applied.skipped.len(), 2);
        assert!(applied.skipped.iter().all(|s| s.reason == "deployed"));
        assert!(!crate::core::central_repo::skills_dir().join("s-dormant").exists());
        assert!(crate::core::central_repo::skills_dir().join("s-proj").exists());
        assert!(crate::core::central_repo::skills_dir().join("s-nested").exists());
        assert!(env.store.get_skill_by_id("s-proj").unwrap().is_some());
        assert!(proj_link.exists());
    }

    #[test]
    fn r1_codex4_project_matching_respects_physical_link_identity_and_ignores_colliding_names_and_foreign_links() {
        let env = test_env();
        let pack_url = "https://github.com/acme/review-pack.git";
        // Two distinct managed skills sharing display name "Review".
        for (id, body) in [("s-review-a", "# Review A"), ("s-review-b", "# Review B")] {
            let dir = crate::core::central_repo::skills_dir().join(id);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("SKILL.md"), format!("---\nname: Review\n---\n{body}\n")).unwrap();
            let hash = crate::core::content_hash::hash_directory(&dir).unwrap();
            env.store
                .insert_skill(&SkillRecord {
                    id: id.to_string(),
                    name: "Review".to_string(),
                    description: None,
                    source_type: "git".to_string(),
                    source_ref: Some(pack_url.to_string()),
                    source_ref_resolved: Some(pack_url.to_string()),
                    source_subpath: None,
                    source_branch: Some("main".to_string()),
                    source_revision: None,
                    remote_revision: None,
                    central_path: dir.to_string_lossy().to_string(),
                    content_hash: Some(hash),
                    enabled: true,
                    created_at: 1,
                    updated_at: 1,
                    status: "ok".to_string(),
                    update_status: "up_to_date".to_string(),
                    last_checked_at: None,
                    last_check_error: None,
                })
                .unwrap();
        }

        // Foreign directory outside central library whose basename matches `s-review-b`.
        let foreign_dir = env._tmp.path().join("foreign/s-review-b");
        fs::create_dir_all(&foreign_dir).unwrap();
        fs::write(foreign_dir.join("SKILL.md"), "---\nname: Review\n---\n# Foreign\n").unwrap();

        let proj_root = env._tmp.path().join("proj-collision");
        create_dir_link_for_test(
            &crate::core::central_repo::skills_dir().join("s-review-a"),
            &proj_root.join(".claude/skills/s-review-a"),
        );
        create_dir_link_for_test(&foreign_dir, &proj_root.join(".claude/skills/s-review-b"));
        env.store
            .insert_project(&crate::core::skill_store::ProjectRecord {
                id: "p-coll".to_string(),
                name: "CollProj".to_string(),
                path: proj_root.to_string_lossy().to_string(),
                workspace_type: "project".to_string(),
                linked_agent_key: None,
                linked_agent_name: None,
                disabled_path: None,
                sort_order: 0,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();

        let all_skills = env.store.get_all_skills().unwrap();
        let report =
            projects_cmd::load_authoritative_deployment_projections_read_only(&env.store, &all_skills)
                .unwrap();
        assert!(report.projections.iter().any(|p| p.skill_id == "s-review-a"));
        assert!(
            !report.projections.iter().any(|p| p.skill_id == "s-review-b"),
            "foreign symlink and colliding display name must never attribute deployment to s-review-b"
        );
    }

    #[test]
    fn r1_dormant_removal_preflights_diverged_copy_cleans_disabled_unified_link_and_recovers_partial_batch() {
        let env = test_env();
        let pack_url = "https://github.com/acme/cleanup-pack.git";
        let pack_key = "repo:github.com/acme/cleanup-pack";

        seed_skill(&env.store, "s-diverged-copy", pack_url, &[]);
        seed_skill(&env.store, "s-disabled-link", pack_url, &[]);
        seed_skill(&env.store, "s-restore-me", pack_url, &[]);
        seed_skill(&env.store, "s-batch-1", pack_url, &[]);
        seed_skill(&env.store, "s-batch-2", pack_url, &[]);
        seed_skill(&env.store, "s-batch-3", pack_url, &[]);

        // Register a unified Hermes instance target.
        let inst_dir = env._tmp.path().join("hermes-alt-skills");
        fs::create_dir_all(&inst_dir).unwrap();
        env.store
            .upsert_deployment_target(&target_registry::DeploymentTargetRecord {
                id: "instance:hermes:alt".to_string(),
                kind: target_registry::TargetKind::AgentInstance,
                agent_key: "hermes".to_string(),
                instance_key: Some("alt".to_string()),
                project_id: None,
                display_name: "Hermes Alt".to_string(),
                skills_dir: inst_dir.to_string_lossy().to_string(),
                disabled_dir: None,
                recursive_scan: false,
                sync_mode_override: None,
                auto_link_identical: false,
                discovery_source: "test".to_string(),
                enabled: true,
                hidden: false,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();

        // (a) Inactive copy whose target copy was locally modified -> MUST be skipped!
        let diverged_dest = inst_dir.join("s-diverged-copy");
        fs::create_dir_all(&diverged_dest).unwrap();
        fs::write(
            diverged_dest.join("SKILL.md"),
            "---\nname: s-diverged-copy\n---\nLOCAL TARGET EDITS\n",
        )
        .unwrap();
        env.store
            .upsert_deployment(&target_registry::DeploymentRecord {
                id: "dep-div".to_string(),
                skill_id: "s-diverged-copy".to_string(),
                target_id: "instance:hermes:alt".to_string(),
                relative_path: "s-diverged-copy".to_string(),
                target_path: diverged_dest.to_string_lossy().to_string(),
                mode: "copy".to_string(),
                enabled: false,
                status: "ok".to_string(),
                synced_at: Some(1),
                last_error: None,
                source_hash: None,
                deployed_tree_oid: None,
            })
            .unwrap();

        // (b) Disabled unified non-global symlink pointing to `s-disabled-link` -> MUST be cleaned!
        let disabled_link = inst_dir.join("s-disabled-link");
        create_dir_link_for_test(
            &crate::core::central_repo::skills_dir().join("s-disabled-link"),
            &disabled_link,
        );
        env.store
            .upsert_deployment(&target_registry::DeploymentRecord {
                id: "dep-link".to_string(),
                skill_id: "s-disabled-link".to_string(),
                target_id: "instance:hermes:alt".to_string(),
                relative_path: "s-disabled-link".to_string(),
                target_path: disabled_link.to_string_lossy().to_string(),
                mode: "symlink".to_string(),
                enabled: false,
                status: "ok".to_string(),
                synced_at: Some(1),
                last_error: None,
                source_hash: None,
                deployed_tree_oid: None,
            })
            .unwrap();

        // Seed portable metadata so we can verify `reindex_from_metadata` never resurrects deleted skills.
        sync_metadata::write_all_from_db(&env.store).unwrap();
        set_curation_note_internal(&env.store, "pack", pack_key, "Preserve me").unwrap();

        // Dry-run must skip `s-diverged-copy` with `diverged_inactive_copy`.
        let dry = remove_dormant_skills_in_pack_internal(&env.store, pack_key, true).unwrap();
        assert!(dry.pack_note_preserved);
        assert!(dry
            .skipped
            .iter()
            .any(|s| s.skill_id == "s-diverged-copy" && s.reason == "diverged_inactive_copy"));

        // Inject pre-commit DB delete failure on `s-restore-me` AND post-commit fork-cleanup
        // failure on middle batch member `s-batch-2`.
        TEST_FAIL_DELETE_SKILL_ID.with(|slot| *slot.borrow_mut() = Some("s-restore-me".to_string()));
        TEST_FAIL_FORK_CLEANUP_SKILL_ID
            .with(|slot| *slot.borrow_mut() = Some("s-batch-2".to_string()));
        let report = remove_dormant_skills_in_pack_internal(&env.store, pack_key, false).unwrap();
        TEST_FAIL_DELETE_SKILL_ID.with(|slot| *slot.borrow_mut() = None);
        TEST_FAIL_FORK_CLEANUP_SKILL_ID.with(|slot| *slot.borrow_mut() = None);

        assert!(!report.ok, "errors must set ok=false while preserving partial receipts");
        assert!(report.pack_note_preserved);
        // Diverged copy preserved on disk & in SQLite.
        assert!(diverged_dest.join("SKILL.md").exists());
        assert!(env.store.get_skill_by_id("s-diverged-copy").unwrap().is_some());
        // Pre-commit DB delete failure restored `s-restore-me`'s central folder!
        assert!(crate::core::central_repo::skills_dir()
            .join("s-restore-me/SKILL.md")
            .exists());
        assert!(env.store.get_skill_by_id("s-restore-me").unwrap().is_some());
        // Disabled unified link removed cleanly on disk with zero dangling links!
        assert!(fs::symlink_metadata(&disabled_link).is_err());
        // All 4 committed deletions (`s-disabled-link`, `s-batch-1`, `s-batch-2`, `s-batch-3`)
        // appear in `removed` even though `s-batch-2` failed post-commit fork cleanup!
        for id in ["s-disabled-link", "s-batch-1", "s-batch-2", "s-batch-3"] {
            assert!(
                report.removed.iter().any(|r| r.skill_id == id),
                "expected {id} in removed; got {:?}",
                report.removed
            );
            assert!(env.store.get_skill_by_id(id).unwrap().is_none());
        }
        assert!(report
            .errors
            .iter()
            .any(|e| e.skill_id == "s-batch-2" && e.reason.contains("fork cleanup")));

        // Portable metadata was flushed despite mid-batch cleanup error, so reindex does NOT resurrect them!
        sync_metadata::reindex_from_metadata(&env.store).unwrap();
        for id in ["s-disabled-link", "s-batch-1", "s-batch-2", "s-batch-3"] {
            assert!(
                env.store.get_skill_by_id(id).unwrap().is_none(),
                "reindex must not resurrect committed deletion {id}"
            );
        }

        // Clearing the pack note updates in-lock `pack_note_preserved` truthfully to `false`.
        clear_curation_note_internal("pack", pack_key).unwrap();
        let after_clear =
            remove_dormant_skills_in_pack_internal(&env.store, pack_key, false).unwrap();
        assert!(!after_clear.pack_note_preserved);
        assert!(after_clear.removed.iter().any(|r| r.skill_id == "s-restore-me"));
    }

    #[test]
    fn r1_curation_note_canonical_keys_lock_first_existence_and_error_kinds() {
        let env = test_env();
        seed_skill(&env.store, "s-race", "https://github.com/acme/tools.git", &[]);
        env.store
            .insert_scenario(&ScenarioRecord {
                id: "p-race".to_string(),
                name: "RacePreset".to_string(),
                description: None,
                icon: None,
                sort_order: 0,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();

        // Non-canonical pack keys fail with `InvalidInput`.
        for bad in [
            "https://github.com/acme/tools",
            "github.com/acme/tools",
            "Acem Tools",
            "typo-label",
        ] {
            let err = set_curation_note_internal(&env.store, "pack", bad, "Note").unwrap_err();
            assert_eq!(err.kind, ErrorKind::InvalidInput, "bad pack key {bad:?}");
        }
        // Canonical empty pack key succeeds.
        assert!(
            set_curation_note_internal(&env.store, "pack", "repo:github.com/acme/retired", "Ok")
                .is_ok()
        );

        // Missing pack returns `NotFound` for BOTH `dry_run: true` and `dry_run: false`.
        let dry_nf = remove_dormant_skills_in_pack_internal(
            &env.store,
            "repo:github.com/acme/nonexistent",
            true,
        )
        .unwrap_err();
        assert_eq!(dry_nf.kind, ErrorKind::NotFound);
        let live_nf = remove_dormant_skills_in_pack_internal(
            &env.store,
            "repo:github.com/acme/nonexistent",
            false,
        )
        .unwrap_err();
        assert_eq!(live_nf.kind, ErrorKind::NotFound);

        // Lock-first existence check: hold `RepoLock`, delete skill & preset while locked,
        // release lock -> concurrent `set_curation_note_internal` waiting on `RepoLock` sees
        // them gone and returns `NotFound` without writing any orphan note file!
        let db_path = env._tmp.path().join("repo/test.db");
        let lock = crate::core::repo_lock::RepoLock::acquire_foreground("test holder").unwrap();
        let db_path_skill = db_path.clone();
        let t_skill = std::thread::spawn(move || {
            let thread_store = SkillStore::new(&db_path_skill).unwrap();
            set_curation_note_internal(&thread_store, "skill", "s-race", "Should fail")
        });
        let db_path_preset = db_path.clone();
        let t_preset = std::thread::spawn(move || {
            let thread_store = SkillStore::new(&db_path_preset).unwrap();
            set_curation_note_internal(&thread_store, "preset", "p-race", "Should fail")
        });
        std::thread::sleep(std::time::Duration::from_millis(80));
        env.store.delete_skill("s-race").unwrap();
        env.store.delete_scenario("p-race").unwrap();
        drop(lock);

        let skill_err = t_skill.join().unwrap().unwrap_err();
        assert_eq!(skill_err.kind, ErrorKind::NotFound);
        let preset_err = t_preset.join().unwrap().unwrap_err();
        assert_eq!(preset_err.kind, ErrorKind::NotFound);
        assert!(curation_notes::get_curation_note(CurationNoteScope::Skill, "s-race")
            .unwrap()
            .is_none());
        assert!(curation_notes::get_curation_note(CurationNoteScope::Preset, "p-race")
            .unwrap()
            .is_none());
    }

    #[test]
    fn r1_managed_skill_dto_propagates_preset_membership_db_errors() {
        let env = test_env();
        seed_skill(&env.store, "s-preset-err", "https://github.com/acme/tools.git", &[]);
        env.store
            .in_write_transaction(|conn| conn.execute_batch("DROP TABLE scenario_skills;"))
            .unwrap();

        let err_all = crate::commands::skills::get_managed_skills_internal(&env.store).unwrap_err();
        assert_eq!(err_all.kind, ErrorKind::Database);
        let err_one =
            crate::commands::skills::managed_skill_by_id(&env.store, "s-preset-err").unwrap_err();
        assert_eq!(err_one.kind, ErrorKind::Database);
    }

    #[test]
    fn post_r2_item_c_full_tree_copy_inventory_protects_dotgit_gitignore_and_surfaces_dest_unlink_error() {
        let env = test_env();
        let pack_url = "https://github.com/acme/item-c-pack.git";
        let pack_key = "repo:github.com/acme/item-c-pack";

        seed_skill(&env.store, "s-dotgit-copy", pack_url, &[]);
        seed_skill(&env.store, "s-gitignore-copy", pack_url, &[]);
        seed_skill(&env.store, "s-dest-fail-link", pack_url, &[]);

        let inst_dir = env._tmp.path().join("inst-item-c");
        fs::create_dir_all(&inst_dir).unwrap();
        env.store
            .upsert_deployment_target(&target_registry::DeploymentTargetRecord {
                id: "instance:codex:itemc".to_string(),
                kind: target_registry::TargetKind::AgentInstance,
                agent_key: "codex".to_string(),
                instance_key: Some("itemc".to_string()),
                project_id: None,
                display_name: "Codex ItemC".to_string(),
                skills_dir: inst_dir.to_string_lossy().to_string(),
                disabled_dir: None,
                recursive_scan: false,
                sync_mode_override: None,
                auto_link_identical: false,
                discovery_source: "test".to_string(),
                enabled: true,
                hidden: false,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();

        // (1) Disabled copy with IDENTICAL SKILL.md plus a destination-only `.git/HEAD`
        //     (invisible to `content_hash::hash_directory`!).
        let dotgit_dest = inst_dir.join("s-dotgit-copy");
        fs::create_dir_all(dotgit_dest.join(".git")).unwrap();
        fs::copy(
            crate::core::central_repo::skills_dir().join("s-dotgit-copy/SKILL.md"),
            dotgit_dest.join("SKILL.md"),
        )
        .unwrap();
        fs::write(dotgit_dest.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        env.store
            .upsert_deployment(&target_registry::DeploymentRecord {
                id: "dep-dotgit".to_string(),
                skill_id: "s-dotgit-copy".to_string(),
                target_id: "instance:codex:itemc".to_string(),
                relative_path: "s-dotgit-copy".to_string(),
                target_path: dotgit_dest.to_string_lossy().to_string(),
                mode: "copy".to_string(),
                enabled: false,
                status: "ok".to_string(),
                synced_at: Some(1),
                last_error: None,
                source_hash: None,
                deployed_tree_oid: None,
            })
            .unwrap();

        // (2) Disabled copy with IDENTICAL SKILL.md plus a destination-only `.gitignore`.
        let gitignore_dest = inst_dir.join("s-gitignore-copy");
        fs::create_dir_all(&gitignore_dest).unwrap();
        fs::copy(
            crate::core::central_repo::skills_dir().join("s-gitignore-copy/SKILL.md"),
            gitignore_dest.join("SKILL.md"),
        )
        .unwrap();
        fs::write(gitignore_dest.join(".gitignore"), "*.local\n").unwrap();
        env.store
            .upsert_deployment(&target_registry::DeploymentRecord {
                id: "dep-gitignore".to_string(),
                skill_id: "s-gitignore-copy".to_string(),
                target_id: "instance:codex:itemc".to_string(),
                relative_path: "s-gitignore-copy".to_string(),
                target_path: gitignore_dest.to_string_lossy().to_string(),
                mode: "copy".to_string(),
                enabled: false,
                status: "ok".to_string(),
                synced_at: Some(1),
                last_error: None,
                source_hash: None,
                deployed_tree_oid: None,
            })
            .unwrap();

        // (3) Verified disabled link whose unlink fails via injected destination error.
        let fail_link = inst_dir.join("s-dest-fail-link");
        create_dir_link_for_test(
            &crate::core::central_repo::skills_dir().join("s-dest-fail-link"),
            &fail_link,
        );
        env.store
            .upsert_deployment(&target_registry::DeploymentRecord {
                id: "dep-fail-link".to_string(),
                skill_id: "s-dest-fail-link".to_string(),
                target_id: "instance:codex:itemc".to_string(),
                relative_path: "s-dest-fail-link".to_string(),
                target_path: fail_link.to_string_lossy().to_string(),
                mode: "symlink".to_string(),
                enabled: false,
                status: "ok".to_string(),
                synced_at: Some(1),
                last_error: None,
                source_hash: None,
                deployed_tree_oid: None,
            })
            .unwrap();

        sync_metadata::write_all_from_db(&env.store).unwrap();

        // Preview MUST skip both `.git` and `.gitignore` copies as `diverged_inactive_copy`.
        let preview = remove_dormant_skills_in_pack_internal(&env.store, pack_key, true).unwrap();
        assert!(preview
            .skipped
            .iter()
            .any(|s| s.skill_id == "s-dotgit-copy" && s.reason == "diverged_inactive_copy"));
        assert!(preview
            .skipped
            .iter()
            .any(|s| s.skill_id == "s-gitignore-copy" && s.reason == "diverged_inactive_copy"));
        assert_eq!(preview.would_remove.len(), 1);
        assert_eq!(preview.would_remove[0].skill_id, "s-dest-fail-link");

        // Live apply with injected destination unlink failure on `s-dest-fail-link`:
        // preserves `.git/HEAD` & `.gitignore`, retains `s-dest-fail-link` in `removed`,
        // flushes portable metadata, and surfaces the destination error in `report.errors`.
        TEST_FAIL_DEST_CLEANUP_SKILL_ID
            .with(|slot| *slot.borrow_mut() = Some("s-dest-fail-link".to_string()));
        let report = remove_dormant_skills_in_pack_internal(&env.store, pack_key, false).unwrap();
        TEST_FAIL_DEST_CLEANUP_SKILL_ID.with(|slot| *slot.borrow_mut() = None);

        assert!(!report.ok);
        assert!(dotgit_dest.join(".git/HEAD").exists());
        assert!(gitignore_dest.join(".gitignore").exists());
        assert!(env.store.get_skill_by_id("s-dotgit-copy").unwrap().is_some());
        assert!(env.store.get_skill_by_id("s-gitignore-copy").unwrap().is_some());
        assert!(report.removed.iter().any(|r| r.skill_id == "s-dest-fail-link"));
        assert!(report.errors.iter().any(|e| {
            e.skill_id == "s-dest-fail-link" && e.reason.contains("destination cleanup failed")
        }));
        sync_metadata::reindex_from_metadata(&env.store).unwrap();
        assert!(env.store.get_skill_by_id("s-dest-fail-link").unwrap().is_none());
    }

    #[test]
    fn post_r2_item_d_corrupt_pack_note_preserves_committed_removal_receipt_and_metadata_flush() {
        let env = test_env();
        let pack_url = "https://github.com/acme/item-d-pack.git";
        let pack_key = "repo:github.com/acme/item-d-pack";

        seed_skill(&env.store, "s-del-ok", pack_url, &[]);
        sync_metadata::write_all_from_db(&env.store).unwrap();

        // Corrupt the pack note file on disk before live dormant removal.
        let note_path = curation_notes::note_path_for(CurationNoteScope::Pack, pack_key).unwrap();
        fs::create_dir_all(note_path.parent().unwrap()).unwrap();
        fs::write(&note_path, "{ corrupt pack note json").unwrap();

        let report = remove_dormant_skills_in_pack_internal(&env.store, pack_key, false).unwrap();
        assert!(!report.ok, "corrupt pack note must surface report-level error");
        assert!(
            report.pack_note_preserved,
            "existing pack-note file remains on disk and must be reported preserved"
        );
        assert_eq!(report.removed.len(), 1);
        assert_eq!(report.removed[0].skill_id, "s-del-ok");
        assert!(report
            .errors
            .iter()
            .any(|e| e.reason.contains("pack curation note unreadable")));

        // Verify metadata flush still succeeded so reindex does NOT resurrect `s-del-ok`.
        sync_metadata::reindex_from_metadata(&env.store).unwrap();
        assert!(env.store.get_skill_by_id("s-del-ok").unwrap().is_none());
    }

    #[test]
    fn post_r2_item_e_derive_skill_pack_round_trips_through_set_curation_note() {
        let env = test_env();
        let cases: &[(&str, &str)] = &[
            ("git", "https://git.example.com/tools.git"),
            ("git", "https://git.example.org/team/tools/.git"),
            ("git", "https://github.com/team/tools.git.git"),
            ("git", "git@github.com:team/.git.git"),
            ("git", "https://github.com/acme/tools.git"),
            ("well-known", "http://example.org:0/skill"),
            ("well-known", "http://example.org:443/skill"),
            ("well-known", "https://example.org:80/skill"),
            ("well-known", "https://example.org:0443/skill"),
            ("well-known", "https://example.org:65535/skill"),
            ("well-known", "https://[::1]:8443/skill"),
        ];
        for (idx, (source_type, source_ref)) in cases.iter().enumerate() {
            let rec = SkillRecord {
                id: format!("s-rt-{idx}"),
                name: format!("rt-{idx}"),
                description: None,
                source_type: (*source_type).to_string(),
                source_ref: Some((*source_ref).to_string()),
                source_ref_resolved: Some((*source_ref).to_string()),
                source_subpath: None,
                source_branch: None,
                source_revision: None,
                remote_revision: None,
                central_path: "/lib/rt".to_string(),
                content_hash: None,
                enabled: true,
                created_at: 1,
                updated_at: 1,
                status: "ok".to_string(),
                update_status: "up_to_date".to_string(),
                last_checked_at: None,
                last_check_error: None,
            };
            let derived = packs::derive_skill_pack(&rec);
            assert!(
                packs::is_canonical_pack_key(&derived.pack_key),
                "derived pack_key {:?} must pass is_canonical_pack_key",
                derived.pack_key
            );
            let saved = set_curation_note_internal(
                &env.store,
                "pack",
                &derived.pack_key,
                "Round-trip verified",
            )
            .unwrap_or_else(|e| {
                panic!(
                    "derived pack_key {:?} from ({source_type}, {source_ref}) must round-trip: {e}",
                    derived.pack_key
                )
            });
            assert_eq!(saved.target_key, derived.pack_key);
        }

        // Shipped Wave 1 (`ef0c07e1`) and frontend `src/lib/skillSource.ts:66` parity:
        // `.../tools.git` and `.../tools.git.git` MUST produce two distinct canonical
        // pack keys (`repo:github.com/team/tools` vs `repo:github.com/team/tools.git`),
        // and a pre-existing portable pack note written under the `.git`-suffixed key
        // must attach strictly to the `tools.git.git` pack and survive last-skill removal.
        seed_skill(
            &env.store,
            "s-single-git",
            "https://github.com/team/tools.git",
            &[],
        );
        seed_skill(
            &env.store,
            "s-double-git",
            "https://github.com/team/tools.git.git",
            &[],
        );
        let single_git_key = "repo:github.com/team/tools";
        let double_git_key = "repo:github.com/team/tools.git";
        assert_eq!(
            packs::derive_skill_pack(
                &env.store.get_skill_by_id("s-single-git").unwrap().unwrap()
            )
            .pack_key,
            single_git_key
        );
        assert_eq!(
            packs::derive_skill_pack(
                &env.store.get_skill_by_id("s-double-git").unwrap().unwrap()
            )
            .pack_key,
            double_git_key
        );

        // Pre-existing portable note written directly under `repo:github.com/team/tools.git`
        // (matching Wave 1 data) attaches strictly to the `tools.git.git` pack.
        curation_notes::set_curation_note(
            CurationNoteScope::Pack,
            double_git_key,
            "Pre-existing Wave 1 double-git note",
        )
        .unwrap();
        let summaries = packs::summarize_packs(&env.store).unwrap();
        let single_pack = summaries
            .iter()
            .find(|p| p.pack_key == single_git_key)
            .expect("single .git pack present");
        let double_pack = summaries
            .iter()
            .find(|p| p.pack_key == double_git_key)
            .expect("double .git.git pack present");
        assert_eq!(single_pack.total_count, 1);
        assert_eq!(double_pack.total_count, 1);
        assert_eq!(
            double_pack.curation_note.as_deref(),
            Some("Pre-existing Wave 1 double-git note")
        );
        assert!(
            single_pack.curation_note.as_deref() != Some("Pre-existing Wave 1 double-git note"),
            "double-git pack note must not collide with single-git pack"
        );

        // Removing the last skill in `tools.git.git` touches ONLY `s-double-git`,
        // preserves `s-single-git`, and retains the 0-skill pack note.
        let rem = remove_dormant_skills_in_pack_internal(&env.store, double_git_key, false).unwrap();
        assert!(rem.ok);
        assert_eq!(rem.removed.len(), 1);
        assert_eq!(rem.removed[0].skill_id, "s-double-git");
        assert!(env.store.get_skill_by_id("s-single-git").unwrap().is_some());
        assert!(rem.pack_note_preserved);
        assert_eq!(
            curation_notes::get_curation_note(CurationNoteScope::Pack, double_git_key)
                .unwrap()
                .unwrap()
                .note,
            "Pre-existing Wave 1 double-git note"
        );
    }

    #[test]
    fn post_r2_item_c_streaming_chunks_native_keys_exec_bits_and_post_preflight_preservation() {
        let env = test_env();
        let pack_url = "https://github.com/acme/item-c-stream.git";
        let pack_key = "repo:github.com/acme/item-c-stream";

        // 1. Multi-chunk (> 200 KiB) streaming comparison: equal vs last-byte-differing.
        let dir_central = env._tmp.path().join("chunk-central");
        let dir_dest = env._tmp.path().join("chunk-dest");
        fs::create_dir_all(&dir_central).unwrap();
        fs::create_dir_all(&dir_dest).unwrap();
        let big = vec![b'A'; 210 * 1024];
        fs::write(dir_central.join("big.bin"), &big).unwrap();
        fs::write(dir_dest.join("big.bin"), &big).unwrap();
        assert!(
            verify_disposable_unmodified_copy_tree(&dir_dest, &dir_central)
                .unwrap()
                .is_some(),
            "identical 210 KiB multi-chunk copies must verify"
        );
        let mut modified_big = big.clone();
        *modified_big.last_mut().unwrap() = b'Z';
        fs::write(dir_dest.join("big.bin"), &modified_big).unwrap();
        assert!(
            verify_disposable_unmodified_copy_tree(&dir_dest, &dir_central)
                .unwrap()
                .is_none(),
            "last-byte-differing 210 KiB file must fail streaming verification"
        );

        // 1b. Cross-platform witness check verifies exact `exec_mask` equality
        //     (`0o111` vs `0o100` vs `0` cannot collapse to a boolean).
        let witness_dir = env._tmp.path().join("witness-mask");
        fs::create_dir_all(&witness_dir).unwrap();
        let witness_file = witness_dir.join("run.sh");
        fs::write(&witness_file, b"#!/bin/sh\necho ok\n").unwrap();
        let base_witness = compare_regular_files_streaming(&witness_file, &witness_file)
            .unwrap()
            .expect("identical file witness");
        assert!(verify_file_matches_witness(&witness_file, &base_witness).unwrap());
        let mut altered_exec_witness = base_witness.clone();
        altered_exec_witness.exec_mask = base_witness.exec_mask ^ 0o100;
        assert!(
            !verify_file_matches_witness(&witness_file, &altered_exec_witness).unwrap(),
            "exec_mask differing by owner-exec bit must fail verification"
        );
        altered_exec_witness.exec_mask = base_witness.exec_mask ^ 0o011;
        assert!(
            !verify_file_matches_witness(&witness_file, &altered_exec_witness).unwrap(),
            "exec_mask differing by group/other-exec bits (0o111 vs 0o100) must fail verification"
        );

        // 2. Native OsString/PathBuf keys distinguish literal U+FFFD from other names
        //    (and on Unix, non-UTF-8 OsStr bytes + full `mode & 0o111` mask:
        //    both 0644 vs 0755 and 0755 vs 0700).
        let native_c = env._tmp.path().join("native-central");
        let native_d = env._tmp.path().join("native-dest");
        fs::create_dir_all(&native_c).unwrap();
        fs::create_dir_all(&native_d).unwrap();
        fs::write(native_c.join("file-\u{FFFD}.txt"), b"same").unwrap();
        #[cfg(unix)]
        {
            use std::ffi::OsStr;
            use std::os::unix::ffi::OsStrExt;
            use std::os::unix::fs::PermissionsExt;
            let raw_non_utf8 = OsStr::from_bytes(b"file-\xFF.txt");
            match fs::write(native_d.join(raw_non_utf8), b"same") {
                Ok(()) => {
                    assert!(
                        verify_disposable_unmodified_copy_tree(&native_d, &native_c)
                            .unwrap()
                            .is_none(),
                        "non-UTF-8 native filename must never collide with literal U+FFFD"
                    );
                }
                Err(err) if err.raw_os_error() == Some(libc::EILSEQ) => {
                    // Filesystems such as macOS APFS reject raw invalid-UTF-8
                    // filenames in the kernel (`EILSEQ`, errno 92); still assert
                    // distinct native keys against literal U+FFFD below.
                    fs::write(native_d.join("file-x.txt"), b"same").unwrap();
                    assert!(
                        verify_disposable_unmodified_copy_tree(&native_d, &native_c)
                            .unwrap()
                            .is_none(),
                        "distinct native filename must never collide with literal U+FFFD"
                    );
                }
                Err(err) => panic!("unexpected error writing non-UTF-8 fixture: {err}"),
            }

            let exec_c = env._tmp.path().join("exec-central");
            let exec_d = env._tmp.path().join("exec-dest");
            fs::create_dir_all(&exec_c).unwrap();
            fs::create_dir_all(&exec_d).unwrap();
            fs::write(exec_c.join("run.sh"), b"#!/bin/sh\necho ok\n").unwrap();
            fs::write(exec_d.join("run.sh"), b"#!/bin/sh\necho ok\n").unwrap();
            fs::set_permissions(exec_c.join("run.sh"), fs::Permissions::from_mode(0o644)).unwrap();
            fs::set_permissions(exec_d.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
            assert!(
                verify_disposable_unmodified_copy_tree(&exec_d, &exec_c)
                    .unwrap()
                    .is_none(),
                "chmod 0644 -> 0755 executable-mode change must block disposable copy removal"
            );

            // Full `mode & 0o111` check: 0755 (`0o111`) vs 0700 (`0o100`) must also
            // block disposal on BOTH preview and live removal!
            fs::set_permissions(exec_c.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
            fs::set_permissions(exec_d.join("run.sh"), fs::Permissions::from_mode(0o700)).unwrap();
            assert!(
                verify_disposable_unmodified_copy_tree(&exec_d, &exec_c)
                    .unwrap()
                    .is_none(),
                "chmod 0755 -> 0700 (0o111 vs 0o100) must block disposable copy removal"
            );

            // End-to-end preview + live removal check for 0755 vs 0700.
            let perm_pack_url = "https://github.com/acme/item-c-exec-mask.git";
            let perm_pack_key = "repo:github.com/acme/item-c-exec-mask";
            seed_skill(&env.store, "s-exec-mask", perm_pack_url, &[]);
            let central_script =
                crate::core::central_repo::skills_dir().join("s-exec-mask/run.sh");
            fs::write(&central_script, b"#!/bin/sh\necho ok\n").unwrap();
            fs::set_permissions(&central_script, fs::Permissions::from_mode(0o755)).unwrap();

            let perm_inst = env._tmp.path().join("inst-exec-mask");
            let perm_dest = perm_inst.join("s-exec-mask");
            fs::create_dir_all(&perm_dest).unwrap();
            fs::copy(
                crate::core::central_repo::skills_dir().join("s-exec-mask/SKILL.md"),
                perm_dest.join("SKILL.md"),
            )
            .unwrap();
            fs::copy(&central_script, perm_dest.join("run.sh")).unwrap();
            fs::set_permissions(perm_dest.join("run.sh"), fs::Permissions::from_mode(0o700))
                .unwrap();
            env.store
                .upsert_deployment_target(&target_registry::DeploymentTargetRecord {
                    id: "instance:codex:execmask".to_string(),
                    kind: target_registry::TargetKind::AgentInstance,
                    agent_key: "codex".to_string(),
                    instance_key: Some("execmask".to_string()),
                    project_id: None,
                    display_name: "Codex ExecMask".to_string(),
                    skills_dir: perm_inst.to_string_lossy().to_string(),
                    disabled_dir: None,
                    recursive_scan: false,
                    sync_mode_override: None,
                    auto_link_identical: false,
                    discovery_source: "test".to_string(),
                    enabled: true,
                    hidden: false,
                    created_at: 1,
                    updated_at: 1,
                })
                .unwrap();
            env.store
                .upsert_deployment(&target_registry::DeploymentRecord {
                    id: "dep-exec-mask".to_string(),
                    skill_id: "s-exec-mask".to_string(),
                    target_id: "instance:codex:execmask".to_string(),
                    relative_path: "s-exec-mask".to_string(),
                    target_path: perm_dest.to_string_lossy().to_string(),
                    mode: "copy".to_string(),
                    enabled: false,
                    status: "ok".to_string(),
                    synced_at: Some(1),
                    last_error: None,
                    source_hash: None,
                    deployed_tree_oid: None,
                })
                .unwrap();
            let preview_perm =
                remove_dormant_skills_in_pack_internal(&env.store, perm_pack_key, true).unwrap();
            assert!(preview_perm.would_remove.is_empty());
            assert!(preview_perm
                .skipped
                .iter()
                .any(|s| s.skill_id == "s-exec-mask" && s.reason == "diverged_inactive_copy"));
            let live_perm =
                remove_dormant_skills_in_pack_internal(&env.store, perm_pack_key, false).unwrap();
            assert!(live_perm.removed.is_empty());
            assert!(live_perm
                .skipped
                .iter()
                .any(|s| s.skill_id == "s-exec-mask" && s.reason == "diverged_inactive_copy"));
            assert!(perm_dest.join("run.sh").exists());
        }
        #[cfg(not(unix))]
        {
            fs::write(native_d.join("file-x.txt"), b"same").unwrap();
            assert!(
                verify_disposable_unmodified_copy_tree(&native_d, &native_c)
                    .unwrap()
                    .is_none()
            );
        }

        // 3. Snapshot-verified bottom-up removal preserves BOTH a file modified
        //    AND a new file added between preflight and cleanup!
        seed_skill(&env.store, "s-race-mod", pack_url, &[]);
        seed_skill(&env.store, "s-race-add", pack_url, &[]);

        let inst_dir = env._tmp.path().join("inst-stream-race");
        fs::create_dir_all(&inst_dir).unwrap();
        env.store
            .upsert_deployment_target(&target_registry::DeploymentTargetRecord {
                id: "instance:codex:race".to_string(),
                kind: target_registry::TargetKind::AgentInstance,
                agent_key: "codex".to_string(),
                instance_key: Some("race".to_string()),
                project_id: None,
                display_name: "Codex Race".to_string(),
                skills_dir: inst_dir.to_string_lossy().to_string(),
                disabled_dir: None,
                recursive_scan: false,
                sync_mode_override: None,
                auto_link_identical: false,
                discovery_source: "test".to_string(),
                enabled: true,
                hidden: false,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();

        // Sub-case (a): existing file modified right before cleanup -> preserved!
        let mod_dest = inst_dir.join("s-race-mod");
        fs::create_dir_all(&mod_dest).unwrap();
        fs::copy(
            crate::core::central_repo::skills_dir().join("s-race-mod/SKILL.md"),
            mod_dest.join("SKILL.md"),
        )
        .unwrap();
        env.store
            .upsert_deployment(&target_registry::DeploymentRecord {
                id: "dep-race-mod".to_string(),
                skill_id: "s-race-mod".to_string(),
                target_id: "instance:codex:race".to_string(),
                relative_path: "s-race-mod".to_string(),
                target_path: mod_dest.to_string_lossy().to_string(),
                mode: "copy".to_string(),
                enabled: false,
                status: "ok".to_string(),
                synced_at: Some(1),
                last_error: None,
                source_hash: None,
                deployed_tree_oid: None,
            })
            .unwrap();

        // Pin `s-race-add` temporarily so we run `s-race-mod` first with its own hook.
        crate::core::pinning::pin(&env.store, "s-race-add", Some("hold")).unwrap();
        TEST_MUTATE_DEST_BEFORE_CLEANUP.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(|dest_root: &Path| {
                fs::write(dest_root.join("SKILL.md"), "MODIFIED AFTER PREFLIGHT\n").unwrap();
            }));
        });
        let report_mod =
            remove_dormant_skills_in_pack_internal(&env.store, pack_key, false).unwrap();
        assert!(!report_mod.ok);
        assert!(report_mod.removed.iter().any(|r| r.skill_id == "s-race-mod"));
        assert_eq!(
            fs::read_to_string(mod_dest.join("SKILL.md")).unwrap(),
            "MODIFIED AFTER PREFLIGHT\n",
            "file modified after preflight must NOT be unlinked"
        );
        assert!(report_mod
            .errors
            .iter()
            .any(|e| e.reason.contains("changed after preflight")));

        // Sub-case (b): brand-new file added inside dest right before cleanup -> preserved!
        crate::core::pinning::unpin(&env.store, "s-race-add").unwrap();
        let add_dest = inst_dir.join("s-race-add");
        fs::create_dir_all(&add_dest).unwrap();
        fs::copy(
            crate::core::central_repo::skills_dir().join("s-race-add/SKILL.md"),
            add_dest.join("SKILL.md"),
        )
        .unwrap();
        env.store
            .upsert_deployment(&target_registry::DeploymentRecord {
                id: "dep-race-add".to_string(),
                skill_id: "s-race-add".to_string(),
                target_id: "instance:codex:race".to_string(),
                relative_path: "s-race-add".to_string(),
                target_path: add_dest.to_string_lossy().to_string(),
                mode: "copy".to_string(),
                enabled: false,
                status: "ok".to_string(),
                synced_at: Some(1),
                last_error: None,
                source_hash: None,
                deployed_tree_oid: None,
            })
            .unwrap();
        TEST_MUTATE_DEST_BEFORE_CLEANUP.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(|dest_root: &Path| {
                fs::write(dest_root.join("user-added.txt"), "DO NOT DELETE\n").unwrap();
            }));
        });
        let report_add =
            remove_dormant_skills_in_pack_internal(&env.store, pack_key, false).unwrap();
        assert!(!report_add.ok);
        assert!(report_add.removed.iter().any(|r| r.skill_id == "s-race-add"));
        assert_eq!(
            fs::read_to_string(add_dest.join("user-added.txt")).unwrap(),
            "DO NOT DELETE\n",
            "newly added file after preflight must survive snapshot-verified cleanup"
        );
        assert!(
            add_dest.join("SKILL.md").exists(),
            "unexpected post-preflight entry must abort before unlinking preflighted files"
        );
        assert!(report_add
            .errors
            .iter()
            .any(|e| e.reason.contains("destination cleanup failed")));

        // Sub-case (c): replacement swapped in RIGHT AT the removal boundary
        // (after initial Phase 2 witness check, right before atomic quarantine
        // rename) -> quarantined entry fails witness verification, is restored
        // intact to its original path with zero leftover `.sm-retire-*` files,
        // and cleanup errors while preserving committed DB/metadata receipts!
        seed_skill(&env.store, "s-race-boundary", pack_url, &[]);
        let boundary_dest = inst_dir.join("s-race-boundary");
        fs::create_dir_all(&boundary_dest).unwrap();
        fs::copy(
            crate::core::central_repo::skills_dir().join("s-race-boundary/SKILL.md"),
            boundary_dest.join("SKILL.md"),
        )
        .unwrap();
        env.store
            .upsert_deployment(&target_registry::DeploymentRecord {
                id: "dep-race-boundary".to_string(),
                skill_id: "s-race-boundary".to_string(),
                target_id: "instance:codex:race".to_string(),
                relative_path: "s-race-boundary".to_string(),
                target_path: boundary_dest.to_string_lossy().to_string(),
                mode: "copy".to_string(),
                enabled: false,
                status: "ok".to_string(),
                synced_at: Some(1),
                last_error: None,
                source_hash: None,
                deployed_tree_oid: None,
            })
            .unwrap();
        TEST_REPLACE_FILE_AT_UNLINK_BOUNDARY.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(|target_file: &Path| {
                // Atomically swap a brand-new unverified file into `SKILL.md`
                // (new inode + new bytes) right at the removal boundary.
                let replacement = target_file
                    .parent()
                    .unwrap()
                    .join(".tmp-external-replacement");
                fs::write(&replacement, "UNVERIFIED BOUNDARY REPLACEMENT\n").unwrap();
                fs::remove_file(target_file).unwrap();
                fs::rename(&replacement, target_file).unwrap();
            }));
        });
        let report_boundary =
            remove_dormant_skills_in_pack_internal(&env.store, pack_key, false).unwrap();
        assert!(!report_boundary.ok);
        assert!(report_boundary
            .removed
            .iter()
            .any(|r| r.skill_id == "s-race-boundary"));
        assert_eq!(
            fs::read_to_string(boundary_dest.join("SKILL.md")).unwrap(),
            "UNVERIFIED BOUNDARY REPLACEMENT\n",
            "unverified file swapped at removal boundary must be restored intact"
        );
        let leftover_quarantine: Vec<_> = fs::read_dir(&boundary_dest)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with(".sm-retire-"))
            .collect();
        assert!(
            leftover_quarantine.is_empty(),
            "zero .sm-retire-* quarantine files may remain after restore: {leftover_quarantine:?}"
        );
        assert!(report_boundary
            .errors
            .iter()
            .any(|e| e.reason.contains("changed at removal boundary")));

        // Sub-case (d): original slot is ALSO populated concurrently right
        // before quarantine restoration runs on a witness mismatch -> atomic
        // `sync_engine::rename_noreplace` refuses to overwrite the newer
        // occupant, preserving BOTH the newer file at `SKILL.md` AND the
        // quarantined replacement at `.sm-retire-*`, and surfacing the exact
        // quarantine recovery path in `report.errors`!
        seed_skill(&env.store, "s-race-occupied", pack_url, &[]);
        let occupied_dest = inst_dir.join("s-race-occupied");
        fs::create_dir_all(&occupied_dest).unwrap();
        fs::copy(
            crate::core::central_repo::skills_dir().join("s-race-occupied/SKILL.md"),
            occupied_dest.join("SKILL.md"),
        )
        .unwrap();
        env.store
            .upsert_deployment(&target_registry::DeploymentRecord {
                id: "dep-race-occupied".to_string(),
                skill_id: "s-race-occupied".to_string(),
                target_id: "instance:codex:race".to_string(),
                relative_path: "s-race-occupied".to_string(),
                target_path: occupied_dest.to_string_lossy().to_string(),
                mode: "copy".to_string(),
                enabled: false,
                status: "ok".to_string(),
                synced_at: Some(1),
                last_error: None,
                source_hash: None,
                deployed_tree_oid: None,
            })
            .unwrap();
        TEST_REPLACE_FILE_AT_UNLINK_BOUNDARY.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(|target_file: &Path| {
                let replacement = target_file
                    .parent()
                    .unwrap()
                    .join(".tmp-first-replacement");
                fs::write(&replacement, "FIRST UNVERIFIED REPLACEMENT\n").unwrap();
                fs::remove_file(target_file).unwrap();
                fs::rename(&replacement, target_file).unwrap();
            }));
        });
        TEST_POPULATE_SLOT_BEFORE_RESTORE.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(|target_file: &Path| {
                fs::write(target_file, "NEWER OCCUPANT AT ORIGINAL SLOT\n").unwrap();
            }));
        });
        let report_occupied =
            remove_dormant_skills_in_pack_internal(&env.store, pack_key, false).unwrap();
        assert!(!report_occupied.ok);
        assert!(report_occupied
            .removed
            .iter()
            .any(|r| r.skill_id == "s-race-occupied"));
        assert_eq!(
            fs::read_to_string(occupied_dest.join("SKILL.md")).unwrap(),
            "NEWER OCCUPANT AT ORIGINAL SLOT\n",
            "atomic no-replace restore must NEVER overwrite a newer occupant at original slot"
        );
        let preserved_quarantine: Vec<PathBuf> = fs::read_dir(&occupied_dest)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with(".sm-retire-"))
            })
            .collect();
        assert_eq!(
            preserved_quarantine.len(),
            1,
            "quarantined replacement must remain recoverable alongside newer occupant: {preserved_quarantine:?}"
        );
        assert_eq!(
            fs::read_to_string(&preserved_quarantine[0]).unwrap(),
            "FIRST UNVERIFIED REPLACEMENT\n",
            "quarantined file must retain the first replacement bytes intact"
        );
        let quarantine_display = preserved_quarantine[0].display().to_string();
        assert!(
            report_occupied.errors.iter().any(|e| {
                e.reason.contains("quarantined entry preserved at")
                    && e.reason.contains(&quarantine_display)
            }),
            "error report must surface the exact quarantine recovery path {quarantine_display:?}: {:?}",
            report_occupied.errors
        );
    }

    #[test]
    fn post_r2_item_f_typed_tag_facet_error_classification_no_substring_heuristics() {
        let env = test_env();
        seed_skill(&env.store, "s-lock-tag", "https://github.com/acme/t.git", &["lock"]);

        // (1) Validation error naming source tag `"lock"` with empty target -> `InvalidInput`
        //     (NOT `Io` despite the substring `"lock"` in the error message!).
        let bad_plan = TagFacetMigrationPlan {
            actions: vec![tag_facets::TagFacetMigrationAction {
                from_tag: "lock".to_string(),
                to_tag: Some("".to_string()),
                action: tag_facets::TagFacetMigrationActionKind::Rename,
                reason: "bad".to_string(),
                affected_skill_count: 1,
                affected_skill_ids: vec!["s-lock-tag".to_string()],
                expected_skill_ids: vec!["s-lock-tag".to_string()],
            }],
            total_tags_inspected: 1,
            total_skills_affected: 1,
            drop_profile_tags: false,
        };
        let val_err =
            apply_tag_facet_migration_internal(&env.store, Some(bad_plan), false, false)
                .unwrap_err();
        assert_eq!(
            val_err.kind,
            ErrorKind::InvalidInput,
            "rename of tag named 'lock' to '' must classify as InvalidInput, got {val_err:?}"
        );

        // (2) Linked `.skills-manager` metadata root -> `Io`.
        let outside = env._tmp.path().join("outside-meta");
        fs::create_dir_all(&outside).unwrap();
        let meta_dir = sync_metadata::metadata_dir();
        if meta_dir.exists() {
            fs::remove_dir_all(&meta_dir).unwrap();
        }
        create_dir_link_for_test(&outside, &meta_dir);
        let io_err =
            apply_tag_facet_migration_internal(&env.store, None, false, false).unwrap_err();
        assert_eq!(
            io_err.kind,
            ErrorKind::Io,
            "linked .skills-manager must classify as Io, got {io_err:?}"
        );
        #[cfg(windows)]
        junction::delete(&meta_dir).unwrap();
        #[cfg(unix)]
        fs::remove_file(&meta_dir).unwrap();
        fs::create_dir_all(&meta_dir).unwrap();

        // (3) Dropped `skill_tags` table -> `Database` (bare rusqlite "no such table").
        env.store
            .in_write_transaction(|conn| conn.execute_batch("DROP TABLE skill_tags;"))
            .unwrap();
        let db_err =
            apply_tag_facet_migration_internal(&env.store, None, false, false).unwrap_err();
        assert_eq!(
            db_err.kind,
            ErrorKind::Database,
            "dropped skill_tags table must classify as Database, got {db_err:?}"
        );
    }

    #[test]
    fn remove_dormant_preserves_wsl_deployed_and_inactive_wsl_skills_while_removing_unlinked_dormant_under_probe_timeout()
    {
        use crate::core::target_registry::hermes_profiles::{
            self, WslRunningProbeResult, WSL_RUNNING_PROBE_TIMEOUT,
        };
        use crate::core::target_registry::{DeploymentRecord, DeploymentTargetRecord, TargetKind};

        let env = test_env();
        let _guard = hermes_profiles::scoped_test_running_wsl_probe(Some(
            WslRunningProbeResult::TimedOut(WSL_RUNNING_PROBE_TIMEOUT),
        ));
        let repo_url = "https://github.com/acme/wsl-pack.git";
        seed_skill(&env.store, "s-active-wsl", repo_url, &[]);
        seed_skill(&env.store, "s-inactive-wsl", repo_url, &[]);
        seed_skill(&env.store, "s-truly-dormant", repo_url, &[]);

        let wsl_root = r"\\wsl.localhost\timeout-pack-sm-a9x\home\u\.freehand\skills";
        env.store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: "global:freehand".to_string(),
                kind: TargetKind::GlobalAgent,
                agent_key: "freehand".to_string(),
                instance_key: None,
                project_id: None,
                display_name: "Freehand".to_string(),
                skills_dir: wsl_root.to_string(),
                disabled_dir: None,
                recursive_scan: false,
                sync_mode_override: Some("copy".to_string()),
                auto_link_identical: false,
                discovery_source: "custom_tool".to_string(),
                enabled: true,
                hidden: false,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();

        // Active deployment on global:freehand -> must skip as "deployed".
        env.store
            .upsert_deployment(&DeploymentRecord {
                id: "dep-active-wsl".to_string(),
                skill_id: "s-active-wsl".to_string(),
                target_id: "global:freehand".to_string(),
                relative_path: "s-active-wsl".to_string(),
                target_path: format!(r"{wsl_root}\s-active-wsl"),
                mode: "copy".to_string(),
                enabled: true,
                status: "ok".to_string(),
                synced_at: Some(1),
                last_error: None,
                source_hash: None,
                deployed_tree_oid: None,
            })
            .unwrap();

        // Inactive (disabled) deployment on global:freehand -> preflight must fail closed as "offline_tracked_deployment".
        env.store
            .upsert_deployment(&DeploymentRecord {
                id: "dep-inactive-wsl".to_string(),
                skill_id: "s-inactive-wsl".to_string(),
                target_id: "global:freehand".to_string(),
                relative_path: "s-inactive-wsl".to_string(),
                target_path: format!(r"{wsl_root}\s-inactive-wsl"),
                mode: "copy".to_string(),
                enabled: false,
                status: "ok".to_string(),
                synced_at: Some(1),
                last_error: None,
                source_hash: None,
                deployed_tree_oid: None,
            })
            .unwrap();

        let pack_key = "repo:github.com/acme/wsl-pack";
        let preview = remove_dormant_skills_in_pack_internal(&env.store, pack_key, true).unwrap();
        assert!(preview.ok);
        assert_eq!(
            preview
                .would_remove
                .iter()
                .map(|c| c.skill_id.as_str())
                .collect::<Vec<_>>(),
            vec!["s-truly-dormant"]
        );
        assert!(preview
            .skipped
            .iter()
            .any(|s| s.skill_id == "s-active-wsl" && s.reason == "deployed"));
        assert!(preview
            .skipped
            .iter()
            .any(|s| s.skill_id == "s-inactive-wsl" && s.reason == "offline_tracked_deployment"));

        let applied = remove_dormant_skills_in_pack_internal(&env.store, pack_key, false).unwrap();
        assert!(applied.ok, "unexpected errors: {:?}", applied.errors);
        assert_eq!(
            applied
                .removed
                .iter()
                .map(|c| c.skill_id.as_str())
                .collect::<Vec<_>>(),
            vec!["s-truly-dormant"]
        );
        assert!(env.store.get_skill_by_id("s-active-wsl").unwrap().is_some());
        assert!(env.store.get_skill_by_id("s-inactive-wsl").unwrap().is_some());
        assert!(env.store.get_skill_by_id("s-truly-dormant").unwrap().is_none());
    }
}
