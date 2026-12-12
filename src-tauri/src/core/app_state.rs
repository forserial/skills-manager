use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result};

use super::{
    central_repo, scenario_service, skill_metadata, skill_store::SkillStore, sync_engine,
    sync_metadata, tool_adapters, tool_service,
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

    timings.skill_count = store.get_all_skills().map(|s| s.len()).unwrap_or(0);

    // sm-m4g: a new library gets its "Default" preset here, because a later step
    // can write metadata, and a library with metadata no longer counts as new.
    scenario_service::ensure_cli_scenario_state(&store)
        .map_err(|e| anyhow::anyhow!(e.to_string()))
        .context("Failed to initialize the default preset")?;

    super::swap_leftovers::recover_at_startup(&store); // sm-69q.23: before the reindex looks for folders
    if sync_metadata::metadata_exists() {
        let step = Instant::now();
        reindex_or_rebuild_metadata(&store)?;
        timings.reindex_from_metadata_ms = Some(step.elapsed().as_millis());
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
    let conversion = match scenario_service::convert_targets_to_sync_mode(store) {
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
    scenario_service::record_startup_conversion(store, &conversion.converted)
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

/// After the library moved, point what still names the old location at the new
/// one: DB paths, and the symlinks deployed into agent and project skills
/// directories. Project deployments have no target records and startup sync
/// only covers the active preset, so neither heals on its own. Only links that
/// resolve into the old library are touched — never anything else in there.
/// Returns how many links could not be inspected or repointed.
fn repoint_after_move(store: &SkillStore, from: &Path, to: &Path) -> Result<usize> {
    let rebase = |path: &str| -> Option<String> {
        let rel = Path::new(path).strip_prefix(from).ok()?;
        Some(to.join(rel).to_string_lossy().to_string())
    };
    for mut skill in store.get_all_skills()? {
        let mut changed = false;
        if let Some(path) = rebase(&skill.central_path) {
            skill.central_path = path;
            changed = true;
        }
        for field in [&mut skill.source_ref, &mut skill.source_ref_resolved] {
            if let Some(path) = field.as_deref().and_then(|p| rebase(p)) {
                *field = Some(path);
                changed = true;
            }
        }
        if changed {
            store.upsert_skill(&skill)?;
        }
    }

    // Recorded deployments by exact path (nested ones included), then every
    // entry of the agent and project skills roots, which also covers project
    // deployments — those have no records.
    let mut links: Vec<PathBuf> = store
        .get_all_targets()?
        .into_iter()
        .filter(|target| target.mode == "symlink")
        .map(|target| PathBuf::from(target.target_path))
        .collect();
    let adapters = tool_adapters::all_tool_adapters(store);
    let mut roots: Vec<PathBuf> = adapters.iter().map(|a| a.skills_dir()).collect();
    for project in store.get_all_projects()? {
        if project.workspace_type == "linked" {
            roots.push(PathBuf::from(&project.path));
            roots.extend(project.disabled_path.map(PathBuf::from));
            continue;
        }
        for adapter in &adapters {
            let dir = adapter.project_relative_skills_dir();
            if !dir.is_empty() {
                roots.push(Path::new(&project.path).join(dir));
                roots.push(Path::new(&project.path).join(format!("{dir}-disabled")));
            }
        }
    }
    // Skills can sit in category subdirectories (Hermes, and the project
    // scanner recurses too), so walk a few levels without following links.
    let mut failures = 0;
    for root in roots {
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
                Ok(entry) if entry.path_is_symlink() => links.push(entry.into_path()),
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
    links.sort();
    links.dedup();

    for link in links {
        let pointee = match std::fs::symlink_metadata(&link) {
            Ok(meta) if meta.file_type().is_symlink() => std::fs::read_link(&link),
            Ok(_) => continue,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => Err(err),
        };
        let moved = pointee.and_then(|pointee| {
            let Ok(rel) = pointee.strip_prefix(from) else {
                return Ok(None);
            };
            let moved = to.join(rel);
            Ok(moved.try_exists()?.then_some(moved))
        });
        let moved = match moved {
            Ok(Some(moved)) => moved,
            Ok(None) => continue,
            Err(err) => {
                failures += 1;
                central_repo::record_startup_error(format!(
                    "central repo: cannot inspect {} to repoint it ({err})",
                    link.display()
                ));
                continue;
            }
        };
        if let Err(err) = sync_engine::sync_skill(
            &moved,
            &link,
            sync_engine::SyncMode::Symlink,
            sync_engine::ReplacePolicy::Recorded { mode: "symlink" },
        ) {
            failures += 1;
            central_repo::record_startup_error(format!(
                "central repo: cannot repoint {} to {} ({err:#})",
                link.display(),
                moved.display()
            ));
        }
    }
    Ok(failures)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::skill_store::{ProjectRecord, SkillRecord, SkillTargetRecord};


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
            let lock = central_repo::test_base_dir_lock();
            let tmp = tempfile::tempdir().unwrap();
            central_repo::set_test_base_dir_override(Some(tmp.path().join("base")));
            fs::create_dir_all(central_repo::skills_dir()).unwrap();
            let store = SkillStore::new(&tmp.path().join("test.db")).unwrap();
            let paths: serde_json::Map<String, serde_json::Value> = agents
                .iter()
                .map(|agent| {
                    let dir = tmp.path().join("agents").join(agent);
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
                    fs::create_dir_all(target.parent().unwrap()).unwrap();
                    junction::create(&source, &target).unwrap();
                    self.store
                        .insert_target(&SkillTargetRecord {
                            id: format!("{name}-{agent}"),
                            skill_id: name.to_string(),
                            tool: agent.to_string(),
                            target_path: target.to_string_lossy().to_string(),
                            mode: "symlink".to_string(),
                            status: "ok".to_string(),
                            synced_at: Some(1),
                            last_error: None,
                            source_hash: None,
                        })
                        .unwrap();
                }
            }

            fn target(&self, name: &str, agent: &str) -> PathBuf {
                self.tmp.path().join("agents").join(agent).join(name)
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
            assert!(!sync_engine::is_directory_junction(&target));
            assert_eq!(lib.recorded_mode("demo", "antigravity"), "symlink");

            assert_eq!(convert_deployments_at_startup(&lib.store), None);
            let _withheld = sync_engine::withhold_symlink_privilege();
            assert_eq!(convert_deployments_at_startup(&lib.store), None);
            assert!(lib.is_link("demo", "antigravity"));
            assert!(!sync_engine::is_directory_junction(&target));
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
            assert!(sync_engine::is_directory_junction(&lib.target("demo", "claude_code")));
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
            assert!(!sync_engine::is_directory_junction(&target));
            assert_eq!(lib.recorded_mode("demo", "antigravity"), "symlink");
            assert!(
                sync_engine::is_directory_junction(&lib.target("demo", "claude_code")),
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
            assert!(sync_engine::is_directory_junction(&lib.target("demo", "claude_code")));
            assert_eq!(convert_deployments_at_startup(&lib.store), None);
        }
    }
}
