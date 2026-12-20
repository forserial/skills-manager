use anyhow::{bail, Context, Result};
use rusqlite::Connection;

/// Current schema version. Bump this when adding a new migration.
pub(crate) const LATEST_VERSION: u32 = 12;

/// Run all pending migrations on the database.
///
/// - New databases: creates full schema and sets version to LATEST_VERSION.
/// - Existing databases (user_version == 0): runs incremental migrations
///   to bring them up to date.
/// - Databases newer than this app version: returns an error.
pub fn run_migrations(conn: &Connection) -> Result<()> {
    let current: u32 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;

    if current > LATEST_VERSION {
        bail!(
            "Database schema version ({current}) is newer than this app supports ({LATEST_VERSION}). \
             Please upgrade the application."
        );
    }

    if current == LATEST_VERSION {
        return Ok(());
    }

    // Run each migration step in a transaction
    for version in current..LATEST_VERSION {
        conn.execute_batch("BEGIN EXCLUSIVE")?;
        match migrate_step(conn, version) {
            Ok(()) => {
                conn.pragma_update(None, "user_version", version + 1)?;
                conn.execute_batch("COMMIT")?;
            }
            Err(e) => {
                let _ = conn.execute_batch("ROLLBACK");
                return Err(e).with_context(|| {
                    format!("migration from version {version} to {} failed", version + 1)
                });
            }
        }
    }

    Ok(())
}

/// Execute a single migration step: version N → N+1.
fn migrate_step(conn: &Connection, from_version: u32) -> Result<()> {
    match from_version {
        0 => migrate_v0_to_v1(conn),
        1 => migrate_v1_to_v2(conn),
        2 => migrate_v2_to_v3(conn),
        3 => migrate_v3_to_v4(conn),
        4 => migrate_v4_to_v5(conn),
        5 => migrate_v5_to_v6(conn),
        6 => migrate_v6_to_v7(conn),
        7 => migrate_v7_to_v8(conn),
        8 => migrate_v8_to_v9(conn),
        9 => migrate_v9_to_v10(conn),
        10 => migrate_v10_to_v11(conn),
        11 => migrate_v11_to_v12(conn),
        _ => bail!("unknown migration version: {from_version}"),
    }
}

/// v0 → v1: Initial schema.
///
/// For new databases this creates all tables from scratch.
/// For existing pre-migration databases, the `CREATE TABLE IF NOT EXISTS`
/// statements are no-ops, and the `add_column_if_missing` calls handle
/// columns that were added incrementally before the migration system existed.
fn migrate_v0_to_v1(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS skills (
            id TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            description TEXT,
            source_type TEXT NOT NULL,
            source_ref TEXT,
            source_ref_resolved TEXT,
            source_subpath TEXT,
            source_branch TEXT,
            source_revision TEXT,
            remote_revision TEXT,
            central_path TEXT NOT NULL UNIQUE,
            content_hash TEXT,
            enabled INTEGER DEFAULT 1,
            created_at INTEGER,
            updated_at INTEGER,
            status TEXT DEFAULT 'ok',
            update_status TEXT DEFAULT 'unknown',
            last_checked_at INTEGER,
            last_check_error TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_skills_name ON skills(name);

        CREATE TABLE IF NOT EXISTS skill_targets (
            id TEXT PRIMARY KEY,
            skill_id TEXT NOT NULL REFERENCES skills(id) ON DELETE CASCADE,
            tool TEXT NOT NULL,
            target_path TEXT NOT NULL,
            mode TEXT NOT NULL,
            status TEXT DEFAULT 'ok',
            synced_at INTEGER,
            last_error TEXT,
            source_hash TEXT,
            UNIQUE(skill_id, tool)
        );

        CREATE TABLE IF NOT EXISTS discovered_skills (
            id TEXT PRIMARY KEY,
            tool TEXT NOT NULL,
            found_path TEXT NOT NULL,
            name_guess TEXT,
            fingerprint TEXT,
            found_at INTEGER NOT NULL,
            imported_skill_id TEXT REFERENCES skills(id) ON DELETE SET NULL
        );

        CREATE TABLE IF NOT EXISTS settings (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS skillssh_cache (
            cache_key TEXT PRIMARY KEY,
            data TEXT NOT NULL,
            fetched_at INTEGER
        );

        CREATE TABLE IF NOT EXISTS scenarios (
            id TEXT PRIMARY KEY,
            name TEXT NOT NULL UNIQUE,
            description TEXT,
            icon TEXT,
            sort_order INTEGER DEFAULT 0,
            created_at INTEGER,
            updated_at INTEGER
        );

        CREATE TABLE IF NOT EXISTS scenario_skills (
            scenario_id TEXT NOT NULL REFERENCES scenarios(id) ON DELETE CASCADE,
            skill_id TEXT NOT NULL REFERENCES skills(id) ON DELETE CASCADE,
            added_at INTEGER,
            PRIMARY KEY(scenario_id, skill_id)
        );

        CREATE TABLE IF NOT EXISTS scenario_skill_tools (
            scenario_id TEXT NOT NULL REFERENCES scenarios(id) ON DELETE CASCADE,
            skill_id TEXT NOT NULL REFERENCES skills(id) ON DELETE CASCADE,
            tool TEXT NOT NULL,
            enabled INTEGER NOT NULL DEFAULT 1,
            updated_at INTEGER NOT NULL,
            PRIMARY KEY(scenario_id, skill_id, tool)
        );

        CREATE TABLE IF NOT EXISTS active_scenario (
            key TEXT PRIMARY KEY DEFAULT 'current',
            scenario_id TEXT REFERENCES scenarios(id) ON DELETE SET NULL
        );

        CREATE TABLE IF NOT EXISTS projects (
            id TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            path TEXT NOT NULL UNIQUE,
            workspace_type TEXT NOT NULL DEFAULT 'project',
            linked_agent_key TEXT,
            linked_agent_name TEXT,
            disabled_path TEXT,
            sort_order INTEGER DEFAULT 0,
            created_at INTEGER,
            updated_at INTEGER
        );

        CREATE TABLE IF NOT EXISTS skill_tags (
            skill_id TEXT NOT NULL REFERENCES skills(id) ON DELETE CASCADE,
            tag TEXT NOT NULL,
            PRIMARY KEY(skill_id, tag)
        );
        CREATE INDEX IF NOT EXISTS idx_skill_tags_tag ON skill_tags(tag);
        ",
    )?;

    // For pre-migration databases: add columns that didn't exist in the original schema.
    // For new databases these are already in the CREATE TABLE, so the calls are no-ops.
    add_column_if_missing(conn, "scenarios", "icon", "TEXT")?;
    add_column_if_missing(conn, "skills", "source_ref_resolved", "TEXT")?;
    add_column_if_missing(conn, "skills", "source_subpath", "TEXT")?;
    add_column_if_missing(conn, "skills", "source_branch", "TEXT")?;
    add_column_if_missing(conn, "skills", "remote_revision", "TEXT")?;
    add_column_if_missing(conn, "skills", "update_status", "TEXT DEFAULT 'unknown'")?;
    add_column_if_missing(conn, "skills", "last_checked_at", "INTEGER")?;
    add_column_if_missing(conn, "skills", "last_check_error", "TEXT")?;

    Ok(())
}

/// v1 → v2: Add per-scenario, per-skill tool toggle table.
fn migrate_v1_to_v2(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS scenario_skill_tools (
            scenario_id TEXT NOT NULL REFERENCES scenarios(id) ON DELETE CASCADE,
            skill_id TEXT NOT NULL REFERENCES skills(id) ON DELETE CASCADE,
            tool TEXT NOT NULL,
            enabled INTEGER NOT NULL DEFAULT 1,
            updated_at INTEGER NOT NULL,
            PRIMARY KEY(scenario_id, skill_id, tool)
        );
        ",
    )?;
    Ok(())
}

/// v2 → v3: Add sort_order to scenario_skills for drag-and-drop reordering.
fn migrate_v2_to_v3(conn: &Connection) -> Result<()> {
    add_column_if_missing(conn, "scenario_skills", "sort_order", "INTEGER DEFAULT 0")?;
    Ok(())
}

/// v3 → v4: Expand projects into generic workspace records.
fn migrate_v3_to_v4(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS projects (
            id TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            path TEXT NOT NULL UNIQUE,
            workspace_type TEXT NOT NULL DEFAULT 'project',
            linked_agent_key TEXT,
            linked_agent_name TEXT,
            disabled_path TEXT,
            sort_order INTEGER DEFAULT 0,
            created_at INTEGER,
            updated_at INTEGER
        );
        ",
    )?;
    add_column_if_missing(
        conn,
        "projects",
        "workspace_type",
        "TEXT NOT NULL DEFAULT 'project'",
    )?;
    add_column_if_missing(conn, "projects", "linked_agent_key", "TEXT")?;
    add_column_if_missing(conn, "projects", "linked_agent_name", "TEXT")?;
    add_column_if_missing(conn, "projects", "disabled_path", "TEXT")?;
    Ok(())
}

/// v4 → v5: Add audit log table — append-only history of user/system actions.
fn migrate_v4_to_v5(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS audit_log (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            ts INTEGER NOT NULL,
            action TEXT NOT NULL,
            skill_id TEXT,
            skill_name TEXT,
            tool TEXT,
            success INTEGER NOT NULL,
            detail TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_audit_log_ts ON audit_log(ts);
        ",
    )?;
    Ok(())
}

/// v5 → v6: Add `source_hash` to `skill_targets`. Lets the sync engine
/// skip a Copy-mode resync when the central skill content has not
/// changed since the last successful sync, avoiding the per-startup
/// recursive copy that pinned Windows users on issue #153.
///
/// Existing rows get NULL, which is treated as "no recorded hash" and
/// forces one copy on the first post-upgrade sync. No backfill needed.
fn migrate_v5_to_v6(conn: &Connection) -> Result<()> {
    add_column_if_missing(conn, "skill_targets", "source_hash", "TEXT")?;
    Ok(())
}

/// v6 → v7: pending-conflict projection for the object merge engine
/// (merge-engine design §4). A local UI cache only — the source of truth is
/// the commit trailers plus `refs/skills-manager/conflict/*`, from which
/// this table is rebuilt at startup and after every merge.
fn migrate_v6_to_v7(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS pending_conflicts (
            skill_id TEXT PRIMARY KEY,
            theirs_commit TEXT NOT NULL,
            theirs_path TEXT,
            detected_at INTEGER NOT NULL
        );
        ",
    )?;
    Ok(())
}

/// Drop the orphaned `project_default_export_agents` preference.
///
/// It was written behind a "save default agents" action that 688fc9b removed
/// along with the old Add Skills flow, leaving the reader behind. Users who
/// used that button still carry a frozen subset they can neither see nor
/// change, and it silently narrows which agents a project preset reaches —
/// exactly the failure #400 reported, but invisible and unfixable from the UI.
/// A preference with no way to inspect or edit it is a trap, not a preference.
fn migrate_v7_to_v8(conn: &Connection) -> Result<()> {
    // A database can reach this step without a settings table (older partial
    // schemas do), and a cleanup has no business failing an upgrade.
    let has_settings: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'settings')",
        [],
        |row| row.get(0),
    )?;
    if !has_settings {
        return Ok(());
    }
    conn.execute(
        "DELETE FROM settings WHERE key = 'project_default_export_agents'",
        [],
    )?;
    Ok(())
}

/// v8 → v9: per-skill content stamps, so the startup reindex can skip
/// re-reading a skill whose files have not changed (#623). A local cache only:
/// a missing row means "hash it", and the row goes with its skill.
fn migrate_v8_to_v9(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS skill_content_stamps (
            skill_id TEXT PRIMARY KEY REFERENCES skills(id) ON DELETE CASCADE,
            stamp TEXT NOT NULL,
            content_hash TEXT NOT NULL
        );
        ",
    )?;
    Ok(())
}

/// v9 → v10: additive, strictly device-local unified target schema
/// (`deployment_targets`, `deployments`, `target_entries`) with deterministic
/// backfill from `skill_targets` and linked `projects` rows. Never touches disk
/// and keeps `skill_targets` intact for backward compatibility.
fn migrate_v9_to_v10(conn: &Connection) -> Result<()> {
    use super::target_registry::{
        derive_global_skills_dir, derive_relative_path, ensure_global_deployment_target,
        ensure_secondary_legacy_global_target, lexical_parent_and_leaf, lexical_volume_key,
        linked_workspace_target_id, load_global_tool_specs, normalize_platform_dir_key,
        strip_lexical_prefix,
    };
    use std::collections::{BTreeMap, BTreeSet};

    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS deployment_targets (
            id TEXT PRIMARY KEY,
            kind TEXT NOT NULL,
            agent_key TEXT NOT NULL,
            instance_key TEXT,
            project_id TEXT REFERENCES projects(id) ON DELETE CASCADE,
            display_name TEXT NOT NULL,
            skills_dir TEXT NOT NULL,
            normalized_skills_dir TEXT NOT NULL,
            disabled_dir TEXT,
            recursive_scan INTEGER NOT NULL DEFAULT 0,
            sync_mode_override TEXT,
            auto_link_identical INTEGER NOT NULL DEFAULT 0,
            discovery_source TEXT NOT NULL DEFAULT 'builtin',
            enabled INTEGER NOT NULL DEFAULT 1,
            hidden INTEGER NOT NULL DEFAULT 0,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL
        );
        CREATE UNIQUE INDEX IF NOT EXISTS idx_deployment_targets_logical_key
            ON deployment_targets(kind, agent_key, COALESCE(instance_key, ''), COALESCE(project_id, ''));
        CREATE INDEX IF NOT EXISTS idx_deployment_targets_norm_dir
            ON deployment_targets(normalized_skills_dir);
        CREATE INDEX IF NOT EXISTS idx_deployment_targets_kind ON deployment_targets(kind);
        CREATE INDEX IF NOT EXISTS idx_deployment_targets_project ON deployment_targets(project_id);

        CREATE TABLE IF NOT EXISTS deployments (
            id TEXT PRIMARY KEY,
            skill_id TEXT NOT NULL REFERENCES skills(id) ON DELETE CASCADE,
            target_id TEXT NOT NULL REFERENCES deployment_targets(id) ON DELETE CASCADE,
            relative_path TEXT NOT NULL,
            target_path TEXT NOT NULL,
            mode TEXT NOT NULL,
            enabled INTEGER NOT NULL DEFAULT 1,
            status TEXT NOT NULL DEFAULT 'ok',
            synced_at INTEGER,
            last_error TEXT,
            source_hash TEXT,
            deployed_tree_oid TEXT,
            UNIQUE(skill_id, target_id, relative_path)
        );
        CREATE INDEX IF NOT EXISTS idx_deployments_skill ON deployments(skill_id);
        CREATE INDEX IF NOT EXISTS idx_deployments_target ON deployments(target_id);
        CREATE INDEX IF NOT EXISTS idx_deployments_target_path ON deployments(target_path);

        CREATE TABLE IF NOT EXISTS target_entries (
            id TEXT PRIMARY KEY,
            target_id TEXT NOT NULL REFERENCES deployment_targets(id) ON DELETE CASCADE,
            relative_path TEXT NOT NULL,
            found_path TEXT NOT NULL,
            frontmatter_name TEXT,
            fingerprint TEXT,
            ownership_class TEXT NOT NULL,
            matched_skill_id TEXT REFERENCES skills(id) ON DELETE SET NULL,
            user_disposition TEXT NOT NULL DEFAULT 'inbox',
            first_seen_at INTEGER NOT NULL,
            last_seen_at INTEGER NOT NULL,
            UNIQUE(target_id, relative_path)
        );
        CREATE INDEX IF NOT EXISTS idx_target_entries_disposition
            ON target_entries(user_disposition, ownership_class);
        ",
    )?;

    let now = chrono::Utc::now().timestamp_millis();
    let specs = load_global_tool_specs(conn)?;
    let mut seeded_tools: BTreeSet<String> = BTreeSet::new();

    let has_skill_targets: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'skill_targets')",
        [],
        |row| row.get(0),
    )?;
    if has_skill_targets {
        struct LegacyRow {
            id: String,
            skill_id: String,
            tool: String,
            target_path: String,
            mode: String,
            status: String,
            synced_at: Option<i64>,
            last_error: Option<String>,
            source_hash: Option<String>,
        }

        let legacy_rows: Vec<LegacyRow> = {
            let mut stmt = conn.prepare(
                "SELECT id, skill_id, tool, target_path, mode, COALESCE(status, 'ok'),
                        synced_at, last_error, source_hash
                 FROM skill_targets
                 ORDER BY tool ASC, id ASC",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok(LegacyRow {
                    id: row.get(0)?,
                    skill_id: row.get(1)?,
                    tool: row.get(2)?,
                    target_path: row.get(3)?,
                    mode: row.get(4)?,
                    status: row.get(5)?,
                    synced_at: row.get(6)?,
                    last_error: row.get(7)?,
                    source_hash: row.get(8)?,
                })
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };

        let mut by_tool: BTreeMap<String, Vec<LegacyRow>> = BTreeMap::new();
        for row in legacy_rows {
            by_tool.entry(row.tool.clone()).or_default().push(row);
        }

        let insert_legacy_deployment = |conn: &Connection,
                                        target_id: &str,
                                        skills_dir: &str,
                                        row: &LegacyRow|
         -> Result<()> {
            let relative_path = derive_relative_path(skills_dir, &row.target_path);
            conn.execute(
                "INSERT INTO deployments (
                    id, skill_id, target_id, relative_path, target_path, mode,
                    enabled, status, synced_at, last_error, source_hash, deployed_tree_oid
                 )
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, ?7, ?8, ?9, ?10, NULL)
                 ON CONFLICT(skill_id, target_id, relative_path) DO UPDATE SET
                    target_path = excluded.target_path,
                    mode = excluded.mode,
                    status = excluded.status,
                    synced_at = excluded.synced_at,
                    last_error = excluded.last_error,
                    source_hash = excluded.source_hash",
                rusqlite::params![
                    row.id,
                    row.skill_id,
                    target_id,
                    relative_path,
                    row.target_path,
                    row.mode,
                    row.status,
                    row.synced_at,
                    row.last_error,
                    row.source_hash,
                ],
            )?;
            Ok(())
        };

        for (tool, rows) in by_tool {
            let spec = specs.get(&tool);
            let configured_primary = spec
                .and_then(|s| s.configured_skills_dir.as_deref())
                .map(str::trim)
                .filter(|dir| {
                    !dir.is_empty()
                        && rows
                            .iter()
                            .any(|r| strip_lexical_prefix(&r.target_path, dir).is_some())
                });
            let primary_root = if let Some(configured) = configured_primary {
                configured.to_string()
            } else {
                let first_vol = lexical_volume_key(&rows[0].target_path);
                let first_vol_paths: Vec<&str> = rows
                    .iter()
                    .filter(|r| lexical_volume_key(&r.target_path) == first_vol)
                    .map(|r| r.target_path.as_str())
                    .collect();
                derive_global_skills_dir(&tool, spec, &first_vol_paths)
            };
            let primary_target_id =
                ensure_global_deployment_target(conn, &tool, spec, &primary_root, now)?;
            seeded_tools.insert(tool.clone());

            let mut overflow_by_volume: BTreeMap<String, Vec<LegacyRow>> = BTreeMap::new();
            for row in rows {
                if strip_lexical_prefix(&row.target_path, &primary_root).is_some() {
                    insert_legacy_deployment(conn, &primary_target_id, &primary_root, &row)?;
                } else {
                    overflow_by_volume
                        .entry(lexical_volume_key(&row.target_path))
                        .or_default()
                        .push(row);
                }
            }

            // Bind any other-volume / out-of-root legacy rows to deterministic secondary
            // `global_agent` targets so `skills_dir + relative_path == target_path` holds
            // across all volumes (M5).
            for (_vol_key, mut group_rows) in overflow_by_volume {
                while !group_rows.is_empty() {
                    let group_paths: Vec<&str> =
                        group_rows.iter().map(|r| r.target_path.as_str()).collect();
                    let mut group_root = derive_global_skills_dir(&tool, spec, &group_paths);
                    let mut matched = Vec::new();
                    let mut remaining = Vec::new();
                    for row in group_rows {
                        if strip_lexical_prefix(&row.target_path, &group_root).is_some() {
                            matched.push(row);
                        } else {
                            remaining.push(row);
                        }
                    }
                    if matched.is_empty() {
                        let first = remaining.remove(0);
                        group_root = lexical_parent_and_leaf(&first.target_path).0;
                        matched.push(first);
                    }
                    let secondary_target_id = ensure_secondary_legacy_global_target(
                        conn,
                        &tool,
                        spec,
                        &group_root,
                        now,
                    )?;
                    for row in matched {
                        insert_legacy_deployment(conn, &secondary_target_id, &group_root, &row)?;
                    }
                    group_rows = remaining;
                }
            }
        }
    }

    // Seed configured custom tools and explicitly overridden global adapters whose
    // path is known from SQLite settings even when they have zero legacy rows.
    let mut configured_specs: Vec<(&str, &super::target_registry::GlobalToolSpec)> = specs
        .iter()
        .filter(|(tool, spec)| {
            !seeded_tools.contains(tool.as_str())
                && spec
                    .configured_skills_dir
                    .as_deref()
                    .is_some_and(|dir| !dir.trim().is_empty())
        })
        .map(|(tool, spec)| (tool.as_str(), spec))
        .collect();
    configured_specs.sort_by_key(|(tool, _)| *tool);
    for (tool, spec) in configured_specs {
        let configured_dir = spec.configured_skills_dir.as_deref().unwrap_or_default();
        ensure_global_deployment_target(conn, tool, Some(spec), configured_dir, now)?;
    }

    let has_projects: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'projects')",
        [],
        |row| row.get(0),
    )?;
    if has_projects {
        struct LinkedProjectRow {
            id: String,
            name: String,
            path: String,
            linked_agent_key: Option<String>,
            linked_agent_name: Option<String>,
            disabled_path: Option<String>,
            created_at: Option<i64>,
            updated_at: Option<i64>,
        }

        let linked_rows: Vec<LinkedProjectRow> = {
            let mut stmt = conn.prepare(
                "SELECT id, name, path, linked_agent_key, linked_agent_name,
                        disabled_path, created_at, updated_at
                 FROM projects
                 WHERE workspace_type = 'linked'
                 ORDER BY sort_order ASC, id ASC",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok(LinkedProjectRow {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    path: row.get(2)?,
                    linked_agent_key: row.get(3)?,
                    linked_agent_name: row.get(4)?,
                    disabled_path: row.get(5)?,
                    created_at: row.get(6)?,
                    updated_at: row.get(7)?,
                })
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };

        for row in linked_rows {
            let target_id = linked_workspace_target_id(&row.id);
            let agent_key = row
                .linked_agent_key
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| row.name.to_lowercase());
            let display_name = row
                .linked_agent_name
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(row.name);
            let normalized_dir = normalize_platform_dir_key(&row.path);
            let created_at = row.created_at.unwrap_or(now);
            let updated_at = row.updated_at.unwrap_or(created_at);

            conn.execute(
                "INSERT INTO deployment_targets (
                    id, kind, agent_key, instance_key, project_id, display_name,
                    skills_dir, normalized_skills_dir, disabled_dir, recursive_scan,
                    sync_mode_override, auto_link_identical, discovery_source,
                    enabled, hidden, created_at, updated_at
                 )
                 VALUES (?1, 'linked_workspace', ?2, NULL, ?3, ?4, ?5, ?6, ?7, 1, NULL, 0, 'linked', 1, 0, ?8, ?9)
                 ON CONFLICT(id) DO NOTHING",
                rusqlite::params![
                    target_id,
                    agent_key,
                    row.id,
                    display_name,
                    row.path,
                    normalized_dir,
                    row.disabled_path,
                    created_at,
                    updated_at,
                ],
            )?;
        }
    }

    Ok(())
}

/// v10 → v11: additive, strictly device-local ownership metadata (`owner_hint`,
/// `link_target`) on `target_entries`, plus retirement of stale legacy
/// `discovered_skills` rows (retaining the empty table for schema safety).
fn migrate_v10_to_v11(conn: &Connection) -> Result<()> {
    add_column_if_missing(conn, "target_entries", "owner_hint", "TEXT")?;
    add_column_if_missing(conn, "target_entries", "link_target", "TEXT")?;

    let has_discovered_skills: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'discovered_skills')",
        [],
        |row| row.get(0),
    )?;
    if has_discovered_skills {
        conn.execute("DELETE FROM discovered_skills", [])?;
    }

    Ok(())
}

/// v11 → v12: composable preset DAG (`preset_includes`), strictly device-local
/// preset-to-target bindings (`target_preset_bindings`) and per-target skill
/// exclusions (`target_preset_exclusions`), plus retirement of the legacy
/// single global `active_scenario` row (retaining the empty table for schema
/// safety and writing zero guessed bindings).
fn migrate_v11_to_v12(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS preset_includes (
            preset_id TEXT NOT NULL REFERENCES scenarios(id) ON DELETE CASCADE,
            included_preset_id TEXT NOT NULL REFERENCES scenarios(id) ON DELETE CASCADE,
            sort_order INTEGER NOT NULL DEFAULT 0,
            created_at INTEGER NOT NULL,
            PRIMARY KEY (preset_id, included_preset_id),
            CHECK (preset_id != included_preset_id)
        );
        CREATE INDEX IF NOT EXISTS idx_preset_includes_child
            ON preset_includes(included_preset_id);

        CREATE TABLE IF NOT EXISTS target_preset_bindings (
            target_id TEXT NOT NULL REFERENCES deployment_targets(id) ON DELETE CASCADE,
            preset_id TEXT NOT NULL REFERENCES scenarios(id) ON DELETE CASCADE,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL,
            PRIMARY KEY (target_id, preset_id)
        );
        CREATE INDEX IF NOT EXISTS idx_target_preset_bindings_preset
            ON target_preset_bindings(preset_id);

        CREATE TABLE IF NOT EXISTS target_preset_exclusions (
            target_id TEXT NOT NULL REFERENCES deployment_targets(id) ON DELETE CASCADE,
            skill_id TEXT NOT NULL REFERENCES skills(id) ON DELETE CASCADE,
            reason TEXT,
            created_at INTEGER NOT NULL,
            PRIMARY KEY (target_id, skill_id)
        );
        CREATE INDEX IF NOT EXISTS idx_target_preset_exclusions_skill
            ON target_preset_exclusions(skill_id);
        ",
    )?;

    let has_active_scenario: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'active_scenario')",
        [],
        |row| row.get(0),
    )?;
    if has_active_scenario {
        conn.execute("DELETE FROM active_scenario", [])?;
    }

    Ok(())
}

// ── Helpers ──

fn add_column_if_missing(
    conn: &Connection,
    table: &str,
    column: &str,
    definition: &str,
) -> Result<()> {
    // Validate identifiers to prevent SQL injection if call sites ever change.
    validate_identifier(table)?;
    validate_identifier(column)?;

    if !has_column(conn, table, column)? {
        conn.execute(
            &format!("ALTER TABLE {table} ADD COLUMN {column} {definition}"),
            [],
        )?;
    }
    Ok(())
}

fn validate_identifier(name: &str) -> Result<()> {
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        anyhow::bail!("Invalid SQL identifier: {}", name);
    }
    Ok(())
}

fn has_column(conn: &Connection, table: &str, column: &str) -> Result<bool> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let columns: Vec<String> = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(columns.iter().any(|name| name == column))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_fresh_database_migrates_to_latest() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys=ON;").unwrap();

        run_migrations(&conn).unwrap();

        let version: u32 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, LATEST_VERSION);

        // Verify tables exist
        let tables: Vec<String> = conn
            .prepare("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .filter_map(|r| r.ok())
            .collect();

        assert!(tables.contains(&"skills".to_string()));
        assert!(tables.contains(&"skill_targets".to_string()));
        assert!(tables.contains(&"scenarios".to_string()));
        assert!(tables.contains(&"projects".to_string()));
        assert!(tables.contains(&"skill_tags".to_string()));
        assert!(tables.contains(&"scenario_skill_tools".to_string()));
        assert!(tables.contains(&"audit_log".to_string()));
        assert!(tables.contains(&"deployment_targets".to_string()));
        assert!(tables.contains(&"deployments".to_string()));
        assert!(tables.contains(&"target_entries".to_string()));
        assert!(tables.contains(&"preset_includes".to_string()));
        assert!(tables.contains(&"target_preset_bindings".to_string()));
        assert!(tables.contains(&"target_preset_exclusions".to_string()));
    }

    #[test]
    fn test_idempotent_migration() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys=ON;").unwrap();

        run_migrations(&conn).unwrap();
        // Running again should be a no-op
        run_migrations(&conn).unwrap();

        let version: u32 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, LATEST_VERSION);
    }

    #[test]
    fn test_pre_migration_database_upgrades() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys=ON;").unwrap();

        // Simulate a pre-migration database: create skills table without newer columns
        conn.execute_batch(
            "
            CREATE TABLE skills (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                description TEXT,
                source_type TEXT NOT NULL,
                source_ref TEXT,
                source_revision TEXT,
                central_path TEXT NOT NULL UNIQUE,
                content_hash TEXT,
                enabled INTEGER DEFAULT 1,
                created_at INTEGER,
                updated_at INTEGER,
                status TEXT DEFAULT 'ok'
            );
            CREATE TABLE scenarios (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL UNIQUE,
                description TEXT,
                sort_order INTEGER DEFAULT 0,
                created_at INTEGER,
                updated_at INTEGER
            );
            ",
        )
        .unwrap();

        // user_version is 0 (default), so migration should run
        run_migrations(&conn).unwrap();

        // Verify new columns were added
        assert!(has_column(&conn, "skills", "source_ref_resolved").unwrap());
        assert!(has_column(&conn, "skills", "source_subpath").unwrap());
        assert!(has_column(&conn, "skills", "source_branch").unwrap());
        assert!(has_column(&conn, "skills", "remote_revision").unwrap());
        assert!(has_column(&conn, "skills", "update_status").unwrap());
        assert!(has_column(&conn, "skills", "last_checked_at").unwrap());
        assert!(has_column(&conn, "skills", "last_check_error").unwrap());
        assert!(has_column(&conn, "scenarios", "icon").unwrap());

        let version: u32 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, LATEST_VERSION);
    }

    #[test]
    fn test_v1_database_upgrades_to_v2() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys=ON;").unwrap();

        conn.execute_batch(
            "
            CREATE TABLE skills (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                description TEXT,
                source_type TEXT NOT NULL,
                source_ref TEXT,
                source_ref_resolved TEXT,
                source_subpath TEXT,
                source_branch TEXT,
                source_revision TEXT,
                remote_revision TEXT,
                central_path TEXT NOT NULL UNIQUE,
                content_hash TEXT,
                enabled INTEGER DEFAULT 1,
                created_at INTEGER,
                updated_at INTEGER,
                status TEXT DEFAULT 'ok',
                update_status TEXT DEFAULT 'unknown',
                last_checked_at INTEGER,
                last_check_error TEXT
            );
            CREATE TABLE scenarios (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL UNIQUE,
                description TEXT,
                icon TEXT,
                sort_order INTEGER DEFAULT 0,
                created_at INTEGER,
                updated_at INTEGER
            );
            CREATE TABLE scenario_skills (
                scenario_id TEXT NOT NULL REFERENCES scenarios(id) ON DELETE CASCADE,
                skill_id TEXT NOT NULL REFERENCES skills(id) ON DELETE CASCADE,
                added_at INTEGER,
                PRIMARY KEY(scenario_id, skill_id)
            );
            CREATE TABLE skill_targets (
                id TEXT PRIMARY KEY,
                skill_id TEXT NOT NULL REFERENCES skills(id) ON DELETE CASCADE,
                tool TEXT NOT NULL,
                target_path TEXT NOT NULL,
                mode TEXT NOT NULL,
                status TEXT DEFAULT 'ok',
                synced_at INTEGER,
                last_error TEXT,
                UNIQUE(skill_id, tool)
            );
            PRAGMA user_version = 1;
            ",
        )
        .unwrap();

        run_migrations(&conn).unwrap();
        assert!(has_column(&conn, "scenario_skill_tools", "enabled").unwrap());
        assert!(has_column(&conn, "skill_targets", "source_hash").unwrap());

        let version: u32 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, LATEST_VERSION);
    }

    #[test]
    fn orphaned_default_export_agents_setting_is_dropped() {
        let conn = Connection::open_in_memory().unwrap();
        // Arrive at v7 the way a real upgrading database does, then plant the
        // row that the removed UI used to write.
        conn.pragma_update(None, "user_version", 0).unwrap();
        run_migrations(&conn).unwrap();
        conn.pragma_update(None, "user_version", 7).unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO settings (key, value) VALUES ('project_default_export_agents', ?1)",
            ["[\"claude_code\",\"codex\"]"],
        )
        .unwrap();
        assert_eq!(count_setting(&conn), 1, "precondition: the row must exist, or this test proves nothing");

        run_migrations(&conn).unwrap();

        assert_eq!(count_setting(&conn), 0, "v7→v8 must delete the orphaned preference");
        // Unrelated settings must survive.
        conn.execute(
            "INSERT OR REPLACE INTO settings (key, value) VALUES ('theme', 'dark')",
            [],
        )
        .unwrap();
        run_migrations(&conn).unwrap();
        let theme: String = conn
            .query_row("SELECT value FROM settings WHERE key = 'theme'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(theme, "dark");
    }

    fn count_setting(conn: &Connection) -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM settings WHERE key = 'project_default_export_agents'",
            [],
            |r| r.get(0),
        )
        .unwrap()
    }

    #[test]
    fn test_newer_schema_rejected() {
        let conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "user_version", LATEST_VERSION + 1)
            .unwrap();

        let err = run_migrations(&conn).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("newer than this app supports"),
            "unexpected error: {msg}"
        );
    }

    #[test]
    fn v9_to_v10_backfills_nested_hermes_paths_and_linked_projects() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys=ON;").unwrap();

        // Build a realistic v9 database by stepping v0..v9 without v10.
        for version in 0..9 {
            migrate_step(&conn, version).unwrap();
        }
        conn.pragma_update(None, "user_version", 9).unwrap();

        conn.execute_batch(
            r#"
            INSERT INTO skills (id, name, source_type, central_path, enabled, created_at, updated_at, status)
            VALUES
                ('s-axolotl', 'axolotl', 'git', 'C:\center\axolotl', 1, 10, 10, 'ok'),
                ('s-visual', 'visual-artifact-pilots', 'local', 'C:\center\visual-artifact-pilots', 1, 10, 10, 'ok'),
                ('s-claude', 'grill-me', 'git', 'C:\center\grill-me', 1, 10, 10, 'ok');

            INSERT INTO skill_targets (id, skill_id, tool, target_path, mode, status, synced_at, source_hash)
            VALUES
                ('t-h1', 's-axolotl', 'hermes', 'C:\Users\me\AppData\Local\hermes\skills\mlops\evaluation\axolotl', 'symlink', 'ok', 100, 'h1'),
                ('t-h2', 's-visual', 'hermes', 'C:\Users\me\AppData\Local\hermes\skills\creative\visual-artifact-pilots', 'symlink', 'ok', 101, 'h2'),
                ('t-c1', 's-claude', 'claude_code', 'C:\Users\me\.claude\skills\grill-me', 'symlink', 'ok', 102, 'h3');

            INSERT INTO projects (id, name, path, workspace_type, linked_agent_key, linked_agent_name, disabled_path, sort_order, created_at, updated_at)
            VALUES
                ('p-proj', 'lingotorte', 'C:\workspace\lingotorte', 'project', NULL, NULL, NULL, 0, 50, 50),
                ('p-linked', 'WSL Hermes', '\\wsl.localhost\openclaw\home\openclaw\.hermes\skills', 'linked', 'wsl-hermes', 'WSL Hermes', '\\wsl.localhost\openclaw\home\openclaw\.hermes\skills-disabled', 1, 60, 60);
            "#,
        )
        .unwrap();

        run_migrations(&conn).unwrap();

        let version: u32 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, LATEST_VERSION);

        // Hermes root must be the skills root, never `...\mlops\evaluation`.
        let (hermes_dir, hermes_recursive, hermes_auto_link): (String, i32, i32) = conn
            .query_row(
                "SELECT skills_dir, recursive_scan, auto_link_identical
                 FROM deployment_targets WHERE id = 'global:hermes'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(hermes_dir, r"C:\Users\me\AppData\Local\hermes\skills");
        assert_eq!(hermes_recursive, 1);
        assert_eq!(hermes_auto_link, 0);

        // Nested relative paths are preserved verbatim with POSIX `/`.
        let axolotl_rel: String = conn
            .query_row(
                "SELECT relative_path FROM deployments WHERE skill_id = 's-axolotl' AND target_id = 'global:hermes'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(axolotl_rel, "mlops/evaluation/axolotl");

        let visual_rel: String = conn
            .query_row(
                "SELECT relative_path FROM deployments WHERE skill_id = 's-visual' AND target_id = 'global:hermes'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(visual_rel, "creative/visual-artifact-pilots");

        // Flat global tool backfilled cleanly.
        let (claude_dir, claude_rel): (String, String) = conn
            .query_row(
                "SELECT t.skills_dir, d.relative_path
                 FROM deployments d JOIN deployment_targets t ON t.id = d.target_id
                 WHERE d.skill_id = 's-claude'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(claude_dir, r"C:\Users\me\.claude\skills");
        assert_eq!(claude_rel, "grill-me");

        // Linked workspace backfilled; ordinary project waits for lazy reconcile.
        let linked_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM deployment_targets WHERE kind = 'linked_workspace' AND project_id = 'p-linked'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(linked_count, 1);
        let proj_target_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM deployment_targets WHERE project_id = 'p-proj'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(proj_target_count, 0);

        // Legacy skill_targets stays intact.
        let legacy_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM skill_targets", [], |row| row.get(0))
            .unwrap();
        assert_eq!(legacy_count, 3);

        // Re-running v9 -> v10 step is idempotent.
        migrate_v9_to_v10(&conn).unwrap();
        let dep_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM deployments", [], |row| row.get(0))
            .unwrap();
        assert_eq!(dep_count, 3);

        // Deleting a skill cascades its deployments.
        conn.execute("DELETE FROM skills WHERE id = 's-axolotl'", [])
            .unwrap();
        let remaining_axolotl: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM deployments WHERE skill_id = 's-axolotl'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(remaining_axolotl, 0);

        // Deleting a linked project cascades its deployment_target.
        conn.execute("DELETE FROM projects WHERE id = 'p-linked'", [])
            .unwrap();
        let remaining_linked: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM deployment_targets WHERE project_id = 'p-linked'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(remaining_linked, 0);
    }

    #[test]
    fn v9_to_v10_handles_single_nested_hermes_path_and_shared_global_root() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
        for version in 0..9 {
            migrate_step(&conn, version).unwrap();
        }
        conn.pragma_update(None, "user_version", 9).unwrap();

        conn.execute_batch(
            r#"
            INSERT INTO skills (id, name, source_type, central_path, enabled, created_at, updated_at, status)
            VALUES
                ('s-only', 'foo', 'local', 'C:\center\foo', 1, 10, 10, 'ok'),
                ('s-shared', 'shared', 'local', 'C:\center\shared', 1, 10, 10, 'ok');

            INSERT INTO skill_targets (id, skill_id, tool, target_path, mode, status, synced_at)
            VALUES
                ('t-h-only', 's-only', 'hermes', 'C:\Users\me\AppData\Local\hermes\skills\mlops\evaluation\foo', 'symlink', 'ok', 100),
                ('t-cline', 's-shared', 'cline', 'C:\Users\me\.agents\skills\shared', 'symlink', 'ok', 100),
                ('t-warp', 's-shared', 'warp', 'C:\Users\me\.agents\skills\shared', 'symlink', 'ok', 100);
            "#,
        )
        .unwrap();

        run_migrations(&conn).unwrap();

        let (skills_dir, rel): (String, String) = conn
            .query_row(
                "SELECT t.skills_dir, d.relative_path
                 FROM deployments d JOIN deployment_targets t ON t.id = d.target_id
                 WHERE d.skill_id = 's-only'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(skills_dir, r"C:\Users\me\AppData\Local\hermes\skills");
        assert_eq!(rel, "mlops/evaluation/foo");

        // Shared global root (cline + warp -> .agents/skills) preserves each reader's
        // own logical deployment_target while indexing both under the same normalized dir.
        let shared_targets: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM deployment_targets WHERE normalized_skills_dir = 'c:/users/me/.agents/skills'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(shared_targets, 2);
        let shared_deps: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM deployments WHERE skill_id = 's-shared'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(shared_deps, 2);
    }

    #[test]
    fn r1_codex10_migration_preserves_linked_workspace_sharing_global_root() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
        for version in 0..9 {
            migrate_step(&conn, version).unwrap();
        }
        conn.pragma_update(None, "user_version", 9).unwrap();

        conn.execute_batch(
            r#"
            INSERT INTO skills (id, name, source_type, central_path, enabled, created_at, updated_at, status)
            VALUES ('s1', 'demo', 'local', 'C:\center\demo', 1, 10, 10, 'ok');

            INSERT INTO skill_targets (id, skill_id, tool, target_path, mode, status, synced_at)
            VALUES ('t1', 's1', 'claude_code', 'C:\Users\me\.claude\skills\demo', 'symlink', 'ok', 100);

            INSERT INTO projects (id, name, path, workspace_type, linked_agent_key, linked_agent_name, disabled_path, sort_order, created_at, updated_at)
            VALUES ('p-linked', 'Claude Linked', 'C:\Users\me\.claude\skills', 'linked', 'claude_code', 'Claude Linked', NULL, 0, 50, 50);
            "#,
        )
        .unwrap();

        run_migrations(&conn).unwrap();

        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM deployment_targets WHERE id IN ('global:claude_code', 'linked:p-linked')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 2);
    }

    #[test]
    fn r1_codex14_migration_derives_matching_ancestor_and_seeds_configured_zero_row_tools() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
        for version in 0..9 {
            migrate_step(&conn, version).unwrap();
        }
        conn.pragma_update(None, "user_version", 9).unwrap();

        conn.execute_batch(
            r#"
            INSERT INTO skills (id, name, source_type, central_path, enabled, created_at, updated_at, status)
            VALUES ('s-h', 'axolotl', 'local', 'C:\center\axolotl', 1, 10, 10, 'ok');

            INSERT INTO settings (key, value) VALUES
                ('custom_tool_paths', '{"hermes":"C:\\moved\\hermes\\skills","codex":"C:\\custom\\codex\\skills"}'),
                ('custom_tools', '[{"key":"freehand","display_name":"Freehand","skills_dir":"C:\\custom\\freehand\\skills","project_relative_skills_dir":".freehand/skills"}]');

            INSERT INTO skill_targets (id, skill_id, tool, target_path, mode, status, synced_at)
            VALUES ('t-h', 's-h', 'hermes', 'C:\old\hermes\skills\mlops\axolotl', 'symlink', 'ok', 100);
            "#,
        )
        .unwrap();

        run_migrations(&conn).unwrap();

        // Configured path did NOT match legacy target_path, so migration derived the actual ancestor root.
        let (hermes_root, hermes_rel): (String, String) = conn
            .query_row(
                "SELECT t.skills_dir, d.relative_path
                 FROM deployments d JOIN deployment_targets t ON t.id = d.target_id
                 WHERE d.skill_id = 's-h' AND t.id = 'global:hermes'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(hermes_root, r"C:\old\hermes\skills");
        assert_eq!(hermes_rel, "mlops/axolotl");

        // Configured override (`codex`) and custom tool (`freehand`) with zero legacy rows were seeded.
        let codex_dir: String = conn
            .query_row(
                "SELECT skills_dir FROM deployment_targets WHERE id = 'global:codex'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(codex_dir, r"C:\custom\codex\skills");

        let freehand_dir: String = conn
            .query_row(
                "SELECT skills_dir FROM deployment_targets WHERE id = 'global:freehand'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(freehand_dir, r"C:\custom\freehand\skills");
    }

    #[test]
    fn r2_m5_multi_volume_legacy_rows_reconstruct_exact_physical_paths() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
        for version in 0..9 {
            migrate_step(&conn, version).unwrap();
        }
        conn.pragma_update(None, "user_version", 9).unwrap();

        conn.execute_batch(
            r#"
            INSERT INTO skills (id, name, source_type, central_path, enabled, created_at, updated_at, status)
            VALUES
                ('s-one', 'one', 'local', 'C:\center\one', 1, 10, 10, 'ok'),
                ('s-two', 'two', 'local', 'C:\center\two', 1, 10, 10, 'ok');

            INSERT INTO skill_targets (id, skill_id, tool, target_path, mode, status, synced_at)
            VALUES
                ('t-1', 's-one', 'claude_code', 'C:/old/skills/one', 'symlink', 'ok', 100),
                ('t-2', 's-two', 'claude_code', 'D:/new/skills/two', 'symlink', 'ok', 200);
            "#,
        )
        .unwrap();

        run_migrations(&conn).unwrap();

        let mut stmt = conn
            .prepare(
                "SELECT d.skill_id, t.id, t.kind, t.agent_key, t.instance_key,
                        t.skills_dir, d.relative_path, d.target_path
                 FROM deployments d
                 JOIN deployment_targets t ON t.id = d.target_id
                 ORDER BY d.skill_id ASC",
            )
            .unwrap();
        let rows: Vec<(String, String, String, String, Option<String>, String, String, String)> = stmt
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                ))
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();

        assert_eq!(rows.len(), 2);
        for (skill_id, target_id, kind, agent_key, instance_key, skills_dir, rel, target_path) in
            &rows
        {
            assert_eq!(kind, "global_agent");
            assert_eq!(agent_key, "claude_code");
            let reconstructed = format!(
                "{}/{}",
                skills_dir.trim_end_matches(['/', '\\']),
                rel.trim_start_matches(['/', '\\'])
            );
            assert!(
                super::super::target_registry::same_platform_path(&reconstructed, target_path),
                "reconstructed {reconstructed} != recorded {target_path} for {skill_id} ({target_id})"
            );
            if skill_id == "s-one" {
                assert_eq!(target_id, "global:claude_code");
                assert!(instance_key.is_none());
            } else {
                assert!(target_id.starts_with("global:claude_code:legacy:"));
                assert!(instance_key
                    .as_deref()
                    .is_some_and(|k| k.starts_with("legacy:")));
            }
        }

        // Deleting the secondary legacy deployment via `delete_global_target_deployment`
        // must remove the row bound to the secondary `global_agent` target too.
        super::super::target_registry::delete_global_target_deployment(
            &conn,
            "s-two",
            "claude_code",
        )
        .unwrap();
        let remaining: i64 = conn
            .query_row("SELECT COUNT(*) FROM deployments", [], |row| row.get(0))
            .unwrap();
        assert_eq!(remaining, 1);
    }

    #[test]
    fn v10_to_v11_adds_owner_columns_preserves_rows_and_clears_discovered_skills() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys=ON;").unwrap();

        for version in 0..10 {
            migrate_step(&conn, version).unwrap();
        }
        conn.pragma_update(None, "user_version", 10).unwrap();

        assert!(!has_column(&conn, "target_entries", "owner_hint").unwrap());
        assert!(!has_column(&conn, "target_entries", "link_target").unwrap());

        conn.execute_batch(
            r#"
            INSERT INTO skills (id, name, source_type, central_path, enabled, created_at, updated_at, status)
            VALUES ('s-1', 'demo', 'local', 'C:\center\demo', 1, 10, 10, 'ok');

            INSERT INTO deployment_targets (
                id, kind, agent_key, instance_key, project_id, display_name,
                skills_dir, normalized_skills_dir, disabled_dir, recursive_scan,
                sync_mode_override, auto_link_identical, discovery_source,
                enabled, hidden, created_at, updated_at
            ) VALUES (
                'global:claude_code', 'global_agent', 'claude_code', NULL, NULL, 'Claude Code',
                'C:\Users\me\.claude\skills', 'c:/users/me/.claude/skills', NULL, 0,
                NULL, 0, 'builtin', 1, 0, 10, 10
            );

            INSERT INTO deployments (
                id, skill_id, target_id, relative_path, target_path, mode,
                enabled, status, synced_at
            ) VALUES (
                'dep-1', 's-1', 'global:claude_code', 'demo', 'C:\Users\me\.claude\skills\demo',
                'symlink', 1, 'ok', 100
            );

            INSERT INTO target_entries (
                id, target_id, relative_path, found_path, frontmatter_name, fingerprint,
                ownership_class, matched_skill_id, user_disposition, first_seen_at, last_seen_at
            ) VALUES (
                'entry-1', 'global:claude_code', 'local-skill', 'C:\Users\me\.claude\skills\local-skill',
                'local-skill', 'fp-1', 'agent_authored', NULL, 'inbox', 50, 60
            );

            INSERT INTO discovered_skills (id, tool, found_path, name_guess, fingerprint, found_at)
            VALUES
                ('disc-1', 'openclaw', 'C:\Users\me\.openclaw\skills\stale-a', 'stale-a', 'fp-a', 10),
                ('disc-2', 'pi', 'C:\Users\me\.pi\agent\skills\stale-b', 'stale-b', 'fp-b', 20);
            "#,
        )
        .unwrap();

        run_migrations(&conn).unwrap();

        let version: u32 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, LATEST_VERSION);
        assert!(has_column(&conn, "target_entries", "owner_hint").unwrap());
        assert!(has_column(&conn, "target_entries", "link_target").unwrap());

        // Existing v10 rows stay intact with NULL owner_hint and link_target.
        let target_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM deployment_targets", [], |r| r.get(0))
            .unwrap();
        let dep_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM deployments", [], |r| r.get(0))
            .unwrap();
        assert_eq!(target_count, 1);
        assert_eq!(dep_count, 1);

        let (rel, owner_hint, link_target): (String, Option<String>, Option<String>) = conn
            .query_row(
                "SELECT relative_path, owner_hint, link_target FROM target_entries WHERE id = 'entry-1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(rel, "local-skill");
        assert_eq!(owner_hint, None);
        assert_eq!(link_target, None);

        // Stale discovered_skills rows cleared while table remains present.
        let disc_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM discovered_skills", [], |r| r.get(0))
            .unwrap();
        assert_eq!(disc_count, 0);

        // Re-running v10 -> v11 directly is idempotent when columns already exist.
        migrate_v10_to_v11(&conn).unwrap();
        run_migrations(&conn).unwrap();
        let version_after: u32 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version_after, LATEST_VERSION);
    }

    #[test]
    fn v11_to_v12_adds_preset_composition_and_binding_tables_clears_active_and_cascades() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys=ON;").unwrap();

        for version in 0..11 {
            migrate_step(&conn, version).unwrap();
        }
        conn.pragma_update(None, "user_version", 11).unwrap();

        conn.execute_batch(
            r#"
            INSERT INTO skills (id, name, source_type, central_path, enabled, created_at, updated_at, status)
            VALUES ('s-1', 'demo', 'local', 'C:\center\demo', 1, 10, 10, 'ok');

            INSERT INTO scenarios (id, name, description, icon, sort_order, created_at, updated_at)
            VALUES
                ('p-core', 'Core', NULL, NULL, 0, 10, 10),
                ('p-child', 'Child', NULL, NULL, 1, 10, 10);

            INSERT INTO scenario_skills (scenario_id, skill_id, added_at, sort_order)
            VALUES ('p-core', 's-1', 10, 0);

            INSERT INTO active_scenario (key, scenario_id) VALUES ('current', 'p-core');

            INSERT INTO deployment_targets (
                id, kind, agent_key, instance_key, project_id, display_name,
                skills_dir, normalized_skills_dir, disabled_dir, recursive_scan,
                sync_mode_override, auto_link_identical, discovery_source,
                enabled, hidden, created_at, updated_at
            ) VALUES (
                'global:codex', 'global_agent', 'codex', NULL, NULL, 'Codex',
                'C:\Users\me\.codex\skills', 'c:/users/me/.codex/skills', NULL, 0,
                NULL, 0, 'builtin', 1, 0, 10, 10
            );

            INSERT INTO deployments (
                id, skill_id, target_id, relative_path, target_path, mode,
                enabled, status, synced_at
            ) VALUES (
                'dep-1', 's-1', 'global:codex', 'demo', 'C:\Users\me\.codex\skills\demo',
                'symlink', 1, 'ok', 100
            );
            "#,
        )
        .unwrap();

        run_migrations(&conn).unwrap();

        let version: u32 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, 12);

        // Legacy active_scenario cleared; zero guessed bindings written; existing data intact.
        let active_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM active_scenario", [], |r| r.get(0))
            .unwrap();
        let binding_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM target_preset_bindings", [], |r| r.get(0))
            .unwrap();
        let dep_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM deployments", [], |r| r.get(0))
            .unwrap();
        assert_eq!(active_count, 0);
        assert_eq!(binding_count, 0);
        assert_eq!(dep_count, 1);

        // Self-include violates CHECK constraint.
        assert!(conn
            .execute(
                "INSERT INTO preset_includes (preset_id, included_preset_id, sort_order, created_at)
                 VALUES ('p-core', 'p-core', 0, 20)",
                [],
            )
            .is_err());

        // Valid include, binding, and exclusion cascade properly on parent delete.
        conn.execute_batch(
            "INSERT INTO preset_includes (preset_id, included_preset_id, sort_order, created_at)
             VALUES ('p-child', 'p-core', 0, 20);
             INSERT INTO target_preset_bindings (target_id, preset_id, created_at, updated_at)
             VALUES ('global:codex', 'p-child', 20, 20);
             INSERT INTO target_preset_exclusions (target_id, skill_id, reason, created_at)
             VALUES ('global:codex', 's-1', 'intentional', 20);",
        )
        .unwrap();

        conn.execute("DELETE FROM scenarios WHERE id = 'p-core'", [])
            .unwrap();
        let inc_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM preset_includes", [], |r| r.get(0))
            .unwrap();
        assert_eq!(inc_count, 0);

        conn.execute("DELETE FROM deployment_targets WHERE id = 'global:codex'", [])
            .unwrap();
        let b_after: i64 = conn
            .query_row("SELECT COUNT(*) FROM target_preset_bindings", [], |r| r.get(0))
            .unwrap();
        let e_after: i64 = conn
            .query_row("SELECT COUNT(*) FROM target_preset_exclusions", [], |r| r.get(0))
            .unwrap();
        assert_eq!(b_after, 0);
        assert_eq!(e_after, 0);

        // Idempotent re-run.
        migrate_v11_to_v12(&conn).unwrap();
        run_migrations(&conn).unwrap();
    }
}
