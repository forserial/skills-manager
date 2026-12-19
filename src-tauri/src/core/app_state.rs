use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result};

use super::{
    central_repo, content_hash, copy_journal, scenario_service, skill_metadata,
    skill_store::{SkillRecord, SkillStore, SkillTargetRecord},
    sync_engine, sync_metadata, tool_adapters, tool_service,
};

/// Per-stage timings collected during `initialize_store`. The struct is
/// returned to the caller so the log lines can be emitted once
/// `tauri_plugin_log` is registered — anything logged from inside this
/// function would otherwise be dropped because the logger isn't installed
/// until later in `tauri::Builder::setup`. See issue #153.
#[derive(Debug, Clone)]
pub struct StartupTimings {
    pub ensure_central_repo_ms: u128,
    pub open_store_ms: u128,
    pub migrate_legacy_tool_keys_ms: u128,
    pub skill_count: usize,
    pub reindex_from_metadata_ms: Option<u128>,
    pub restore_sync_included_ms: u128,
    pub restore_sync_included_changed: bool,
    pub write_all_from_db_ms: Option<u128>,
    pub apply_scenario_ms: u128,
    /// "default_startup" (Tauri app) or "cli" (CLI bin). Defaults to
    /// `"unknown"` so a struct that escapes `initialize_store_inner`
    /// without being fully populated still produces an obvious value in
    /// the log instead of an empty string.
    pub apply_scenario_kind: &'static str,
    pub total_ms: u128,
}

impl Default for StartupTimings {
    fn default() -> Self {
        Self {
            ensure_central_repo_ms: 0,
            open_store_ms: 0,
            migrate_legacy_tool_keys_ms: 0,
            skill_count: 0,
            reindex_from_metadata_ms: None,
            restore_sync_included_ms: 0,
            restore_sync_included_changed: false,
            write_all_from_db_ms: None,
            apply_scenario_ms: 0,
            apply_scenario_kind: "unknown",
            total_ms: 0,
        }
    }
}

pub fn initialize_store() -> Result<(Arc<SkillStore>, StartupTimings)> {
    initialize_store_inner(true, true, None)
}

pub fn initialize_cli_store() -> Result<Arc<SkillStore>> {
    initialize_store_inner(false, false, None).map(|(store, _)| store)
}

pub fn initialize_external_cli_store(requested: &Path) -> Result<Arc<SkillStore>> {
    // Hash the existing root even on the first launch. On Windows an absent
    // directory and its eventual canonical path have different spellings.
    std::fs::create_dir_all(requested)
        .with_context(|| format!("Cannot create external skills root {}", requested.display()))?;
    let root = dunce::canonicalize(requested)?;
    central_repo::set_runtime_base_dir_override(Some(central_repo::external_base_dir(&root)));
    central_repo::set_runtime_skills_dir_override(Some(root));
    initialize_store_inner(false, false, Some(requested)).map(|(store, _)| store)
}

/// Zero-footprint CLI store opener for Wave 2 `--dry-run` invocations
/// (`CODEX-W2-24`).
///
/// Never creates an absent `--skills-root` or central repo directory, and never
/// initializes or modifies a SQLite database on disk:
/// - If the database already exists, opens it strictly read-only.
/// - Otherwise returns an ephemeral in-memory `SkillStore` with schema ready.
pub fn initialize_cli_store_dry_run(external_root: Option<&Path>) -> Result<Arc<SkillStore>> {
    if let Some(requested) = external_root {
        let resolved = if requested.exists() {
            dunce::canonicalize(requested)?
        } else if requested.is_absolute() {
            requested.to_path_buf()
        } else {
            std::env::current_dir()?.join(requested)
        };
        central_repo::set_runtime_base_dir_override(Some(central_repo::external_base_dir(
            &resolved,
        )));
        central_repo::set_runtime_skills_dir_override(Some(resolved));
    }

    let db_path = central_repo::db_path();
    if db_path.exists() {
        Ok(Arc::new(
            SkillStore::open_read_only(&db_path).context("Failed to open database read-only")?,
        ))
    } else {
        Ok(Arc::new(
            SkillStore::new_in_memory().context("Failed to initialize dry-run store")?,
        ))
    }
}

fn reindex_or_rebuild_metadata(store: &SkillStore) -> Result<()> {
    let Err(err) = sync_metadata::reindex_from_metadata(store) else {
        return Ok(());
    };
    // #421: empty skill metadata used to abort every launch. When the
    // database still holds a library whose directories all exist, it is the
    // better record: rebuild the metadata from it. Otherwise keep refusing —
    // starting with an empty library would let the auto backup commit that
    // emptiness.
    if err.is::<sync_metadata::EmptySkillMetadata>() && db_library_is_intact(store) {
        central_repo::record_startup_error(format!(
            "sync metadata: {err}; rebuilt it from the database"
        ));
        return sync_metadata::write_all_from_db(store)
            .context("Failed to rebuild sync metadata from the database");
    }
    Err(err.context("Failed to reindex from sync metadata"))
}

/// The database can stand in for empty metadata only if it covers the whole
/// library: non-empty, every record's directory exists, and every skill
/// directory in the central repo has a record.
fn db_library_is_intact(store: &SkillStore) -> bool {
    let Ok(skills) = store.get_all_skills() else {
        return false;
    };
    let canon = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    let mut recorded = std::collections::HashSet::new();
    for skill in &skills {
        let path = Path::new(&skill.central_path);
        if !path.is_dir() {
            return false;
        }
        recorded.insert(canon(path));
    }
    if recorded.is_empty() {
        return false;
    }
    let mut walk = walkdir::WalkDir::new(central_repo::skills_dir())
        .min_depth(1)
        .max_depth(6)
        .into_iter()
        .filter_entry(|e| {
            let name = e.file_name().to_string_lossy();
            name != ".git" && name != ".skills-manager"
        });
    while let Some(entry) = walk.next() {
        let Ok(entry) = entry else {
            return false;
        };
        if entry.file_type().is_dir() && skill_metadata::is_valid_skill_dir(entry.path()) {
            if !recorded.contains(&canon(entry.path())) {
                return false;
            }
            // A skill's own subfolders are its content, not more skills.
            walk.skip_current_dir();
        }
    }
    true
}

/// For CLI `repo set-path` / `reset-path`: also carry out the move now, unless
/// the app is running (it then moves at its next launch).
pub fn initialize_cli_store_moving_repo() -> Result<Arc<SkillStore>> {
    initialize_store_inner(false, true, None).map(|(store, _)| store)
}

fn initialize_store_inner(
    apply_startup_default: bool,
    allow_migration: bool,
    external_root: Option<&Path>,
) -> Result<(Arc<SkillStore>, StartupTimings)> {
    let total_start = Instant::now();
    let mut timings = StartupTimings::default();

    let step = Instant::now();
    central_repo::ensure_central_repo(allow_migration).context("Failed to create central repo")?;
    timings.ensure_central_repo_ms = step.elapsed().as_millis();

    let db_path = central_repo::db_path();
    let step = Instant::now();
    let store = Arc::new(SkillStore::new(&db_path).context("Failed to initialize database")?);
    if let Some(requested) = external_root {
        store.resolve_external_record_paths(requested, &central_repo::skills_dir())?;
    }
    timings.open_store_ms = step.elapsed().as_millis();

    let step = Instant::now();
    tool_service::migrate_legacy_tool_keys(&store)
        .map_err(|e| anyhow::anyhow!(e.to_string()))
        .context("Failed to migrate legacy tool keys")?;
    timings.migrate_legacy_tool_keys_ms = step.elapsed().as_millis();

    if allow_migration {
        if let Some((from, to)) = central_repo::take_repoint_from() {
            // Never fatal: the library itself is intact at `to`. Keep the
            // marker while anything failed, so the next launch retries.
            let done = match repoint_after_move(&store, &from, &to) {
                Ok(failures) => failures == 0,
                Err(err) => {
                    central_repo::record_startup_error(format!(
                        "central repo: repointing paths after the move failed ({err:#})"
                    ));
                    false
                }
            };
            if done {
                if let Err(err) = central_repo::clear_repoint_from() {
                    central_repo::record_startup_error(format!(
                        "central repo: cannot clear the repoint marker ({err:#}); it will rerun"
                    ));
                }
            }
        }
    }
    repoint_after_legacy_adoption(&store); // sm-2eo.7

    timings.skill_count = store.get_all_skills().map(|s| s.len()).unwrap_or(0);

    // sm-m4g: a new library gets its "Default" preset here, because a later step
    // can write metadata, and a library with metadata no longer counts as new.
    scenario_service::ensure_cli_scenario_state(&store)
        .map_err(|e| anyhow::anyhow!(e.to_string()))
        .context("Failed to initialize the default preset")?;

    super::swap_leftovers::recover_at_startup(&store); // sm-69q.23: before the reindex looks for folders
    // sm-wm7: likewise. A "Use remote" left part way leaves the library part
    // changed, and the reindex waits for a start that settles it (Codex #17).
    let use_remote_settled = super::local_only_files::recover_use_remote_at_startup();
    let mut reindex_settled = use_remote_settled;
    if sync_metadata::metadata_exists() {
        // Until a reindex reads the metadata, no write replaces or deletes a
        // record (sm-2eo.7).
        let old_library_in = super::reindex_guard::ensure_old_library_in()
            .map_err(|put_off| central_repo::record_startup_error(format!("{put_off:#}")))
            .is_ok();
        if old_library_in && use_remote_settled {
            let step = Instant::now();
            reindex_or_rebuild_metadata(&store)?;
            timings.reindex_from_metadata_ms = Some(step.elapsed().as_millis());
        } else {
            reindex_settled = false;
            // As the reindex would: a snapshot part synced opens nothing, and
            // nothing a skill taken in waits for is settled on it (R9).
            sync_metadata::ensure_complete_skill_snapshot()
                .context("Failed to reindex from sync metadata")?;
        }
    }

    let step = Instant::now();
    let changed = scenario_service::restore_all_skills_sync_included(&store)
        .map_err(|e| anyhow::anyhow!(e.to_string()))
        .context("Failed to restore skill sync inclusion")?;
    timings.restore_sync_included_ms = step.elapsed().as_millis();
    timings.restore_sync_included_changed = changed;
    if changed {
        let step = Instant::now();
        sync_metadata::write_all_from_db(&store)
            .context("Failed to persist restored skill sync inclusion")?;
        timings.write_all_from_db_ms = Some(step.elapsed().as_millis());
    }

    let step = Instant::now();
    if apply_startup_default {
        if reindex_settled {
            seed_initial_local_checkpoints_at_startup(&store);
        }
        // Before the startup sync, which would rewrite the active preset's
        // off-mode deployments too, but without counting them for the notice.
        let conversion = convert_deployments_at_startup(&store);
        *STARTUP_CONVERSION.lock().unwrap_or_else(|e| e.into_inner()) = conversion;
        scenario_service::ensure_default_startup_scenario(&store)
            .map_err(|e| anyhow::anyhow!(e.to_string()))
            .context("Failed to initialize startup scenario")?;
        timings.apply_scenario_kind = "default_startup";
    } else {
        scenario_service::ensure_cli_scenario_state(&store)
            .map_err(|e| anyhow::anyhow!(e.to_string()))
            .context("Failed to initialize CLI scenario state")?;
        timings.apply_scenario_kind = "cli";
    }
    timings.apply_scenario_ms = step.elapsed().as_millis();

    timings.total_ms = total_start.elapsed().as_millis();
    Ok((store, timings))
}

/// Guarded, idempotent first-open checkpoint seeding (CODEX-17).
/// Runs only on normal app open after authoritative recovery and reindex.
/// Any skill that already has a `fork-checkpoint.<id>.json` file (even if
/// edited or unreadable) is skipped without touching disk or acquiring a lock,
/// so subsequent opens never auto-accept edits. Per-skill failures are logged
/// without failing startup.
pub(crate) fn seed_initial_local_checkpoints_at_startup(store: &SkillStore) {
    let skills = match store.get_all_skills_strict() {
        Ok(skills) => skills,
        Err(err) => {
            central_repo::record_startup_error(format!(
                "checkpoints: could not inspect skills for initial checkpoint seeding ({err:#})"
            ));
            return;
        }
    };
    let needs_seed = skills.iter().any(|skill| {
        super::baseline::is_checkpoint_source(&skill.source_type)
            && !super::baseline::has_checkpoint_file(&skill.id)
            && !super::source_state::has_pending_source_transition(&skill.id)
    });
    if !needs_seed {
        return;
    }
    match super::baseline::seed_missing_local_checkpoints(store, false) {
        Ok(report) => {
            for failed in report
                .skills
                .iter()
                .filter(|entry| entry.status == super::baseline::SeedCheckpointStatus::Failed)
            {
                central_repo::record_startup_error(format!(
                    "checkpoints: could not seed initial checkpoint for {} ({}): {}",
                    failed.name,
                    failed.skill_id,
                    failed.message.as_deref().unwrap_or("unknown error")
                ));
            }
        }
        Err(err) => {
            central_repo::record_startup_error(format!(
                "checkpoints: initial local checkpoint seeding failed ({err:#})"
            ));
        }
    }
}

/// The notice of this launch's conversion, kept until the app's window asks.
static STARTUP_CONVERSION: std::sync::Mutex<Option<scenario_service::StartupConversion>> =
    std::sync::Mutex::new(None);

/// What the conversion at this launch changed, once: a reload of the window
/// does not announce it again.
pub fn take_startup_conversion() -> Option<scenario_service::StartupConversion> {
    STARTUP_CONVERSION
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
}

/// Convert the deployments recorded in a mode their agent no longer gets: a
/// link after the setting changed to Copy (#654), or an Antigravity junction
/// (#653). A no-op when every record matches. Never fatal, and whatever failed
/// is still off its mode at the next launch, so it is retried.
fn convert_deployments_at_startup(store: &SkillStore) -> Option<scenario_service::StartupConversion> {
    let conversion = match scenario_service::convert_targets_at_startup(store) {
        Ok(conversion) => conversion,
        Err(err) => {
            central_repo::record_startup_error(format!(
                "sync mode: cannot look for deployments to convert ({err})"
            ));
            return None;
        }
    };
    if let Some(err) = &conversion.error {
        central_repo::record_startup_error(format!(
            "sync mode: some deployments could not be converted ({err})"
        ));
    }
    scenario_service::record_startup_conversion(store, &conversion)
}

impl StartupTimings {
    /// Emit a single human-readable log block from the captured timings.
    /// Called from `tauri::Builder::setup` once `tauri_plugin_log` is
    /// installed; calling it before that point would lose the output to
    /// the no-op default logger.
    pub fn log(&self) {
        log::info!(
            "startup: initialize_store total {} ms (skills={})",
            self.total_ms,
            self.skill_count
        );
        log::info!(
            "startup: ensure_central_repo {} ms, open_store {} ms, migrate_legacy_tool_keys {} ms",
            self.ensure_central_repo_ms,
            self.open_store_ms,
            self.migrate_legacy_tool_keys_ms
        );
        if let Some(ms) = self.reindex_from_metadata_ms {
            log::info!(
                "startup: reindex_from_metadata {} ms (skills={})",
                ms,
                self.skill_count
            );
        }
        if self.restore_sync_included_changed {
            log::info!(
                "startup: restore_sync_included changed in {} ms, write_all_from_db {} ms",
                self.restore_sync_included_ms,
                self.write_all_from_db_ms.unwrap_or(0)
            );
        } else {
            log::info!(
                "startup: restore_sync_included no-op in {} ms",
                self.restore_sync_included_ms
            );
        }
        log::info!(
            "startup: apply_scenario ({}) {} ms (skills={})",
            self.apply_scenario_kind,
            self.apply_scenario_ms,
            self.skill_count
        );
    }
}

/// The old `~/.agent-skills` library moved in whichever opened it first, the
/// app or an ordinary CLI command, so whichever opens the store points what
/// still names it at the library: the paths its database recorded and the
/// links deployed from it, each once what it names has moved in. A skill
/// that moves in gets the sync record it lacks, without which the next
/// reindex would take it as deleted on another device. Never fatal; the
/// marker stays until nothing failed, every such record is written, and all
/// of the old library is in. On a library no sync snapshot is in, nor on
/// its way, records wait for one, kept aside: the old library is in until
/// one arrives (sm-2eo.7 R12). Nothing while a record kept aside cannot be
/// read: it is never written over (R16).
fn repoint_after_legacy_adoption(store: &SkillStore) {
    if let Err(err) = central_repo::ensure_awaited_sync_records_readable() {
        central_repo::record_startup_error(format!(
            "central repo: what names the old library is not rewritten, because the record of \
             the skills taken in from it that wait for a sync snapshot cannot be read as this \
             version keeps it ({err:#})"
        ));
        return;
    }
    if sync_metadata::snapshot_here_or_arriving() {
        if let Err(err) = central_repo::resume_awaited_sync_records() {
            central_repo::record_startup_error(format!(
                "sync metadata: the records of the skills taken in from the old library, kept \
                 for a sync snapshot, are not written now one is here ({err:#})"
            ));
        }
    }
    let mut repoint = match central_repo::take_legacy_repoint_from() {
        Ok(Some(repoint)) => repoint,
        Ok(None) => return,
        Err(err) => {
            central_repo::record_startup_error(format!(
                "central repo: what names the old library is not rewritten, because the record \
                 of taking it in cannot be read as this version keeps it ({err:#})"
            ));
            return;
        }
    };
    let in_old_library = |path: &str| {
        central_repo::relative_below_old(Path::new(path), &repoint.from, &repoint.to).is_some()
    };
    let waiting: Vec<String> = match store.get_all_skills() {
        Ok(skills) => skills
            .into_iter()
            .filter(|skill| in_old_library(&skill.central_path))
            .map(|skill| skill.id)
            .collect(),
        Err(_) => Vec::new(),
    };
    // Before any of them leaves the old library: a start that stops before
    // writing a record writes it at the next (sm-2eo.7 R8).
    if let Err(err) = repoint.await_sync_records(waiting) {
        central_repo::record_startup_error(format!(
            "central repo: what names the old library {} is not rewritten, because the \
             skills still to have a sync record cannot be kept ({err:#})",
            repoint.from.display()
        ));
        return;
    }
    if repoint.can_prove_moves() {
        prove_what_moved(store, &mut repoint);
    }
    let rebase = Rebase::WhatMoved(&repoint);
    let failures = repoint_paths(store, &repoint.from, &repoint.to, rebase).unwrap_or_else(|err| {
        central_repo::record_startup_error(format!(
            "central repo: repointing what names the old library {} failed ({err:#})",
            repoint.from.display()
        ));
        1
    });
    let pending: Vec<String> = repoint.pending_sync_ids().iter().cloned().collect();
    let settled = sync_metadata::write_missing_skill_records(store, &pending)
        .and_then(|settled| repoint.sync_records_settled(&settled));
    if let Err(err) = settled {
        central_repo::record_startup_error(format!(
            "sync metadata: the records of the skills taken in from the old library cannot \
             be written ({err:#}); the next start writes them"
        ));
    }
    if failures > 0 {
        return;
    }
    if !repoint.pending_sync_ids().is_empty() {
        if sync_metadata::snapshot_here_or_arriving() {
            return;
        }
        if let Err(err) = central_repo::await_snapshot_for_sync_records() {
            central_repo::record_startup_error(format!(
                "central repo: the skills taken in from the old library {} wait for a sync \
                 snapshot to write their records in, but its record cannot be kept aside \
                 ({err:#}); the next start tries again",
                repoint.from.display()
            ));
        }
        return;
    }
    if let Err(err) = central_repo::clear_legacy_repoint_from() {
        central_repo::record_startup_error(format!(
            "central repo: what names the old library {} is rewritten, but its record cannot \
             be cleared ({err:#}); the next start clears it",
            repoint.from.display()
        ));
    }
}

/// Prove which of what an old skill's row names in the old library moved
/// in without a record of it: the skill's folder, and a local folder it was
/// taken from. One is taken for moved in where nothing is left at its old
/// path, no row names the same path here, and the folder there is a skill
/// folder holding what the content hash its row keeps says (sm-2eo.7 R9).
/// A name proves nothing: another folder may have it (sm-2eo.7 R14). A row
/// names a folder through whichever path leads there (sm-2eo.7 R10).
fn prove_what_moved(store: &SkillStore, repoint: &mut central_repo::LegacyRepoint) {
    // A row that cannot be read leaves the proof to a start that can.
    let Ok(skills) = store.get_all_skills_strict() else {
        return;
    };
    let claims = Claims::of(skills.iter().flat_map(recorded_paths).map(Path::new));
    let mut proven = Vec::new();
    for skill in &skills {
        let Some(hash) = skill.content_hash.as_deref().filter(|hash| !hash.is_empty()) else {
            continue;
        };
        // Each path the row records in the old library.
        let mut rels: Vec<PathBuf> = Vec::new();
        for path in recorded_paths(skill) {
            let rel = central_repo::relative_below_old(Path::new(path), &repoint.from, &repoint.to);
            if let Some(rel) = rel.filter(|rel| !rels.contains(rel)) {
                rels.push(rel);
            }
        }
        for rel in &rels {
            let here = repoint.to.join(rel);
            let may_have_moved = !repoint.moved_in(rel)
                && !central_repo::is_taken(&repoint.from.join(rel))
                && skill_metadata::is_valid_skill_dir(&here)
                && !claims.names(&here);
            if !may_have_moved {
                continue;
            }
            let proves = content_hash::hash_directory(&here).is_ok_and(|actual| actual == hash);
            if let (true, Ok(digest)) = (proves, central_repo::entry_digest(&here)) {
                proven.push((rel.clone(), digest));
            }
        }
    }
    for (rel, digest) in proven {
        repoint.prove_moved(&rel, digest);
    }
    if let Err(err) = repoint.finish_proving() {
        central_repo::record_startup_error(format!(
            "central repo: what was proven moved in from the old library {} cannot be kept \
             ({err:#}); it is proven again at the next start",
            repoint.from.display()
        ));
    }
}

/// The paths a skill's row records: its folder first, then where it was
/// taken from, as given and as resolved.
fn recorded_paths(skill: &SkillRecord) -> impl Iterator<Item = &str> {
    std::iter::once(skill.central_path.as_str())
        .chain(skill.source_ref.as_deref())
        .chain(skill.source_ref_resolved.as_deref())
}

/// Where the paths the rows record lead, on disk (sm-2eo.7 R10).
struct Claims {
    places: Vec<PathBuf>,
}

impl Claims {
    /// Where each of `paths` leads. A relative one, as a URL is, leads to
    /// nothing here, and neither does one that cannot be followed.
    fn of<'a>(paths: impl Iterator<Item = &'a Path>) -> Self {
        let places = paths
            .filter(|path| path.is_absolute())
            .filter_map(|path| dunce::canonicalize(path).ok())
            .collect();
        Claims { places }
    }

    /// Whether a row names `folder`, through whichever path leads there.
    fn names(&self, folder: &Path) -> bool {
        let Ok(place) = dunce::canonicalize(folder) else {
            return false;
        };
        self.places.iter().any(|claimed| same_place(claimed, &place))
    }
}

/// Whether `a` and `b` name the same place, as this platform compares names:
/// without regard to case on Windows.
fn same_place(a: &Path, b: &Path) -> bool {
    let parts = |path: &Path| -> Vec<String> {
        path.components()
            .map(|part| part.as_os_str().to_string_lossy().into_owned())
            .map(|part| if cfg!(windows) { part.to_lowercase() } else { part })
            .collect()
    };
    parts(a) == parts(b)
}

/// Whether `skill`'s row names one of `paths` as its folder, however each
/// is spelled.
fn names_its_folder(skill: &SkillRecord, paths: &[&Path]) -> bool {
    let own = dunce::simplified(Path::new(&skill.central_path));
    paths.iter().any(|path| same_place(dunce::simplified(path), own))
}

/// Which paths under the old location a repoint rewrites.
#[derive(Clone, Copy)]
enum Rebase<'a> {
    /// The whole library moved: every one.
    Everything,
    /// Some of the old library moved in: only what the adoption moved, and
    /// only once it is here. Whatever else is at the same path here may be
    /// another skill's (sm-2eo.7 R6). A path that has not moved in (another
    /// skill already where it would go) is kept, and counts as a failure
    /// until it does (sm-2eo.7 R9).
    WhatMoved(&'a central_repo::LegacyRepoint),
}

impl Rebase<'_> {
    /// Whether `rel`, a path under the old location, moved to `moved`, the
    /// same path under the new one.
    fn has_moved(&self, rel: &Path, moved: &Path) -> bool {
        match self {
            Rebase::Everything => true,
            Rebase::WhatMoved(repoint) => repoint.moved_in(rel) && central_repo::is_taken(moved),
        }
    }

    /// Whether what is at `moved` still holds what was at `rel` when it
    /// moved in, as what was kept of it then says, or else as the content
    /// hash of the skill naming it does: a folder put in its place is
    /// another's (sm-2eo.7 R9). An error when it cannot be read.
    fn holds_what_moved(&self, rel: &Path, moved: &Path, hash: Option<&str>) -> Result<bool> {
        let Rebase::WhatMoved(repoint) = self else {
            return Ok(true);
        };
        if repoint.holds_what_moved(rel, moved)? {
            return Ok(true);
        }
        let hash = hash.filter(|hash| !hash.is_empty());
        Ok(hash.is_some_and(|hash| {
            content_hash::hash_directory(moved).is_ok_and(|actual| actual == hash)
        }))
    }
}

/// After the library moved, point what still names the old location at the new
/// one: DB paths, and the symlinks deployed into agent and project skills
/// directories. Project deployments have no target records and startup sync
/// only covers the active preset, so neither heals on its own. Only links that
/// resolve into the old library are touched — never anything else in there.
/// A link in an agent's global skills directory is remade the way a deployment
/// to that agent is: where only a junction could be made and an agent reading
/// it skips junctions, it becomes a copy, and its rows say so. A directory
/// entry reached through several spellings (an aliased parent) is one link,
/// read by the agents of all of them. Returns how many links could not be
/// inspected or repointed.
fn repoint_after_move(store: &SkillStore, from: &Path, to: &Path) -> Result<usize> {
    repoint_paths(store, from, to, Rebase::Everything)
}

/// [`repoint_after_move`], rewriting what `rebase` says. Rows that could not
/// be read, and paths still waiting to move in, count as failures too.
fn repoint_paths(store: &SkillStore, from: &Path, to: &Path, rebase: Rebase<'_>) -> Result<usize> {
    let mut failures = rebase_recorded_paths(store, from, to, rebase)?;

    // A link that became a copy last time, whose rows could not be updated,
    // is a copy now and not a link to repoint: its rows are brought to what is
    // there, or the marker stays so the next launch tries again.
    if let Err(err) = scenario_service::reconcile_stored_copies(store) {
        failures += 1;
        central_repo::record_startup_error(format!("central repo: {err}"));
    }

    // Recorded deployments by exact path (nested ones included), then every
    // entry of the agent and project skills roots, which also covers project
    // deployments — those have no records. Each link keeps the agents that
    // read it: those of its rows, and those whose global skills directory
    // holds it, by directory entry. A project link has none, and keeps the
    // junction fallback.
    let targets = store.get_all_targets()?;
    let mut memo = HashMap::new();
    let mut links: Vec<PathBuf> = targets
        .iter()
        .filter(|target| target.mode == "symlink")
        .map(|target| PathBuf::from(&target.target_path))
        .collect();
    let mut readers: HashMap<PathBuf, BTreeSet<String>> = HashMap::new();
    // The skills each recorded link deploys: one alone proves, by its content
    // hash, what is where the link would go, as it does for its row
    // (sm-2eo.7 R10).
    let mut deploys: HashMap<PathBuf, BTreeSet<&str>> = HashMap::new();
    for target in &targets {
        let key = scenario_service::ownership_key(Path::new(&target.target_path), &mut memo);
        if target.mode == "symlink" {
            deploys.entry(key.clone()).or_default().insert(&target.skill_id);
        }
        readers.entry(key).or_default().insert(target.tool.clone());
    }
    let adapters = tool_adapters::all_tool_adapters(store);
    let mut roots: Vec<(PathBuf, Option<&str>)> = adapters
        .iter()
        .map(|adapter| (adapter.skills_dir(), Some(adapter.key.as_str())))
        .collect();
    for project in store.get_all_projects()? {
        if project.workspace_type == "linked" {
            roots.push((PathBuf::from(&project.path), None));
            roots.extend(
                project
                    .disabled_path
                    .map(|path| (PathBuf::from(path), None)),
            );
            continue;
        }
        for adapter in &adapters {
            let dir = adapter.project_relative_skills_dir();
            if !dir.is_empty() {
                roots.push((Path::new(&project.path).join(dir), None));
                roots.push((
                    Path::new(&project.path).join(format!("{dir}-disabled")),
                    None,
                ));
            }
        }
    }
    // Skills can sit in category subdirectories (Hermes, and the project
    // scanner recurses too), so walk a few levels without following links.
    for (root, reader) in roots {
        match root.try_exists() {
            Ok(true) => {}
            Ok(false) => continue,
            Err(err) => {
                failures += 1;
                central_repo::record_startup_error(format!(
                    "central repo: cannot check {} to repoint links ({err})",
                    root.display()
                ));
                continue;
            }
        }
        for entry in walkdir::WalkDir::new(&root).min_depth(1).max_depth(4) {
            match entry {
                Ok(entry) if entry.path_is_symlink() => {
                    let link = entry.into_path();
                    if let Some(reader) = reader {
                        readers
                            .entry(scenario_service::ownership_key(&link, &mut memo))
                            .or_default()
                            .insert(reader.to_string());
                    }
                    links.push(link);
                }
                Ok(_) => {}
                Err(err) => {
                    failures += 1;
                    central_repo::record_startup_error(format!(
                        "central repo: cannot scan {} to repoint links ({err})",
                        root.display()
                    ));
                }
            }
        }
    }
    // One write per directory entry. Repointed spelling by spelling, the
    // first would serve only its own readers (a junction the others' agents
    // skip) and the rest would find it already repointed.
    links.sort();
    let mut seen = HashSet::new();
    links.retain(|link| seen.insert(scenario_service::ownership_key(link, &mut memo)));

    for link in links {
        let pointee = match std::fs::symlink_metadata(&link) {
            Ok(meta) if meta.file_type().is_symlink() => std::fs::read_link(&link),
            Ok(_) => continue,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => Err(err),
        };
        let key = scenario_service::ownership_key(&link, &mut memo);
        let deployed = match deploys.get(&key).map(|ids| ids.iter().collect::<Vec<_>>()) {
            Some(ids) if ids.len() == 1 => store.get_skill_by_id(ids[0]).ok().flatten(),
            _ => None,
        };
        let moved = pointee.map_err(anyhow::Error::from).and_then(|pointee| {
            let Some(rel) = central_repo::relative_below_old(&pointee, from, to) else {
                return Ok(LinkMove::Elsewhere);
            };
            let moved = to.join(&rel);
            // The deployed skill's content hash proves only its own folder:
            // a link pointed by hand at another proves nothing of it
            // (sm-2eo.7 AGY R11-6).
            let deployed_hash = deployed
                .as_ref()
                .filter(|skill| names_its_folder(skill, &[&pointee, &moved]))
                .and_then(|skill| skill.content_hash.clone());
            if !rebase.has_moved(&rel, &moved) {
                return Ok(match central_repo::is_taken(&pointee) {
                    true => LinkMove::Waiting,
                    false => LinkMove::Elsewhere,
                });
            }
            if !moved.try_exists()? {
                return Ok(LinkMove::Elsewhere);
            }
            Ok(match rebase.holds_what_moved(&rel, &moved, deployed_hash.as_deref())? {
                true => LinkMove::To(moved),
                false => LinkMove::Waiting,
            })
        });
        let moved = match moved {
            Ok(LinkMove::To(moved)) => moved,
            Ok(LinkMove::Elsewhere) => continue,
            Ok(LinkMove::Waiting) => {
                failures += 1;
                continue;
            }
            Err(err) => {
                failures += 1;
                central_repo::record_startup_error(format!(
                    "central repo: cannot inspect {} to repoint it ({err:#})",
                    link.display()
                ));
                continue;
            }
        };
        let link_readers = readers.get(&key).into_iter().flatten().map(String::as_str);
        match sync_engine::deploy_skill_with_fallback(
            &moved,
            &link,
            sync_engine::SyncMode::Symlink,
            sync_engine::ReplacePolicy::Recorded { mode: "symlink" },
            sync_engine::link_fallback_for_tools(link_readers),
        ) {
            Ok(deployed) if deployed.mode == sync_engine::SyncMode::Symlink => {}
            Ok(deployed) => {
                if let Some(written_digest) = &deployed.written_digest {
                    journal_repointed_copy(store, &targets, &key, &link, written_digest, &mut memo);
                }
                failures += record_repointed_copy(store, &targets, &key, &mut memo);
            }
            Err(err) => {
                failures += 1;
                central_repo::record_startup_error(format!(
                    "central repo: cannot repoint {} to {} ({err:#})",
                    link.display(),
                    moved.display()
                ));
            }
        }
    }
    Ok(failures)
}

/// Where a deployed link that resolves under the old location goes.
enum LinkMove {
    /// Somewhere else, or nothing is where it would go: left as it is.
    Elsewhere,
    /// Still in the old library, or what is where it would go is not what
    /// moved there: see [`Rebase::WhatMoved`].
    Waiting,
    To(PathBuf),
}

/// Point the paths the database records under `from` at `to`, as `rebase`
/// says, and count what is left to do: a row that cannot be read (its paths
/// are rewritten once it can be), and each path still under `from`, however
/// it is spelled, that has not moved in or no longer holds what did.
fn rebase_recorded_paths(
    store: &SkillStore,
    from: &Path,
    to: &Path,
    rebase: Rebase<'_>,
) -> Result<usize> {
    let (skills, mut unfinished) = match store.get_all_skills_strict() {
        Ok(skills) => (skills, 0),
        Err(err) => {
            central_repo::record_startup_error(format!(
                "central repo: a skill row cannot be read ({err:#}); paths in it that name {} \
                 are rewritten once it can be",
                from.display()
            ));
            (store.get_all_skills()?, 1)
        }
    };
    for mut skill in skills {
        let (name, hash) = (skill.name.clone(), skill.content_hash.clone());
        let mut changed = false;
        let paths = std::iter::once(&mut skill.central_path)
            .chain(skill.source_ref.iter_mut())
            .chain(skill.source_ref_resolved.iter_mut());
        for path in paths {
            let Some(rel) = central_repo::relative_below_old(Path::new(path.as_str()), from, to)
            else {
                continue;
            };
            let moved = to.join(&rel);
            if !rebase.has_moved(&rel, &moved) {
                unfinished += 1;
                continue;
            }
            let refused = match rebase.holds_what_moved(&rel, &moved, hash.as_deref()) {
                Ok(true) => None,
                Ok(false) => Some(format!(
                    "{} is not what moved there from {path}",
                    moved.display()
                )),
                Err(err) => Some(format!("cannot read {} ({err:#})", moved.display())),
            };
            if let Some(refused) = refused {
                central_repo::record_startup_error(format!(
                    "central repo: the skill {name} keeps naming {path}: {refused}"
                ));
                unfinished += 1;
                continue;
            }
            *path = moved.to_string_lossy().to_string();
            changed = true;
        }
        if changed {
            store.upsert_skill(&skill)?;
        }
    }
    Ok(unfinished)
}

/// Journal a repointed link that became a copy at `link`, for the rows naming
/// its directory entry `key` that do not say `copy` yet, before
/// [`record_repointed_copy`] brings them to it ([`copy_journal`]): a row it
/// cannot update is recognized by the next pass from what was written there,
/// even once the library has changed.
fn journal_repointed_copy(
    store: &SkillStore,
    targets: &[SkillTargetRecord],
    key: &Path,
    link: &Path,
    written_digest: &str,
    memo: &mut HashMap<PathBuf, PathBuf>,
) {
    let mut pending: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for target in targets.iter().filter(|target| {
        target.mode != sync_engine::SyncMode::Copy.as_str()
            && scenario_service::ownership_key(Path::new(&target.target_path), memo) == key
    }) {
        pending
            .entry(target.skill_id.as_str())
            .or_default()
            .push(target.tool.clone());
    }
    for (skill_id, tools) in pending {
        let content_hash = store
            .get_skill_by_id(skill_id)
            .ok()
            .flatten()
            .and_then(|skill| skill.content_hash);
        copy_journal::record_written_copy(
            store,
            copy_journal::WrittenCopy {
                skill_id,
                key: key.to_path_buf(),
                target: link,
                written_digest,
                source_hash: content_hash.as_deref(),
                pending_rows: tools,
                owed_reports: Vec::new(),
            },
        );
    }
}

/// A repointed link that became a copy: the rows naming its directory entry,
/// `key`, say `copy` from now on, with the content hash it was copied at, or
/// the next sync would take the copy for someone else's directory. Returns how
/// many rows could not be updated.
fn record_repointed_copy(
    store: &SkillStore,
    targets: &[SkillTargetRecord],
    key: &Path,
    memo: &mut HashMap<PathBuf, PathBuf>,
) -> usize {
    let mut failures = 0;
    for target in targets
        .iter()
        .filter(|target| scenario_service::ownership_key(Path::new(&target.target_path), memo) == key)
    {
        let content_hash = store
            .get_skill_by_id(&target.skill_id)
            .ok()
            .flatten()
            .and_then(|skill| skill.content_hash);
        let row = SkillTargetRecord {
            mode: sync_engine::SyncMode::Copy.as_str().to_string(),
            source_hash: content_hash,
            synced_at: Some(chrono::Utc::now().timestamp_millis()),
            ..target.clone()
        };
        if let Err(err) = store.insert_target(&row) {
            failures += 1;
            central_repo::record_startup_error(format!(
                "central repo: {} is now a copy, but its record could not be updated ({err})",
                target.target_path
            ));
        }
    }
    failures
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::core::skill_store::ProjectRecord;
    use crate::core::skill_store::{SkillRecord, SkillTargetRecord};


    fn skill_at(id: &str, central_path: &Path) -> SkillRecord {
        SkillRecord {
            id: id.into(),
            name: id.into(),
            description: None,
            source_type: "local".into(),
            source_ref: None,
            source_ref_resolved: None,
            source_subpath: None,
            source_branch: None,
            source_revision: None,
            remote_revision: None,
            central_path: central_path.to_string_lossy().into(),
            content_hash: None,
            enabled: true,
            created_at: 0,
            updated_at: 0,
            status: "ok".into(),
            update_status: "unknown".into(),
            last_checked_at: None,
            last_check_error: None,
        }
    }

    #[test]
    fn external_path_migration_updates_only_verified_local_self_sources() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("library");
        std::fs::create_dir(&root).unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let store = SkillStore::new(&fixture.path().join("test.db")).unwrap();
        let cases = [
            ("library/a", "local", Some("library/a"), true),
            ("library/b", "import", Some("library/b"), true),
            ("library/c", "local", Some("original/c"), false),
            ("library/d", "git", Some("library/d"), false),
            ("library/e", "import", None, false),
            ("foreign/f", "import", Some("foreign/f"), false),
        ];
        for (path, kind, source, _) in cases {
            let mut skill = skill_at(path, Path::new(path));
            skill.source_type = kind.into();
            skill.source_ref = source.map(str::to_owned);
            store.insert_skill(&skill).unwrap();
        }

        for _ in 0..2 {
            store.resolve_external_record_paths(&root, &root).unwrap();
            for (path, _, source, self_source) in cases {
                let row = store.get_skill_by_id(path).unwrap().unwrap();
                let destination = match path.strip_prefix("library/") {
                    Some(leaf) => root.join(leaf),
                    None => PathBuf::from(path),
                };
                assert_eq!(Path::new(&row.central_path), destination);
                let expected = if self_source {
                    Some(row.central_path.as_str())
                } else {
                    source
                };
                assert_eq!(row.source_ref.as_deref(), expected, "{path}");
            }
        }
    }

    /// Central repo with one skill dir and metadata whose skills/ is empty (#421).
    fn library_with_empty_metadata() -> (
        std::sync::MutexGuard<'static, ()>,
        tempfile::TempDir,
        SkillStore,
        PathBuf,
    ) {
        let lock = central_repo::test_base_dir_lock();
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("repo");
        central_repo::set_test_base_dir_override(Some(base.clone()));
        let skill_dir = central_repo::skills_dir().join("s");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(skill_dir.join("SKILL.md"), "---\nname: s\n---\n").unwrap();
        std::fs::create_dir_all(sync_metadata::metadata_dir().join("skills")).unwrap();
        std::fs::write(sync_metadata::metadata_dir().join("schema.json"), "{}").unwrap();
        let store = SkillStore::new(&base.join("test.db")).unwrap();
        (lock, tmp, store, skill_dir)
    }

    #[test]
    fn empty_metadata_is_rebuilt_from_an_intact_database() {
        let (_lock, _tmp, store, skill_dir) = library_with_empty_metadata();
        store.insert_skill(&skill_at("s", &skill_dir)).unwrap();

        reindex_or_rebuild_metadata(&store).unwrap();

        assert!(store.get_skill_by_id("s").unwrap().is_some());
        let written = std::fs::read_dir(sync_metadata::metadata_dir().join("skills"))
            .unwrap()
            .count();
        assert_eq!(written, 1, "metadata rebuilt from the database");
        central_repo::set_test_base_dir_override(None);
    }

    #[test]
    fn empty_metadata_still_refuses_when_the_database_is_empty_or_stale() {
        let (_lock, tmp, store, _skill_dir) = library_with_empty_metadata();
        let err = reindex_or_rebuild_metadata(&store).unwrap_err();
        assert!(err.is::<sync_metadata::EmptySkillMetadata>());

        store
            .insert_skill(&skill_at("gone", &tmp.path().join("missing")))
            .unwrap();
        assert!(reindex_or_rebuild_metadata(&store).is_err());
        central_repo::set_test_base_dir_override(None);
    }

    #[test]
    fn empty_metadata_still_refuses_when_the_database_misses_a_skill_dir() {
        let (_lock, _tmp, store, skill_dir) = library_with_empty_metadata();
        store.insert_skill(&skill_at("s", &skill_dir)).unwrap();
        let unrecorded = central_repo::skills_dir().join("cat/b");
        std::fs::create_dir_all(&unrecorded).unwrap();
        std::fs::write(unrecorded.join("SKILL.md"), "---\nname: b\n---\n").unwrap();

        let err = reindex_or_rebuild_metadata(&store).unwrap_err();
        assert!(err.is::<sync_metadata::EmptySkillMetadata>());
        assert!(store.get_skill_by_id("s").unwrap().is_some());
        central_repo::set_test_base_dir_override(None);
    }

    #[test]
    #[cfg(unix)]
    fn repoint_after_move_rewrites_db_paths_and_only_links_into_the_old_library() {
        let tmp = tempfile::tempdir().unwrap();
        let from = tmp.path().join("old");
        let to = tmp.path().join("new");
        std::fs::create_dir_all(to.join("skills/s")).unwrap();
        std::fs::create_dir_all(to.join("skills/cat/nested")).unwrap();
        let elsewhere = tmp.path().join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();

        let store = SkillStore::new(&tmp.path().join("test.db")).unwrap();
        store
            .insert_skill(&SkillRecord {
                id: "s".into(),
                name: "s".into(),
                description: None,
                source_type: "local".into(),
                source_ref: Some(from.join("skills/s").to_string_lossy().into()),
                source_ref_resolved: None,
                source_subpath: None,
                source_branch: None,
                source_revision: None,
                remote_revision: None,
                central_path: from.join("skills/s").to_string_lossy().into(),
                content_hash: None,
                enabled: true,
                created_at: 0,
                updated_at: 0,
                status: "ok".into(),
                update_status: "unknown".into(),
                last_checked_at: None,
                last_check_error: None,
            })
            .unwrap();

        // A project deployment: no target record, so only this pass can fix it.
        let project_root = tmp.path().join("project-skills");
        std::fs::create_dir_all(&project_root).unwrap();
        std::os::unix::fs::symlink(from.join("skills/s"), project_root.join("s")).unwrap();
        std::os::unix::fs::symlink(&elsewhere, project_root.join("foreign")).unwrap();
        // Nested and unrecorded: a category dir inside the project root.
        std::fs::create_dir_all(project_root.join("cat")).unwrap();
        std::os::unix::fs::symlink(from.join("skills/cat/nested"), project_root.join("cat/nested"))
            .unwrap();
        store
            .insert_project(&ProjectRecord {
                id: "p".into(),
                name: "p".into(),
                path: project_root.to_string_lossy().into(),
                workspace_type: "linked".into(),
                linked_agent_key: Some("claude_code".into()),
                linked_agent_name: None,
                disabled_path: None,
                sort_order: 0,
                created_at: 0,
                updated_at: 0,
            })
            .unwrap();

        // A nested recorded deployment (Hermes-style category dir), outside
        // any scanned root and not in the active preset.
        let nested = tmp.path().join("agent/cat/nested");
        std::fs::create_dir_all(nested.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(from.join("skills/cat/nested"), &nested).unwrap();
        store
            .insert_target(&SkillTargetRecord {
                id: "t".into(),
                skill_id: "s".into(),
                tool: "hermes".into(),
                target_path: nested.to_string_lossy().into(),
                mode: "symlink".into(),
                status: "ok".into(),
                synced_at: None,
                last_error: None,
                source_hash: None,
            })
            .unwrap();

        assert_eq!(repoint_after_move(&store, &from, &to).unwrap(), 0);
        assert_eq!(
            std::fs::read_link(&nested).unwrap(),
            to.join("skills/cat/nested")
        );

        assert_eq!(
            std::fs::read_link(project_root.join("s")).unwrap(),
            to.join("skills/s")
        );
        assert_eq!(
            std::fs::read_link(project_root.join("cat/nested")).unwrap(),
            to.join("skills/cat/nested")
        );
        assert_eq!(
            std::fs::read_link(project_root.join("foreign")).unwrap(),
            elsewhere,
            "a link that does not point into the old library is not ours to touch"
        );
        let skill = store.get_all_skills().unwrap().remove(0);
        assert_eq!(skill.central_path, to.join("skills/s").to_string_lossy());
        assert_eq!(
            skill.source_ref.as_deref(),
            Some(to.join("skills/s").to_string_lossy().as_ref())
        );
    }

    /// sm-1pg.2: the conversion at app start, on a scratch library whose agents
    /// deploy under its own temporary directory, never the machine's.
    mod startup_conversion {
        use super::*;
        use crate::core::audit_log::AuditEntry;
        use std::fs;

        struct Library {
            _lock: std::sync::MutexGuard<'static, ()>,
            tmp: tempfile::TempDir,
            store: SkillStore,
        }

        impl Drop for Library {
            fn drop(&mut self) {
                central_repo::set_test_base_dir_override(None);
            }
        }

        /// `agents` count as installed, each deploying to `<tmp>/agents/<key>`.
        fn library(agents: &[&str]) -> Library {
            library_with_dirs(agents, |agent| agent.to_string())
        }

        /// `agents` count as installed, all deploying to `<tmp>/agents/shared`.
        fn library_sharing_one_dir(agents: &[&str]) -> Library {
            library_with_dirs(agents, |_| "shared".to_string())
        }

        fn library_with_dirs(agents: &[&str], dir_name: impl Fn(&str) -> String) -> Library {
            let lock = central_repo::test_base_dir_lock();
            let tmp = tempfile::tempdir().unwrap();
            central_repo::set_test_base_dir_override(Some(tmp.path().join("base")));
            fs::create_dir_all(central_repo::skills_dir()).unwrap();
            let store = SkillStore::new(&tmp.path().join("test.db")).unwrap();
            let paths: serde_json::Map<String, serde_json::Value> = agents
                .iter()
                .map(|agent| {
                    let dir = tmp.path().join("agents").join(dir_name(agent));
                    (agent.to_string(), dir.to_string_lossy().into())
                })
                .collect();
            store
                .set_setting("custom_tool_paths", &serde_json::Value::Object(paths).to_string())
                .unwrap();
            Library { _lock: lock, tmp, store }
        }

        impl Library {
            fn add_skill(&self, name: &str) -> PathBuf {
                let dir = central_repo::skills_dir().join(name);
                fs::create_dir_all(&dir).unwrap();
                fs::write(dir.join("SKILL.md"), format!("---\nname: {name}\n---\n")).unwrap();
                self.store.insert_skill(&skill_at(name, &dir)).unwrap();
                dir
            }

            /// Deploy a new skill `name` to `agents` the way the app does.
            fn deploy(&self, name: &str, agents: &[&str]) {
                self.add_skill(name);
                let agents: Vec<String> = agents.iter().map(|agent| agent.to_string()).collect();
                scenario_service::apply_skills_to_tools(
                    &self.store,
                    &[name.to_string()],
                    &agents,
                    scenario_service::BatchApplyMode::Add,
                )
                .unwrap();
            }

            /// What an earlier version left on Windows without Developer Mode:
            /// a junction for each agent, recorded as a symlink.
            #[cfg(windows)]
            fn deploy_as_junctions(&self, name: &str, agents: &[&str]) {
                let source = self.add_skill(name);
                for agent in agents {
                    let target = self.target(name, agent);
                    if fs::symlink_metadata(&target).is_err() {
                        fs::create_dir_all(target.parent().unwrap()).unwrap();
                        junction::create(&source, &target).unwrap();
                    }
                    self.record_link(name, agent);
                }
            }

            /// A junction into a library location that is gone, recorded as a
            /// symlink: what a moved library leaves before its links are fixed.
            #[cfg(windows)]
            fn deploy_as_dangling_junction(&self, name: &str, agent: &str) {
                self.add_skill(name);
                let gone = self.tmp.path().join("old-library").join(name);
                fs::create_dir_all(&gone).unwrap();
                let target = self.target(name, agent);
                fs::create_dir_all(target.parent().unwrap()).unwrap();
                junction::create(&gone, &target).unwrap();
                fs::remove_dir(&gone).unwrap();
                assert!(!target.exists(), "the junction resolves to nothing");
                self.record_link(name, agent);
            }

            /// Make the database refuse every row write for `agent` while the
            /// guard lives, as a full disk or a lost lock would.
            fn refuse_row_writes(&self, agent: &str) -> RefusedRowWrites {
                let conn = rusqlite::Connection::open(self.tmp.path().join("test.db")).unwrap();
                conn.execute_batch(&format!(
                    "CREATE TRIGGER refuse_row_writes BEFORE INSERT ON skill_targets \
                     WHEN NEW.tool = '{agent}' \
                     BEGIN SELECT RAISE(ABORT, 'row write refused for the test'); END;"
                ))
                .unwrap();
                RefusedRowWrites(conn)
            }

            /// Make the database refuse the first row write of `skill` for
            /// `agent` while the guard lives, as a write lost once to a busy
            /// lock would; the writes after it go through.
            fn refuse_first_row_write(&self, skill: &str, agent: &str) -> RefusedRowWrites {
                let conn = rusqlite::Connection::open(self.tmp.path().join("test.db")).unwrap();
                conn.execute_batch(&format!(
                    "CREATE TABLE refused_row_write (refused INTEGER); \
                     CREATE TRIGGER refuse_row_writes BEFORE INSERT ON skill_targets \
                     WHEN NEW.skill_id = '{skill}' AND NEW.tool = '{agent}' \
                     AND NOT EXISTS (SELECT 1 FROM refused_row_write) \
                     BEGIN INSERT INTO refused_row_write VALUES (1); \
                     SELECT RAISE(FAIL, 'row write refused once for the test'); END;"
                ))
                .unwrap();
                RefusedRowWrites(conn)
            }

            /// Make the database refuse every audit row while the guard lives.
            fn refuse_audit_writes(&self) -> RefusedRowWrites {
                let conn = rusqlite::Connection::open(self.tmp.path().join("test.db")).unwrap();
                conn.execute_batch(
                    "CREATE TRIGGER refuse_row_writes BEFORE INSERT ON audit_log \
                     BEGIN SELECT RAISE(ABORT, 'audit write refused for the test'); END;",
                )
                .unwrap();
                RefusedRowWrites(conn)
            }

            /// The agent of each conversion audit row, sorted.
            fn audited_agents(&self) -> Vec<Option<String>> {
                let mut agents: Vec<Option<String>> = self
                    .conversion_audits()
                    .into_iter()
                    .map(|audit| audit.tool)
                    .collect();
                agents.sort();
                agents
            }

            fn set_content_hash(&self, name: &str, hash: &str) {
                let mut skill = self.store.get_skill_by_id(name).unwrap().unwrap();
                skill.content_hash = Some(hash.to_string());
                self.store.upsert_skill(&skill).unwrap();
            }

            /// The owner edits `name` in the library: new content, new hash.
            fn edit_skill(&self, name: &str, hash: &str) {
                let dir = central_repo::skills_dir().join(name);
                fs::write(
                    dir.join("SKILL.md"),
                    format!("---\nname: {name}\n---\n{hash}\n"),
                )
                .unwrap();
                self.set_content_hash(name, hash);
            }

            fn library_skill_md(&self, name: &str) -> String {
                fs::read_to_string(central_repo::skills_dir().join(name).join("SKILL.md")).unwrap()
            }

            fn deployed_skill_md(&self, name: &str, agent: &str) -> String {
                fs::read_to_string(self.target(name, agent).join("SKILL.md")).unwrap()
            }

            fn journal_file(&self) -> PathBuf {
                self.tmp.path().join(copy_journal::FILE_NAME)
            }

            fn record_link(&self, name: &str, agent: &str) {
                self.store
                    .insert_target(&SkillTargetRecord {
                        id: format!("{name}-{agent}"),
                        skill_id: name.to_string(),
                        tool: agent.to_string(),
                        target_path: self.target(name, agent).to_string_lossy().to_string(),
                        mode: "symlink".to_string(),
                        status: "ok".to_string(),
                        synced_at: Some(1),
                        last_error: None,
                        source_hash: None,
                    })
                    .unwrap();
            }

            /// Deploy skills already in the library again, the way the app does.
            fn redeploy(&self, name: &str, agents: &[&str]) {
                let agents: Vec<String> = agents.iter().map(|agent| agent.to_string()).collect();
                scenario_service::apply_skills_to_tools(
                    &self.store,
                    &[name.to_string()],
                    &agents,
                    scenario_service::BatchApplyMode::Add,
                )
                .unwrap();
            }

            fn target(&self, name: &str, agent: &str) -> PathBuf {
                self.agent_dir(agent).join(name)
            }

            fn agent_dir(&self, agent: &str) -> PathBuf {
                let paths: serde_json::Value = serde_json::from_str(
                    &self
                        .store
                        .get_setting("custom_tool_paths")
                        .unwrap()
                        .unwrap(),
                )
                .unwrap();
                PathBuf::from(paths[agent].as_str().unwrap())
            }

            fn recorded_mode(&self, name: &str, agent: &str) -> String {
                self.store
                    .get_all_targets()
                    .unwrap()
                    .into_iter()
                    .find(|target| target.skill_id == name && target.tool == agent)
                    .map(|target| target.mode)
                    .unwrap_or_else(|| panic!("{name} is not deployed to {agent}"))
            }

            fn is_link(&self, name: &str, agent: &str) -> bool {
                fs::symlink_metadata(self.target(name, agent))
                    .unwrap()
                    .file_type()
                    .is_symlink()
            }

            fn conversion_audits(&self) -> Vec<AuditEntry> {
                self.store
                    .list_audit(None)
                    .unwrap()
                    .into_iter()
                    .filter(|entry| entry.action == "convert_sync_mode")
                    .collect()
            }
        }

        struct RefusedRowWrites(rusqlite::Connection);

        impl Drop for RefusedRowWrites {
            fn drop(&mut self) {
                let _ = self.0.execute_batch(
                    "DROP TRIGGER IF EXISTS refuse_row_writes; \
                     DROP TABLE IF EXISTS refused_row_write;",
                );
            }
        }

        /// Keeps the agents' default folders out of the machine's home while
        /// a test walks them.
        struct ScratchHome;

        impl ScratchHome {
            fn under(lib: &Library) -> Self {
                central_repo::set_test_home_dir_override(Some(lib.tmp.path().join("home")));
                ScratchHome
            }
        }

        impl Drop for ScratchHome {
            fn drop(&mut self) {
                central_repo::set_test_home_dir_override(None);
            }
        }

        #[cfg(windows)]
        fn is_junction(path: &Path) -> bool {
            sync_engine::entry_kind(path).unwrap() == sync_engine::EntryKind::Junction
        }

        fn per_agent(conversion: &scenario_service::StartupConversion) -> Vec<(&str, &str, usize)> {
            conversion
                .agents
                .iter()
                .map(|agent| (agent.agent.as_str(), agent.display_name.as_str(), agent.count))
                .collect()
        }

        #[test]
        fn a_startup_conversion_is_announced_and_audited_once() {
            let lib = library(&["claude_code", "cursor"]);
            lib.deploy("alpha", &["claude_code", "cursor"]);
            lib.deploy("beta", &["claude_code"]);
            assert_eq!(lib.recorded_mode("alpha", "cursor"), "symlink");
            assert_eq!(
                convert_deployments_at_startup(&lib.store),
                None,
                "every deployment matches its mode"
            );
            assert!(lib.conversion_audits().is_empty());

            lib.store.set_setting("sync_mode", "copy").unwrap();
            let conversion = convert_deployments_at_startup(&lib.store).expect("a notice");
            assert_eq!(conversion.converted, 3);
            assert_eq!(
                per_agent(&conversion),
                [("claude_code", "Claude Code", 2), ("cursor", "Cursor", 1)]
            );
            let audits = lib.conversion_audits();
            assert_eq!(audits.len(), 1);
            assert!(audits[0].success);
            assert_eq!(audits[0].tool, None, "more than one agent");
            assert_eq!(
                audits[0].detail.as_deref(),
                Some("startup: converted 3 deployment(s) to their sync mode: claude_code (2), cursor (1)")
            );
            for (name, agent) in [("alpha", "claude_code"), ("alpha", "cursor"), ("beta", "claude_code")] {
                assert!(!lib.is_link(name, agent), "{name}@{agent} is still a link");
                assert_eq!(lib.recorded_mode(name, agent), "copy");
            }

            assert_eq!(convert_deployments_at_startup(&lib.store), None, "converted once");
            assert_eq!(lib.conversion_audits().len(), 1);
        }

        /// Where a true symlink can be made, Antigravity follows the Sync Mode
        /// setting, and its symlink is never converted at startup, not even
        /// once symlinks can no longer be made.
        #[cfg(windows)]
        #[test]
        fn an_antigravity_true_symlink_follows_the_setting_and_stays() {
            let lib = library(&["antigravity"]);
            if !sync_engine::true_dir_symlinks_available(lib.tmp.path()) {
                eprintln!("skipped: this machine cannot make a true directory symlink");
                return;
            }
            lib.deploy("demo", &["antigravity"]);
            let target = lib.target("demo", "antigravity");
            assert!(lib.is_link("demo", "antigravity"));
            assert!(!is_junction(&target));
            assert_eq!(lib.recorded_mode("demo", "antigravity"), "symlink");

            assert_eq!(convert_deployments_at_startup(&lib.store), None);
            let _withheld = sync_engine::withhold_symlink_privilege();
            assert_eq!(convert_deployments_at_startup(&lib.store), None);
            assert!(lib.is_link("demo", "antigravity"));
            assert!(!is_junction(&target));
            assert!(lib.conversion_audits().is_empty());
        }

        /// Where only a junction can be made, Antigravity gets a copy recorded
        /// as one, another agent keeps its junction, and startup converts
        /// neither.
        #[cfg(windows)]
        #[test]
        fn without_symlinks_antigravity_is_deployed_as_a_copy() {
            let lib = library(&["antigravity", "claude_code"]);
            let _withheld = sync_engine::withhold_symlink_privilege();
            lib.deploy("demo", &["antigravity", "claude_code"]);

            assert!(!lib.is_link("demo", "antigravity"));
            assert!(lib.target("demo", "antigravity").join("SKILL.md").is_file());
            assert_eq!(lib.recorded_mode("demo", "antigravity"), "copy");
            assert!(is_junction(&lib.target("demo", "claude_code")));
            assert_eq!(lib.recorded_mode("demo", "claude_code"), "symlink");

            assert_eq!(convert_deployments_at_startup(&lib.store), None);
            assert!(lib.conversion_audits().is_empty());
        }

        /// An Antigravity junction an earlier version left becomes a true
        /// symlink at startup and is announced for Antigravity alone.
        #[cfg(windows)]
        #[test]
        fn an_antigravity_junction_becomes_a_true_symlink_at_startup() {
            let lib = library(&["antigravity", "claude_code"]);
            if !sync_engine::true_dir_symlinks_available(lib.tmp.path()) {
                eprintln!("skipped: this machine cannot make a true directory symlink");
                return;
            }
            lib.deploy_as_junctions("demo", &["antigravity", "claude_code"]);

            let conversion = convert_deployments_at_startup(&lib.store).expect("a notice");
            assert_eq!(conversion.converted, 1);
            assert_eq!(per_agent(&conversion), [("antigravity", "Antigravity", 1)]);
            let audits = lib.conversion_audits();
            assert_eq!(audits.len(), 1);
            assert_eq!(audits[0].tool.as_deref(), Some("antigravity"));

            let target = lib.target("demo", "antigravity");
            assert!(lib.is_link("demo", "antigravity"));
            assert!(!is_junction(&target));
            assert_eq!(lib.recorded_mode("demo", "antigravity"), "symlink");
            assert!(
                is_junction(&lib.target("demo", "claude_code")),
                "Claude Code reads junctions: kept"
            );
            assert_eq!(convert_deployments_at_startup(&lib.store), None);
        }

        /// Without symlinks, the same junction becomes a copy recorded as one.
        #[cfg(windows)]
        #[test]
        fn an_antigravity_junction_becomes_a_copy_at_startup_without_symlinks() {
            let lib = library(&["antigravity", "claude_code"]);
            let _withheld = sync_engine::withhold_symlink_privilege();
            lib.deploy_as_junctions("demo", &["antigravity", "claude_code"]);

            let conversion = convert_deployments_at_startup(&lib.store).expect("a notice");
            assert_eq!(per_agent(&conversion), [("antigravity", "Antigravity", 1)]);
            assert_eq!(lib.conversion_audits().len(), 1);

            assert!(!lib.is_link("demo", "antigravity"));
            assert!(lib.target("demo", "antigravity").join("SKILL.md").is_file());
            assert_eq!(lib.recorded_mode("demo", "antigravity"), "copy");
            assert!(is_junction(&lib.target("demo", "claude_code")));
            assert_eq!(convert_deployments_at_startup(&lib.store), None);
        }

        /// Review finding 1: a junction whose target is gone is still a junction
        /// Antigravity skips, so startup converts it; a true symbolic link
        /// beside it is left alone.
        #[cfg(windows)]
        #[test]
        fn a_dangling_antigravity_junction_is_converted_at_startup() {
            let lib = library(&["antigravity"]);
            let has_symlink = sync_engine::true_dir_symlinks_available(lib.tmp.path());
            if has_symlink {
                lib.deploy("kept", &["antigravity"]);
                assert_eq!(
                    sync_engine::entry_kind(&lib.target("kept", "antigravity")).unwrap(),
                    sync_engine::EntryKind::Symlink
                );
            } else {
                eprintln!("skipped the true-symlink half: this machine cannot make one");
            }
            lib.deploy_as_dangling_junction("demo", "antigravity");
            let _withheld = sync_engine::withhold_symlink_privilege();

            let conversion = convert_deployments_at_startup(&lib.store).expect("a notice");
            assert_eq!(per_agent(&conversion), [("antigravity", "Antigravity", 1)]);
            assert_eq!(lib.conversion_audits().len(), 1);
            assert!(!lib.is_link("demo", "antigravity"));
            assert!(lib.target("demo", "antigravity").join("SKILL.md").is_file());
            assert_eq!(lib.recorded_mode("demo", "antigravity"), "copy");
            if has_symlink {
                assert_eq!(
                    sync_engine::entry_kind(&lib.target("kept", "antigravity")).unwrap(),
                    sync_engine::EntryKind::Symlink,
                    "a true symbolic link is never converted"
                );
                assert_eq!(lib.recorded_mode("kept", "antigravity"), "symlink");
            }
            assert_eq!(convert_deployments_at_startup(&lib.store), None);
        }

        /// Review finding 2: a conversion that fails is neither counted, audited
        /// nor announced, and the junction it meant to replace stays.
        #[cfg(windows)]
        #[test]
        fn a_failed_conversion_is_not_announced_and_keeps_the_junction() {
            let lib = library(&["antigravity"]);
            let _withheld = sync_engine::withhold_symlink_privilege();
            lib.deploy_as_junctions("demo", &["antigravity"]);
            let target = lib.target("demo", "antigravity");
            central_repo::take_startup_errors();

            let failing = sync_engine::fail_copies_after(0);
            assert_eq!(convert_deployments_at_startup(&lib.store), None);
            drop(failing);

            assert!(lib.conversion_audits().is_empty());
            assert!(is_junction(&target), "the junction is still there");
            assert!(target.join("SKILL.md").is_file(), "and still resolves");
            assert_eq!(lib.recorded_mode("demo", "antigravity"), "symlink");
            let errors = central_repo::take_startup_errors();
            assert!(
                errors
                    .iter()
                    .any(|error| error.contains("demo@antigravity")),
                "the failure is reported: {errors:?}"
            );

            let conversion = convert_deployments_at_startup(&lib.store).expect("retried");
            assert_eq!(per_agent(&conversion), [("antigravity", "Antigravity", 1)]);
            assert_eq!(lib.recorded_mode("demo", "antigravity"), "copy");
        }

        /// Review finding 4: one directory read by Antigravity and another
        /// agent gets one deployment that serves both, recorded the same way on
        /// both rows, whichever agent comes first.
        #[cfg(windows)]
        #[test]
        fn a_directory_shared_with_antigravity_is_one_copy_in_either_order() {
            for agents in [
                ["antigravity", "claude_code"],
                ["claude_code", "antigravity"],
            ] {
                let lib = library_sharing_one_dir(&agents);
                let _withheld = sync_engine::withhold_symlink_privilege();
                lib.deploy("demo", &agents);
                let shared = lib.target("demo", "antigravity");
                assert_eq!(shared, lib.target("demo", "claude_code"));
                assert!(!lib.is_link("demo", "antigravity"), "{agents:?}: a copy");
                assert!(shared.join("SKILL.md").is_file());
                for agent in agents {
                    assert_eq!(
                        lib.recorded_mode("demo", agent),
                        "copy",
                        "{agents:?}: {agent}"
                    );
                }

                // Each agent alone, in turn: neither brings the junction back.
                for agent in agents {
                    lib.redeploy("demo", &[agent]);
                    assert!(
                        !lib.is_link("demo", agent),
                        "{agents:?}: still a copy after {agent}"
                    );
                }
                for agent in agents {
                    assert_eq!(lib.recorded_mode("demo", agent), "copy");
                }
                assert_eq!(convert_deployments_at_startup(&lib.store), None);
            }
        }

        /// Review finding 4, through the startup sync and preset apply path:
        /// desired targets in either order write the shared directory once.
        #[cfg(windows)]
        #[test]
        fn desired_targets_sharing_a_directory_with_antigravity_write_one_copy() {
            for agents in [
                ["antigravity", "claude_code"],
                ["claude_code", "antigravity"],
            ] {
                let lib = library_sharing_one_dir(&agents);
                let source = lib.add_skill("demo");
                let _withheld = sync_engine::withhold_symlink_privilege();
                let desired: Vec<scenario_service::ScenarioSyncTarget> = agents
                    .iter()
                    .map(|agent| scenario_service::ScenarioSyncTarget {
                        skill_id: "demo".to_string(),
                        skill_name: "demo".to_string(),
                        tool: agent.to_string(),
                        source: source.clone(),
                        target: lib.target("demo", agent),
                        mode: sync_engine::SyncMode::Symlink,
                        source_hash: None,
                    })
                    .collect();

                let refusals =
                    scenario_service::sync_desired_targets(&lib.store, &desired).unwrap();
                assert!(refusals.is_empty(), "{agents:?}: {refusals:?}");
                assert!(!lib.is_link("demo", "antigravity"), "{agents:?}: a copy");
                for agent in agents {
                    assert_eq!(
                        lib.recorded_mode("demo", agent),
                        "copy",
                        "{agents:?}: {agent}"
                    );
                }
                let refusals =
                    scenario_service::sync_desired_targets(&lib.store, &desired).unwrap();
                assert!(
                    refusals.is_empty(),
                    "{agents:?}: a second sync: {refusals:?}"
                );
                assert!(
                    !lib.is_link("demo", "antigravity"),
                    "{agents:?}: still a copy"
                );
            }
        }

        /// Review finding 4, from an earlier version's shared junction: the
        /// startup conversion replaces it for Antigravity, and the other
        /// agent's row follows what is now on disk, so its next deploy keeps
        /// the copy. Round 2 B6: the other agent's deployment changed too, so
        /// the notice and the audit count it.
        #[cfg(windows)]
        #[test]
        fn a_shared_junction_converted_for_antigravity_stays_a_copy_for_both() {
            let lib = library_sharing_one_dir(&["antigravity", "claude_code"]);
            let _withheld = sync_engine::withhold_symlink_privilege();
            lib.deploy_as_junctions("demo", &["antigravity", "claude_code"]);
            assert!(is_junction(&lib.target("demo", "claude_code")));

            let conversion = convert_deployments_at_startup(&lib.store).expect("a notice");
            assert_eq!(
                per_agent(&conversion),
                [
                    ("antigravity", "Antigravity", 1),
                    ("claude_code", "Claude Code", 1)
                ]
            );
            let audits = lib.conversion_audits();
            assert_eq!(audits.len(), 1);
            assert_eq!(
                audits[0].detail.as_deref(),
                Some("startup: converted 2 deployment(s) to their sync mode: antigravity (1), claude_code (1)")
            );
            assert!(!lib.is_link("demo", "antigravity"));
            assert_eq!(lib.recorded_mode("demo", "antigravity"), "copy");
            assert_eq!(
                lib.recorded_mode("demo", "claude_code"),
                "copy",
                "one directory, one record"
            );

            lib.redeploy("demo", &["claude_code"]);
            assert!(
                !lib.is_link("demo", "claude_code"),
                "no junction in Antigravity's directory"
            );
            assert_eq!(convert_deployments_at_startup(&lib.store), None);
        }

        /// Round 2 B3: the database refuses Claude Code's row right after the
        /// shared junction became a copy. That pair is reported, not counted,
        /// and its row still says `symlink` over the copy; the next startup,
        /// or the next deploy, records the copy it is instead of refusing it.
        ///
        /// Round 3: also when the owner edited the skill in between, since the
        /// copy is recognized by what was written there, and the next deploy
        /// brings it up to the library. The conversion the failed startup
        /// could not count is announced and audited by the next one, once.
        #[cfg(windows)]
        #[test]
        fn a_row_refused_after_the_swap_is_recorded_on_the_next_pass() {
            for next_pass in ["startup", "deploy"] {
                for edited in [false, true] {
                    let case = format!("{next_pass}, edited: {edited}");
                    let lib = library_sharing_one_dir(&["antigravity", "claude_code"]);
                    let _withheld = sync_engine::withhold_symlink_privilege();
                    lib.deploy_as_junctions("demo", &["antigravity", "claude_code"]);
                    lib.set_content_hash("demo", "h1");
                    central_repo::take_startup_errors();

                    let refused = lib.refuse_row_writes("claude_code");
                    let conversion = convert_deployments_at_startup(&lib.store).expect("a notice");
                    drop(refused);
                    assert_eq!(per_agent(&conversion), [("antigravity", "Antigravity", 1)]);
                    let errors = central_repo::take_startup_errors();
                    assert!(
                        errors
                            .iter()
                            .any(|error| error.contains("demo@claude_code")),
                        "{case}: {errors:?}"
                    );
                    assert!(!lib.is_link("demo", "claude_code"), "the copy is on disk");
                    assert_eq!(lib.recorded_mode("demo", "claude_code"), "symlink");

                    if edited {
                        lib.edit_skill("demo", "h2");
                    }
                    if next_pass == "deploy" {
                        lib.redeploy("demo", &["claude_code"]);
                        assert_eq!(lib.recorded_mode("demo", "claude_code"), "copy", "{case}");
                    }
                    let recovered = convert_deployments_at_startup(&lib.store)
                        .unwrap_or_else(|| panic!("{case}: Claude Code's conversion is announced"));
                    assert_eq!(
                        per_agent(&recovered),
                        [("claude_code", "Claude Code", 1)],
                        "{case}"
                    );
                    assert_eq!(lib.recorded_mode("demo", "claude_code"), "copy", "{case}");
                    assert_eq!(
                        convert_deployments_at_startup(&lib.store),
                        None,
                        "{case}: once"
                    );

                    lib.redeploy("demo", &["claude_code"]);
                    assert!(!lib.is_link("demo", "claude_code"), "{case}");
                    assert_eq!(
                        lib.deployed_skill_md("demo", "claude_code"),
                        lib.library_skill_md("demo"),
                        "{case}: the copy follows the library"
                    );
                    assert_eq!(
                        lib.audited_agents(),
                        [
                            Some("antigravity".to_string()),
                            Some("claude_code".to_string())
                        ],
                        "{case}: each agent's conversion audited once"
                    );
                    assert!(central_repo::take_startup_errors().is_empty(), "{case}");
                    assert!(!lib.journal_file().exists(), "{case}: nothing left pending");
                }
            }
        }

        /// Round 2 B3: deploying one pair writes the copy, and the database
        /// refuses the row of the other agent sharing it. That is an error to
        /// the caller, not a warning in the log, and the next startup records
        /// the copy for both. Round 3: also when the owner edited the skill in
        /// between; the next deploy brings the copy up to the library. The
        /// deploy reported its failure, so no conversion is announced.
        #[cfg(windows)]
        #[test]
        fn a_refused_shared_row_fails_a_single_deploy_and_heals_at_startup() {
            for edited in [false, true] {
                let lib = library_sharing_one_dir(&["antigravity", "claude_code"]);
                let _withheld = sync_engine::withhold_symlink_privilege();
                lib.deploy_as_junctions("demo", &["antigravity", "claude_code"]);
                lib.set_content_hash("demo", "h1");

                let refused = lib.refuse_row_writes("antigravity");
                let result = scenario_service::sync_single_skill_to_tool(
                    &lib.store,
                    "demo",
                    "claude_code",
                    scenario_service::DeployIntent::Managed,
                );
                drop(refused);
                let error = result.expect_err("the refused row is reported");
                assert!(
                    error.message.contains("demo / antigravity"),
                    "{}",
                    error.message
                );
                assert!(!lib.is_link("demo", "antigravity"), "the copy is on disk");
                assert_eq!(lib.recorded_mode("demo", "claude_code"), "copy");
                assert_eq!(lib.recorded_mode("demo", "antigravity"), "symlink");

                if edited {
                    lib.edit_skill("demo", "h2");
                }
                assert_eq!(
                    convert_deployments_at_startup(&lib.store),
                    None,
                    "edited: {edited}"
                );
                assert_eq!(
                    lib.recorded_mode("demo", "antigravity"),
                    "copy",
                    "edited: {edited}"
                );
                lib.redeploy("demo", &["antigravity"]);
                assert_eq!(
                    lib.deployed_skill_md("demo", "antigravity"),
                    lib.library_skill_md("demo"),
                    "edited: {edited}"
                );
                assert!(lib.conversion_audits().is_empty(), "edited: {edited}");
            }
        }

        /// Round 2 B3: a library move turns the shared link into a copy, and
        /// the database refuses Claude Code's row. The pass reports it, so the
        /// marker stays; the next pass finds a copy, not a link, and records
        /// it as one instead of clearing the marker over a wrong row. Round 3:
        /// also when the owner edited the skill in between; the next deploy
        /// brings the copy up to the library.
        #[cfg(windows)]
        #[test]
        fn a_row_refused_during_a_repoint_is_recorded_on_the_next_pass() {
            for edited in [false, true] {
                let lib = library_sharing_one_dir(&["antigravity", "claude_code"]);
                let _home = ScratchHome::under(&lib);
                let source = lib.add_skill("demo");
                lib.set_content_hash("demo", "h1");
                let old_base = lib.tmp.path().join("old-base");
                let new_base = source.parent().unwrap().parent().unwrap().to_path_buf();
                let old_source = old_base.join("skills").join("demo");
                fs::create_dir_all(&old_source).unwrap();
                let shared = lib.target("demo", "claude_code");
                fs::create_dir_all(shared.parent().unwrap()).unwrap();
                junction::create(&old_source, &shared).unwrap();
                fs::remove_dir_all(&old_base).unwrap();
                for agent in ["antigravity", "claude_code"] {
                    lib.record_link("demo", agent);
                }
                let _withheld = sync_engine::withhold_symlink_privilege();
                central_repo::take_startup_errors();

                let refused = lib.refuse_row_writes("claude_code");
                assert_eq!(
                    repoint_after_move(&lib.store, &old_base, &new_base).unwrap(),
                    1
                );
                drop(refused);
                assert!(!lib.is_link("demo", "claude_code"), "a copy now");
                assert_eq!(lib.recorded_mode("demo", "antigravity"), "copy");
                assert_eq!(lib.recorded_mode("demo", "claude_code"), "symlink");

                if edited {
                    lib.edit_skill("demo", "h2");
                }
                assert_eq!(
                    repoint_after_move(&lib.store, &old_base, &new_base).unwrap(),
                    0,
                    "edited: {edited}"
                );
                assert_eq!(
                    lib.recorded_mode("demo", "claude_code"),
                    "copy",
                    "edited: {edited}"
                );
                lib.redeploy("demo", &["claude_code"]);
                assert_eq!(
                    lib.deployed_skill_md("demo", "claude_code"),
                    lib.library_skill_md("demo"),
                    "edited: {edited}"
                );
                assert_eq!(
                    convert_deployments_at_startup(&lib.store),
                    None,
                    "edited: {edited}"
                );
                assert!(!lib.journal_file().exists(), "edited: {edited}");
            }
        }

        /// Round 3 B3: after the database refused Claude Code's row, someone
        /// replaces a file in the shared copy. It is neither what was written
        /// there nor a copy of the library, so it stays theirs: its row is not
        /// recorded as a copy, nothing is announced, and a deploy refuses to
        /// replace it.
        #[cfg(windows)]
        #[test]
        fn a_copy_changed_by_someone_else_is_not_taken_for_ours() {
            let lib = library_sharing_one_dir(&["antigravity", "claude_code"]);
            let _withheld = sync_engine::withhold_symlink_privilege();
            lib.deploy_as_junctions("demo", &["antigravity", "claude_code"]);
            let refused = lib.refuse_row_writes("claude_code");
            convert_deployments_at_startup(&lib.store).expect("a notice");
            drop(refused);
            central_repo::take_startup_errors();
            let shared = lib.target("demo", "claude_code");
            fs::write(shared.join("SKILL.md"), "their own bytes").unwrap();

            assert_left_to_its_owner(&lib, &shared);
        }

        /// Round 4 B3: someone changes a file in the shared copy right after it
        /// is published, before its write is journaled, and the database then
        /// refuses Claude Code's row. The journal holds the digest of the copy
        /// as it was staged, so the edit is not taken for what was written.
        #[cfg(windows)]
        #[test]
        fn a_copy_changed_before_it_is_journaled_is_not_taken_for_ours() {
            let lib = library_sharing_one_dir(&["antigravity", "claude_code"]);
            let _withheld = sync_engine::withhold_symlink_privilege();
            lib.deploy_as_junctions("demo", &["antigravity", "claude_code"]);
            let mut edited = false;
            let edit = sync_engine::on_swap_step(move |step, target| {
                if step == sync_engine::SwapStep::Published && !edited {
                    fs::write(target.join("SKILL.md"), "their own bytes").unwrap();
                    edited = true;
                }
            });
            let refused = lib.refuse_row_writes("claude_code");
            let first = convert_deployments_at_startup(&lib.store).expect("a notice");
            drop(refused);
            drop(edit);
            assert_eq!(per_agent(&first), [("antigravity", "Antigravity", 1)]);
            central_repo::take_startup_errors();
            let shared = lib.target("demo", "claude_code");
            assert_eq!(
                fs::read_to_string(shared.join("SKILL.md")).unwrap(),
                "their own bytes",
                "edited after it was published"
            );

            assert_left_to_its_owner(&lib, &shared);
        }

        /// The shared copy at `shared` holds someone else's `SKILL.md` and
        /// Claude Code's row was never recorded over it: the directory stays
        /// theirs. Its row is not recorded as a copy, nothing is announced,
        /// and a deploy refuses to replace it.
        #[cfg(windows)]
        fn assert_left_to_its_owner(lib: &Library, shared: &Path) {
            assert_eq!(convert_deployments_at_startup(&lib.store), None);
            assert_eq!(lib.recorded_mode("demo", "claude_code"), "symlink");
            let result = scenario_service::apply_skills_to_tools(
                &lib.store,
                &["demo".to_string()],
                &["claude_code".to_string()],
                scenario_service::BatchApplyMode::Add,
            );
            let error = result.expect_err("refused");
            assert!(
                matches!(error.kind, crate::core::error::ErrorKind::TargetConflict),
                "{error:?}"
            );
            assert_eq!(
                fs::read_to_string(shared.join("SKILL.md")).unwrap(),
                "their own bytes"
            );
            assert_eq!(lib.recorded_mode("demo", "claude_code"), "symlink");
            assert_eq!(convert_deployments_at_startup(&lib.store), None);
        }

        /// The first start converts the shared directory, announcing
        /// Antigravity, and the database refuses Claude Code's row: Claude
        /// Code's conversion is owed to a later start.
        #[cfg(windows)]
        fn start_owing_claude_codes_conversion() -> Library {
            let lib = library_sharing_one_dir(&["antigravity", "claude_code"]);
            {
                let _withheld = sync_engine::withhold_symlink_privilege();
                lib.deploy_as_junctions("demo", &["antigravity", "claude_code"]);
                let _refused = lib.refuse_row_writes("claude_code");
                let first = convert_deployments_at_startup(&lib.store).expect("a notice");
                assert_eq!(per_agent(&first), [("antigravity", "Antigravity", 1)]);
            }
            central_repo::take_startup_errors();
            assert!(!lib.is_link("demo", "claude_code"), "the copy is on disk");
            assert_eq!(lib.recorded_mode("demo", "claude_code"), "symlink");
            lib
        }

        /// The start after `lib`'s row was healed announces and audits Claude
        /// Code's conversion, and nothing is owed after it: one notice and one
        /// audit row per agent in all.
        #[cfg(windows)]
        fn assert_claude_code_announced_once(lib: &Library) {
            let _withheld = sync_engine::withhold_symlink_privilege();
            let owed = convert_deployments_at_startup(&lib.store)
                .expect("Claude Code's conversion is announced");
            assert_eq!(per_agent(&owed), [("claude_code", "Claude Code", 1)]);
            assert_eq!(convert_deployments_at_startup(&lib.store), None, "once");
            assert_eq!(
                lib.audited_agents(),
                [
                    Some("antigravity".to_string()),
                    Some("claude_code".to_string())
                ]
            );
            assert!(central_repo::take_startup_errors().is_empty());
            assert!(!lib.journal_file().exists(), "nothing left owed");
        }

        /// Round 4 B6: the owner switches Sync Mode to Copy in Settings before
        /// the app starts again. That pass heals Claude Code's row but reports
        /// no conversion, so the next start still announces and audits it.
        #[cfg(windows)]
        #[test]
        fn a_conversion_owed_to_the_next_start_survives_a_sync_mode_change() {
            let lib = start_owing_claude_codes_conversion();

            lib.store.set_setting("sync_mode", "copy").unwrap();
            {
                let _withheld = sync_engine::withhold_symlink_privilege();
                assert_eq!(
                    scenario_service::resync_targets_to_sync_mode(&lib.store).unwrap(),
                    0
                );
            }
            assert_eq!(lib.recorded_mode("demo", "claude_code"), "copy", "healed");
            assert_eq!(
                lib.audited_agents(),
                [Some("antigravity".to_string())],
                "Settings audits no conversion"
            );

            assert_claude_code_announced_once(&lib);
        }

        /// Round 4 B6: a start heals Claude Code's row and then fails to look
        /// for deployments off their mode. Its conversion is still owed, and
        /// the next start announces and audits it.
        #[cfg(windows)]
        #[test]
        fn a_conversion_owed_to_the_next_start_survives_a_start_that_fails_after_healing() {
            let lib = start_owing_claude_codes_conversion();

            {
                let _withheld = sync_engine::withhold_symlink_privilege();
                let _failing = scenario_service::fail_off_mode_lookup();
                assert_eq!(convert_deployments_at_startup(&lib.store), None);
            }
            assert_eq!(lib.recorded_mode("demo", "claude_code"), "copy", "healed");
            let errors = central_repo::take_startup_errors();
            assert!(
                errors
                    .iter()
                    .any(|error| error.contains("cannot look for deployments to convert")),
                "{errors:?}"
            );

            assert_claude_code_announced_once(&lib);
        }

        /// Round 4 B6: a start announces Claude Code's owed conversion but
        /// cannot write its audit row. The conversion stays owed until a start
        /// audits it, so the next one announces it again and writes the row.
        #[cfg(windows)]
        #[test]
        fn a_conversion_owed_to_the_next_start_stays_owed_until_it_is_audited() {
            let lib = start_owing_claude_codes_conversion();

            {
                let _withheld = sync_engine::withhold_symlink_privilege();
                let _refused = lib.refuse_audit_writes();
                let unaudited = convert_deployments_at_startup(&lib.store).expect("a notice");
                assert_eq!(per_agent(&unaudited), [("claude_code", "Claude Code", 1)]);
            }
            assert_eq!(lib.audited_agents(), [Some("antigravity".to_string())]);

            assert_claude_code_announced_once(&lib);
        }

        /// Round 6 B6a: the database refuses skill-a's row once, right after
        /// its junction became a copy, and the deployment of skill-b in the
        /// same pass records skill-a's copy before the pass counts. Both
        /// conversions are announced and audited by this start, and skill-a
        /// is not reported as still on the old mode.
        #[cfg(windows)]
        #[test]
        fn a_row_healed_later_in_the_same_start_is_counted_by_that_start() {
            let lib = library(&["antigravity"]);
            let _withheld = sync_engine::withhold_symlink_privilege();
            lib.deploy_as_junctions("skill-a", &["antigravity"]);
            lib.deploy_as_junctions("skill-b", &["antigravity"]);
            central_repo::take_startup_errors();

            let refused = lib.refuse_first_row_write("skill-a", "antigravity");
            let conversion = convert_deployments_at_startup(&lib.store).expect("a notice");
            drop(refused);
            assert_eq!(per_agent(&conversion), [("antigravity", "Antigravity", 2)]);
            assert_eq!(conversion.converted, 2);
            for skill in ["skill-a", "skill-b"] {
                assert!(!lib.is_link(skill, "antigravity"), "{skill}: a copy");
                assert!(lib.target(skill, "antigravity").join("SKILL.md").is_file());
                assert_eq!(lib.recorded_mode(skill, "antigravity"), "copy", "{skill}");
            }
            let audits = lib.conversion_audits();
            assert_eq!(audits.len(), 1);
            assert_eq!(
                audits[0].detail.as_deref(),
                Some("startup: converted 2 deployment(s) to their sync mode: antigravity (2)")
            );
            assert_eq!(audits[0].tool.as_deref(), Some("antigravity"));
            let errors = central_repo::take_startup_errors();
            assert!(errors.is_empty(), "{errors:?}");

            assert_eq!(convert_deployments_at_startup(&lib.store), None, "once");
            assert_eq!(lib.conversion_audits().len(), 1);
            assert!(!lib.journal_file().exists(), "nothing left owed");
        }

        /// Round 7: startup replaces an Antigravity junction with a true
        /// symlink, and the database refuses its row once. The row it had
        /// already says `symlink` and the link is right, so the conversion is
        /// counted, announced and audited by this start, once, and the next
        /// start is quiet.
        #[cfg(windows)]
        #[test]
        fn a_true_symlink_whose_row_was_refused_is_counted_once() {
            let lib = library(&["antigravity"]);
            if !sync_engine::true_dir_symlinks_available(lib.tmp.path()) {
                eprintln!("skipped: this machine cannot make a true directory symlink");
                return;
            }
            lib.deploy_as_junctions("demo", &["antigravity"]);
            central_repo::take_startup_errors();

            let refused = lib.refuse_first_row_write("demo", "antigravity");
            let conversion = convert_deployments_at_startup(&lib.store).expect("a notice");
            let refusals: i64 = refused
                .0
                .query_row("SELECT COUNT(*) FROM refused_row_write", [], |row| {
                    row.get(0)
                })
                .unwrap();
            drop(refused);
            assert_eq!(refusals, 1, "the row write was refused");
            assert_eq!(conversion.converted, 1);
            assert_eq!(per_agent(&conversion), [("antigravity", "Antigravity", 1)]);

            let target = lib.target("demo", "antigravity");
            assert!(lib.is_link("demo", "antigravity"));
            assert!(!is_junction(&target), "a true symlink");
            let row = lib
                .store
                .get_all_targets()
                .unwrap()
                .into_iter()
                .find(|row| row.skill_id == "demo" && row.tool == "antigravity")
                .unwrap();
            assert_eq!(
                (row.mode.as_str(), row.status.as_str(), row.synced_at),
                ("symlink", "ok", Some(1)),
                "the row it had, valid for the link"
            );
            let audits = lib.conversion_audits();
            assert_eq!(audits.len(), 1);
            assert_eq!(
                audits[0].detail.as_deref(),
                Some("startup: converted 1 deployment(s) to their sync mode: antigravity (1)")
            );
            assert_eq!(audits[0].tool.as_deref(), Some("antigravity"));
            let errors = central_repo::take_startup_errors();
            assert!(errors.is_empty(), "{errors:?}");

            assert_eq!(convert_deployments_at_startup(&lib.store), None, "once");
            assert_eq!(lib.conversion_audits().len(), 1);
            assert!(central_repo::take_startup_errors().is_empty());
            assert!(!lib.journal_file().exists(), "nothing left owed");
        }

        /// Round 6 B6b: a fresh conversion is recorded, and the audit row of
        /// the start that announces it cannot be written. The conversion stays
        /// owed, and the next start announces it again and writes the row:
        /// for a junction made a copy, and for one made a true symlink, which
        /// journals no copy.
        #[cfg(windows)]
        #[test]
        fn a_fresh_conversion_stays_owed_until_it_is_audited() {
            for to_copy in [true, false] {
                let lib = library(&["antigravity"]);
                let _withheld = to_copy.then(sync_engine::withhold_symlink_privilege);
                if !to_copy && !sync_engine::true_dir_symlinks_available(lib.tmp.path()) {
                    eprintln!("skipped: this machine cannot make a true directory symlink");
                    continue;
                }
                let case = if to_copy { "copy" } else { "symlink" };
                lib.deploy_as_junctions("demo", &["antigravity"]);
                central_repo::take_startup_errors();

                {
                    let _refused = lib.refuse_audit_writes();
                    let unaudited = convert_deployments_at_startup(&lib.store).expect("a notice");
                    assert_eq!(
                        per_agent(&unaudited),
                        [("antigravity", "Antigravity", 1)],
                        "{case}"
                    );
                }
                assert_eq!(lib.recorded_mode("demo", "antigravity"), case);
                assert_eq!(lib.is_link("demo", "antigravity"), !to_copy, "{case}");
                assert!(lib.conversion_audits().is_empty(), "{case}");

                let audited = convert_deployments_at_startup(&lib.store)
                    .unwrap_or_else(|| panic!("{case}: the conversion is announced again"));
                assert_eq!(
                    per_agent(&audited),
                    [("antigravity", "Antigravity", 1)],
                    "{case}"
                );
                assert_eq!(
                    lib.audited_agents(),
                    [Some("antigravity".to_string())],
                    "{case}"
                );

                assert_eq!(
                    convert_deployments_at_startup(&lib.store),
                    None,
                    "{case}: once"
                );
                assert_eq!(lib.conversion_audits().len(), 1, "{case}");
                assert!(central_repo::take_startup_errors().is_empty(), "{case}");
                assert!(!lib.journal_file().exists(), "{case}: nothing left owed");
            }
        }

        /// Round 2 B6: a conversion whose write failed and that left a pair
        /// it could not inspect reports both, keeping the failed write's kind.
        #[test]
        fn a_failed_conversion_and_an_uninspectable_pair_are_reported_together() {
            let lib = library(&["cursor", "antigravity"]);
            lib.deploy("alpha", &["cursor"]);
            let theirs = lib.target("alpha", "cursor");
            sync_engine::remove_target(&theirs).unwrap();
            fs::create_dir_all(&theirs).unwrap();
            fs::write(theirs.join("SKILL.md"), "the user's own").unwrap();
            lib.add_skill("beta");
            lib.store
                .insert_target(&SkillTargetRecord {
                    id: "beta-antigravity".to_string(),
                    skill_id: "beta".to_string(),
                    tool: "antigravity".to_string(),
                    target_path: lib
                        .agent_dir("antigravity")
                        .join("bad\0name")
                        .to_string_lossy()
                        .to_string(),
                    mode: "copy".to_string(),
                    status: "ok".to_string(),
                    synced_at: Some(1),
                    last_error: None,
                    source_hash: None,
                })
                .unwrap();
            lib.store.set_setting("sync_mode", "copy").unwrap();

            let conversion = scenario_service::convert_targets_to_sync_mode(&lib.store).unwrap();
            assert!(conversion.converted.is_empty());
            let error = conversion.error.expect("an error");
            assert!(
                matches!(error.kind, crate::core::error::ErrorKind::TargetConflict),
                "{error:?}"
            );
            assert!(
                error.message.contains("Refusing to deploy"),
                "{}",
                error.message
            );
            assert!(error.message.contains("alpha@cursor"), "{}", error.message);
            assert!(
                error.message.contains("beta@antigravity"),
                "{}",
                error.message
            );
            assert_eq!(
                fs::read_to_string(theirs.join("SKILL.md")).unwrap(),
                "the user's own"
            );
        }
    }

    /// Review finding 3: `repo set-path` from the CLI moves the library and
    /// repoints the links it left; where only a junction can be made, the
    /// Antigravity link becomes a copy recorded as one, and another agent's a
    /// junction to the new location. Everything lives under a temporary home
    /// and config, never the machine's.
    #[cfg(windows)]
    #[test]
    fn a_cli_repo_move_repoints_antigravity_through_its_fallback() {
        use std::fs;

        struct Isolated {
            _lock: std::sync::MutexGuard<'static, ()>,
        }
        impl Drop for Isolated {
            fn drop(&mut self) {
                central_repo::set_test_home_dir_override(None);
                central_repo::set_test_config_path_override(None);
                central_repo::set_test_base_dir_override(None);
            }
        }

        let isolated = Isolated {
            _lock: central_repo::test_base_dir_lock(),
        };
        central_repo::set_test_base_dir_override(None);
        let tmp = tempfile::tempdir().unwrap();
        let library = tmp.path().join("library");
        let old_library = tmp.path().join("old-library");
        central_repo::set_test_home_dir_override(Some(tmp.path().join("home")));
        let config = tmp.path().join("config").join("repo.json");
        central_repo::set_test_config_path_override(Some(config.clone()));
        fs::create_dir_all(config.parent().unwrap()).unwrap();
        fs::write(
            &config,
            serde_json::json!({ "repo_path": library, "repoint_from": old_library }).to_string(),
        )
        .unwrap();
        assert_eq!(
            dunce::simplified(&central_repo::base_dir()),
            library.as_path()
        );

        // The library as the move left it: skills at the new location, the
        // database still naming the old one.
        let moved = library.join("skills").join("demo");
        fs::create_dir_all(&moved).unwrap();
        fs::write(moved.join("SKILL.md"), "---\nname: demo\n---\n").unwrap();
        let old_source = old_library.join("skills").join("demo");
        let store = SkillStore::new(&central_repo::db_path()).unwrap();
        store.insert_skill(&skill_at("demo", &old_source)).unwrap();

        // Every agent deploys under the scratch directory, so the walk of the
        // agents' skills directories never reaches the machine's own.
        let agents_root = tmp.path().join("agents");
        let paths: serde_json::Map<String, serde_json::Value> =
            tool_adapters::default_tool_adapters()
                .iter()
                .map(|adapter| {
                    let dir = agents_root.join(&adapter.key);
                    (adapter.key.clone(), dir.to_string_lossy().into())
                })
                .collect();
        store
            .set_setting(
                "custom_tool_paths",
                &serde_json::Value::Object(paths).to_string(),
            )
            .unwrap();
        fs::create_dir_all(&old_source).unwrap();
        for agent in ["antigravity", "claude_code"] {
            let link = agents_root.join(agent).join("demo");
            fs::create_dir_all(link.parent().unwrap()).unwrap();
            junction::create(&old_source, &link).unwrap();
            store
                .insert_target(&SkillTargetRecord {
                    id: format!("demo-{agent}"),
                    skill_id: "demo".to_string(),
                    tool: agent.to_string(),
                    target_path: link.to_string_lossy().to_string(),
                    mode: "symlink".to_string(),
                    status: "ok".to_string(),
                    synced_at: Some(1),
                    last_error: None,
                    source_hash: None,
                })
                .unwrap();
        }
        fs::remove_dir_all(&old_library).unwrap();
        drop(store);

        let _withheld = sync_engine::withhold_symlink_privilege();
        let store = initialize_cli_store_moving_repo().unwrap();

        let recorded = |agent: &str| {
            store
                .get_targets_for_skill("demo")
                .unwrap()
                .into_iter()
                .find(|target| target.tool == agent)
                .unwrap()
                .mode
        };
        let antigravity = agents_root.join("antigravity").join("demo");
        assert_eq!(
            sync_engine::entry_kind(&antigravity).unwrap(),
            sync_engine::EntryKind::Other
        );
        assert!(
            antigravity.join("SKILL.md").is_file(),
            "a copy of the moved skill"
        );
        assert_eq!(recorded("antigravity"), "copy");
        let claude_code = agents_root.join("claude_code").join("demo");
        assert_eq!(
            sync_engine::entry_kind(&claude_code).unwrap(),
            sync_engine::EntryKind::Junction
        );
        assert_eq!(
            fs::read_link(&claude_code).unwrap(),
            moved,
            "pointed at the new location"
        );
        assert_eq!(recorded("claude_code"), "symlink");
        assert_eq!(
            store.get_skill_by_id("demo").unwrap().unwrap().central_path,
            moved.to_string_lossy()
        );
        assert!(
            central_repo::take_repoint_from().is_none(),
            "every link repointed: the marker is cleared"
        );
        drop(isolated);
    }

    /// Round 2 B4: two agents reach one directory entry through different
    /// spellings, Claude Code's through an aliased parent. The repoint makes
    /// one deployment that serves both, a copy for Antigravity's sake, and
    /// both rows say so; repointed spelling by spelling, Claude Code's came
    /// first and left a junction Antigravity skips.
    #[cfg(windows)]
    #[test]
    fn a_cli_repo_move_repoints_an_aliased_directory_once_for_both_agents() {
        use std::fs;

        struct Isolated {
            _lock: std::sync::MutexGuard<'static, ()>,
        }
        impl Drop for Isolated {
            fn drop(&mut self) {
                central_repo::set_test_home_dir_override(None);
                central_repo::set_test_config_path_override(None);
                central_repo::set_test_base_dir_override(None);
            }
        }

        let isolated = Isolated {
            _lock: central_repo::test_base_dir_lock(),
        };
        central_repo::set_test_base_dir_override(None);
        let tmp = tempfile::tempdir().unwrap();
        let library = tmp.path().join("library");
        let old_library = tmp.path().join("old-library");
        central_repo::set_test_home_dir_override(Some(tmp.path().join("home")));
        let config = tmp.path().join("config").join("repo.json");
        central_repo::set_test_config_path_override(Some(config.clone()));
        fs::create_dir_all(config.parent().unwrap()).unwrap();
        fs::write(
            &config,
            serde_json::json!({ "repo_path": library, "repoint_from": old_library }).to_string(),
        )
        .unwrap();

        let moved = library.join("skills").join("demo");
        fs::create_dir_all(&moved).unwrap();
        fs::write(moved.join("SKILL.md"), "---\nname: demo\n---\n").unwrap();
        let old_source = old_library.join("skills").join("demo");
        let store = SkillStore::new(&central_repo::db_path()).unwrap();
        store.insert_skill(&skill_at("demo", &old_source)).unwrap();

        // `alias` is Antigravity's skills directory under another name.
        let agents_root = tmp.path().join("agents");
        let antigravity_dir = agents_root.join("antigravity");
        let alias = agents_root.join("alias");
        fs::create_dir_all(&antigravity_dir).unwrap();
        junction::create(&antigravity_dir, &alias).unwrap();
        let paths: serde_json::Map<String, serde_json::Value> =
            tool_adapters::default_tool_adapters()
                .iter()
                .map(|adapter| {
                    let dir = match adapter.key.as_str() {
                        "claude_code" => alias.clone(),
                        key => agents_root.join(key),
                    };
                    (adapter.key.clone(), dir.to_string_lossy().into())
                })
                .collect();
        store
            .set_setting(
                "custom_tool_paths",
                &serde_json::Value::Object(paths).to_string(),
            )
            .unwrap();
        fs::create_dir_all(&old_source).unwrap();
        junction::create(&old_source, &antigravity_dir.join("demo")).unwrap();
        for (agent, dir) in [("antigravity", &antigravity_dir), ("claude_code", &alias)] {
            store
                .insert_target(&SkillTargetRecord {
                    id: format!("demo-{agent}"),
                    skill_id: "demo".to_string(),
                    tool: agent.to_string(),
                    target_path: dir.join("demo").to_string_lossy().to_string(),
                    mode: "symlink".to_string(),
                    status: "ok".to_string(),
                    synced_at: Some(1),
                    last_error: None,
                    source_hash: None,
                })
                .unwrap();
        }
        fs::remove_dir_all(&old_library).unwrap();
        drop(store);

        let _withheld = sync_engine::withhold_symlink_privilege();
        let store = initialize_cli_store_moving_repo().unwrap();

        let shared = antigravity_dir.join("demo");
        assert_eq!(
            sync_engine::entry_kind(&shared).unwrap(),
            sync_engine::EntryKind::Other,
            "a copy, not a junction Antigravity skips"
        );
        assert!(shared.join("SKILL.md").is_file());
        for target in store.get_targets_for_skill("demo").unwrap() {
            assert_eq!(target.mode, "copy", "{}", target.tool);
        }
        assert!(
            central_repo::take_repoint_from().is_none(),
            "the marker is cleared"
        );
        drop(isolated);
    }

    #[test]
    fn codex17_first_open_seeds_missing_local_checkpoints_idempotently_without_accepting_edits() {
        use std::fs;
        let _lock = central_repo::test_base_dir_lock();
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("base");
        let home = tmp.path().join("home");
        let config = tmp.path().join("config.json");
        central_repo::set_test_base_dir_override(Some(base.clone()));
        central_repo::set_test_home_dir_override(Some(home.clone()));
        central_repo::set_test_config_path_override(Some(config.clone()));
        struct Cleanup;
        impl Drop for Cleanup {
            fn drop(&mut self) {
                central_repo::set_test_base_dir_override(None);
                central_repo::set_test_home_dir_override(None);
                central_repo::set_test_config_path_override(None);
            }
        }
        let _cleanup = Cleanup;

        let skills_dir = central_repo::skills_dir();
        fs::create_dir_all(&skills_dir).unwrap();
        let store = SkillStore::new(&central_repo::db_path()).unwrap();

        let add = |id: &str, source_type: &str, body: Option<&str>| -> PathBuf {
            let dir = skills_dir.join(id);
            if let Some(text) = body {
                fs::create_dir_all(&dir).unwrap();
                fs::write(dir.join("SKILL.md"), text).unwrap();
            }
            store
                .insert_skill(&SkillRecord {
                    id: id.to_string(),
                    name: id.to_string(),
                    description: None,
                    source_type: source_type.to_string(),
                    source_ref: (source_type == "git")
                        .then(|| "https://example.invalid/repo.git".to_string()),
                    source_ref_resolved: None,
                    source_subpath: None,
                    source_branch: None,
                    source_revision: (source_type == "git").then(|| "1".repeat(40)),
                    remote_revision: None,
                    central_path: dir.to_string_lossy().to_string(),
                    content_hash: body.and_then(|_| content_hash::hash_directory(&dir).ok()),
                    enabled: true,
                    created_at: 1,
                    updated_at: 1,
                    status: "ok".to_string(),
                    update_status: if source_type == "git" {
                        "up_to_date"
                    } else {
                        "local_only"
                    }
                    .to_string(),
                    last_checked_at: None,
                    last_check_error: None,
                })
                .unwrap();
            dir
        };

        let local_dir = add("legacy-local", "local", Some("---\nname: legacy-local\n---\nv1\n"));
        let _import_dir = add("legacy-import", "import", Some("---\nname: legacy-import\n---\nv1\n"));
        let pre_cp_dir = add("pre-cp", "local", Some("---\nname: pre-cp\n---\nv1\n"));
        let _missing_dir = add("missing-local", "local", None);
        let _git_dir = add("upstream-git", "git", Some("---\nname: upstream-git\n---\nv1\n"));

        // Pre-checkpoint `pre-cp` and then edit it; startup open must NOT accept this edit.
        crate::core::baseline::accept_checkpoint(&store, "pre-cp", Some("keep"), false).unwrap();
        fs::write(pre_cp_dir.join("SKILL.md"), "---\nname: pre-cp\n---\nedited\n").unwrap();
        drop(store);

        // Read-only CLI startup must NOT auto-seed legacy skills.
        let cli_store = initialize_cli_store().unwrap();
        assert_eq!(crate::core::baseline::load_checkpoint("legacy-local").unwrap(), None);
        assert_eq!(crate::core::baseline::load_checkpoint("legacy-import").unwrap(), None);
        drop(cli_store);

        // First normal app open seeds missing local/import skills, logs failure for
        // `missing-local` without crashing, leaves `pre-cp` edit intact, and skips `git`.
        central_repo::take_startup_errors();
        let (opened, _) = initialize_store().unwrap();
        let startup_errors = central_repo::take_startup_errors();
        assert!(
            startup_errors
                .iter()
                .any(|msg| msg.contains("missing-local")),
            "expected startup error for missing-local: {startup_errors:?}"
        );
        assert!(crate::core::baseline::load_checkpoint("legacy-local").unwrap().is_some());
        assert!(crate::core::baseline::load_checkpoint("legacy-import").unwrap().is_some());
        assert_eq!(crate::core::baseline::load_checkpoint("upstream-git").unwrap(), None);

        let pre_cp_skill = opened.get_skill_by_id("pre-cp").unwrap().unwrap();
        assert_eq!(
            crate::core::baseline::local_changes(&opened, &pre_cp_skill)
                .unwrap()
                .state,
            crate::core::baseline::LocalState::Changed
        );
        drop(opened);

        // Edit the newly seeded local skill and reopen: subsequent open MUST NOT auto-accept!
        fs::write(
            local_dir.join("SKILL.md"),
            "---\nname: legacy-local\n---\nv2-user-edit\n",
        )
        .unwrap();
        let (reopened, _) = initialize_store().unwrap();
        let local_skill = reopened.get_skill_by_id("legacy-local").unwrap().unwrap();
        assert_eq!(
            crate::core::baseline::local_changes(&reopened, &local_skill)
                .unwrap()
                .state,
            crate::core::baseline::LocalState::Changed
        );
    }
}
