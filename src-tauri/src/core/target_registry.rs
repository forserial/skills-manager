use anyhow::{bail, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

use super::skill_store::{SkillStore, SkillTargetRecord};
use super::tool_adapters::{self, CustomToolDef};

/// Classification of a skill deployment root on this machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetKind {
    GlobalAgent,
    AgentInstance,
    ProjectDir,
    LinkedWorkspace,
}

impl TargetKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::GlobalAgent => "global_agent",
            Self::AgentInstance => "agent_instance",
            Self::ProjectDir => "project_dir",
            Self::LinkedWorkspace => "linked_workspace",
        }
    }

    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "global_agent" => Ok(Self::GlobalAgent),
            "agent_instance" => Ok(Self::AgentInstance),
            "project_dir" => Ok(Self::ProjectDir),
            "linked_workspace" => Ok(Self::LinkedWorkspace),
            other => bail!("Unknown deployment target kind: {other}"),
        }
    }
}

/// Ownership classification for unmanaged entries discovered inside a target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OwnershipClass {
    AgentAuthored,
    VendorBundled,
    VendorBundledEdited,
    ThirdParty,
    Archived,
    Stray,
    LibraryMatch,
    LibraryDiverged,
}

impl OwnershipClass {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::AgentAuthored => "agent_authored",
            Self::VendorBundled => "vendor_bundled",
            Self::VendorBundledEdited => "vendor_bundled_edited",
            Self::ThirdParty => "third_party",
            Self::Archived => "archived",
            Self::Stray => "stray",
            Self::LibraryMatch => "library_match",
            Self::LibraryDiverged => "library_diverged",
        }
    }

    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "agent_authored" => Ok(Self::AgentAuthored),
            "vendor_bundled" => Ok(Self::VendorBundled),
            "vendor_bundled_edited" => Ok(Self::VendorBundledEdited),
            "third_party" => Ok(Self::ThirdParty),
            "archived" => Ok(Self::Archived),
            "stray" => Ok(Self::Stray),
            "library_match" => Ok(Self::LibraryMatch),
            "library_diverged" => Ok(Self::LibraryDiverged),
            other => bail!("Unknown target entry ownership class: {other}"),
        }
    }
}

/// User review disposition for an unmanaged target entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UserDisposition {
    Inbox,
    Ignored,
    ExternalOwned,
}

impl UserDisposition {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Inbox => "inbox",
            Self::Ignored => "ignored",
            Self::ExternalOwned => "external_owned",
        }
    }

    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "inbox" => Ok(Self::Inbox),
            "ignored" => Ok(Self::Ignored),
            "external_owned" => Ok(Self::ExternalOwned),
            other => bail!("Unknown target entry user disposition: {other}"),
        }
    }
}

/// Device-local skill deployment root (global agent, Hermes profile/WSL instance,
/// project skill directory, or linked workspace).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeploymentTargetRecord {
    pub id: String,
    pub kind: TargetKind,
    pub agent_key: String,
    pub instance_key: Option<String>,
    pub project_id: Option<String>,
    pub display_name: String,
    pub skills_dir: String,
    pub disabled_dir: Option<String>,
    pub recursive_scan: bool,
    pub sync_mode_override: Option<String>,
    /// Opt-in toggle (Owner Decision #2): auto-convert byte-identical non-bundled
    /// copies into symlinks for this target. Defaults to `false`.
    pub auto_link_identical: bool,
    pub discovery_source: String,
    pub enabled: bool,
    pub hidden: bool,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Tracked deployment of a managed library skill into a `DeploymentTargetRecord`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeploymentRecord {
    pub id: String,
    pub skill_id: String,
    pub target_id: String,
    /// Normalized POSIX `/` relative path beneath the target's skills_dir.
    pub relative_path: String,
    pub target_path: String,
    pub mode: String,
    pub enabled: bool,
    pub status: String,
    pub synced_at: Option<i64>,
    pub last_error: Option<String>,
    pub source_hash: Option<String>,
    pub deployed_tree_oid: Option<String>,
}

/// Denormalized deployment projection returned in batched queries for UI/CLI views.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillDeploymentProjection {
    pub id: String,
    pub skill_id: String,
    pub target_id: String,
    pub target_kind: TargetKind,
    pub agent_key: String,
    pub instance_key: Option<String>,
    pub display_name: String,
    pub project_id: Option<String>,
    pub project_name: Option<String>,
    pub relative_path: String,
    pub target_path: String,
    pub mode: String,
    pub enabled: bool,
    pub status: String,
    pub synced_at: Option<i64>,
}

/// Unmanaged entry discovered inside a deployment target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetEntryRecord {
    pub id: String,
    pub target_id: String,
    pub relative_path: String,
    pub found_path: String,
    pub frontmatter_name: Option<String>,
    pub fingerprint: Option<String>,
    pub ownership_class: OwnershipClass,
    pub matched_skill_id: Option<String>,
    pub user_disposition: UserDisposition,
    pub first_seen_at: i64,
    pub last_seen_at: i64,
}

/// Pure DB-backed metadata about a global tool used when deriving `deployment_targets`
/// without touching the live filesystem or calling `dirs::home_dir()`.
#[derive(Debug, Clone)]
pub(crate) struct GlobalToolSpec {
    pub display_name: String,
    pub relative_skills_dir: Option<String>,
    pub configured_skills_dir: Option<String>,
    pub recursive_scan: bool,
    pub is_custom: bool,
    pub enabled: bool,
}

/// Load global tool metadata purely from the SQLite `settings` table and static
/// built-in adapter definitions (zero filesystem I/O).
pub(crate) fn load_global_tool_specs(conn: &Connection) -> Result<HashMap<String, GlobalToolSpec>> {
    let has_settings: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'settings')",
        [],
        |row| row.get(0),
    )?;

    let read_setting = |key: &str| -> Option<String> {
        if !has_settings {
            return None;
        }
        conn.query_row(
            "SELECT value FROM settings WHERE key = ?1",
            params![key],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .ok()
        .flatten()
    };

    let custom_paths: HashMap<String, String> = read_setting("custom_tool_paths")
        .and_then(|v| serde_json::from_str(&v).ok())
        .unwrap_or_default();
    let custom_tools: Vec<CustomToolDef> = read_setting("custom_tools")
        .and_then(|v| serde_json::from_str(&v).ok())
        .unwrap_or_default();
    let disabled_tools: Vec<String> = read_setting("disabled_tools")
        .and_then(|v| serde_json::from_str(&v).ok())
        .unwrap_or_default();

    let mut specs = HashMap::new();
    for adapter in tool_adapters::default_tool_adapters() {
        let configured_skills_dir = custom_paths.get(&adapter.key).cloned();
        let enabled = !disabled_tools.contains(&adapter.key);
        specs.insert(
            adapter.key.clone(),
            GlobalToolSpec {
                display_name: adapter.display_name,
                relative_skills_dir: Some(adapter.relative_skills_dir),
                configured_skills_dir,
                recursive_scan: adapter.recursive_scan,
                is_custom: false,
                enabled,
            },
        );
    }

    for custom in custom_tools {
        if specs.contains_key(&custom.key) {
            continue;
        }
        let enabled = !disabled_tools.contains(&custom.key);
        specs.insert(
            custom.key,
            GlobalToolSpec {
                display_name: custom.display_name,
                relative_skills_dir: custom.project_relative_skills_dir,
                configured_skills_dir: Some(custom.skills_dir),
                recursive_scan: false,
                is_custom: true,
                enabled,
            },
        );
    }

    Ok(specs)
}

/// Normalize a relative path to POSIX `/` separators with no leading or trailing slashes.
pub fn normalize_relative_path(path: &str) -> String {
    path.replace('\\', "/")
        .trim_matches('/')
        .split('/')
        .filter(|segment| !segment.is_empty() && *segment != ".")
        .collect::<Vec<_>>()
        .join("/")
}

/// Split an absolute or relative path into `(prefix, segments, separator)` purely
/// lexically so Windows, UNC, and POSIX paths work identically on any host OS.
fn split_lexical_path(raw: &str) -> (String, Vec<String>, char) {
    let sep = if raw.contains('\\') && !raw.starts_with('/') {
        '\\'
    } else {
        '/'
    };
    let trimmed = raw.trim_end_matches(['/', '\\']);

    if let Some(rest) = trimmed.strip_prefix(r"\\") {
        let parts: Vec<&str> = rest.split(['\\', '/']).filter(|s| !s.is_empty()).collect();
        if parts.len() >= 2 {
            let prefix = format!(r"\\{}\{}", parts[0], parts[1]);
            let segments = parts[2..].iter().map(|s| s.to_string()).collect();
            return (prefix, segments, '\\');
        }
    }

    let bytes = trimmed.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let drive = &trimmed[..2];
        let rest = trimmed[2..].trim_start_matches(['\\', '/']);
        let prefix = format!("{drive}{sep}");
        let segments = rest
            .split(['\\', '/'])
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .collect();
        return (prefix, segments, sep);
    }

    if let Some(rest) = trimmed.strip_prefix('/') {
        let segments = rest
            .split('/')
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .collect();
        return ("/".to_string(), segments, '/');
    }

    let segments = trimmed
        .split(['\\', '/'])
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect();
    (String::new(), segments, sep)
}

fn join_lexical_path(prefix: &str, segments: &[String], sep: char) -> String {
    if segments.is_empty() {
        return prefix.to_string();
    }
    let joined = segments.join(&sep.to_string());
    if prefix.is_empty() {
        joined
    } else if prefix.ends_with(['/', '\\']) {
        format!("{prefix}{joined}")
    } else {
        format!("{prefix}{sep}{joined}")
    }
}

fn segments_equal(a: &str, b: &str, case_insensitive: bool) -> bool {
    if case_insensitive {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

/// If `target_path` lies strictly beneath `root_dir`, return its normalized POSIX
/// relative path. Works purely lexically across Windows, UNC, and POSIX paths.
pub(crate) fn strip_lexical_prefix(target_path: &str, root_dir: &str) -> Option<String> {
    let (t_prefix, t_segs, _) = split_lexical_path(target_path);
    let (r_prefix, r_segs, _) = split_lexical_path(root_dir);
    let case_insensitive = t_prefix.starts_with(r"\\")
        || r_prefix.starts_with(r"\\")
        || (t_prefix.len() >= 2 && t_prefix.as_bytes()[1] == b':');

    let prefix_matches = if case_insensitive {
        t_prefix
            .replace('/', "\\")
            .eq_ignore_ascii_case(&r_prefix.replace('/', "\\"))
    } else {
        t_prefix == r_prefix
    };
    if !prefix_matches || t_segs.len() <= r_segs.len() {
        return None;
    }

    let all_match = r_segs
        .iter()
        .zip(&t_segs)
        .all(|(r, t)| segments_equal(r, t, case_insensitive));
    if !all_match {
        return None;
    }

    Some(t_segs[r_segs.len()..].join("/"))
}

fn lexical_parent_and_leaf(path: &str) -> (String, String) {
    let (prefix, segments, sep) = split_lexical_path(path);
    if segments.is_empty() {
        return (path.to_string(), "unknown".to_string());
    }
    let leaf = segments[segments.len() - 1].clone();
    let parent = join_lexical_path(&prefix, &segments[..segments.len() - 1], sep);
    (parent, leaf)
}

/// Match an explicit suffix like `[".hermes", "skills"]` or `["hermes", "skills"]`
/// inside the parent chain of `target_path`, returning the matched root directory.
fn match_ancestor_suffix(target_path: &str, suffix: &[&str]) -> Option<String> {
    if suffix.is_empty() {
        return None;
    }
    let (prefix, segments, sep) = split_lexical_path(target_path);
    if segments.len() <= suffix.len() {
        return None;
    }
    let case_insensitive = sep == '\\';
    let max_end = segments.len() - 1; // leaf skill dir must remain after the root
    for end in (suffix.len()..=max_end).rev() {
        let start = end - suffix.len();
        let matches = segments[start..end]
            .iter()
            .zip(suffix)
            .all(|(seg, expected)| segments_equal(seg, expected, case_insensitive));
        if matches {
            return Some(join_lexical_path(&prefix, &segments[..end], sep));
        }
    }
    None
}

/// Derive a tool's `skills_dir` root from its spec and observed `target_path`s
/// purely lexically (zero filesystem I/O).
///
/// Handles flat roots, configured overrides, and nested recursive roots (such as
/// Hermes's `%LOCALAPPDATA%\hermes\skills\mlops\evaluation\foo` or
/// `~/.hermes/skills/creative/visual-artifact-pilots`) without truncating a nested
/// category directory into the root.
pub(crate) fn derive_global_skills_dir(
    tool: &str,
    spec: Option<&GlobalToolSpec>,
    target_paths: &[&str],
) -> String {
    if let Some(configured) = spec.and_then(|s| s.configured_skills_dir.as_deref()) {
        let trimmed = configured.trim();
        if !trimmed.is_empty() {
            return trimmed.trim_end_matches(['/', '\\']).to_string();
        }
    }

    let recursive = spec.is_some_and(|s| s.recursive_scan) || tool == "hermes";

    if let Some(rel) = spec.and_then(|s| s.relative_skills_dir.as_deref()) {
        let rel_segments: Vec<&str> = rel.split(['/', '\\']).filter(|s| !s.is_empty()).collect();
        for path in target_paths {
            if let Some(root) = match_ancestor_suffix(path, &rel_segments) {
                return root;
            }
        }
        // Windows Hermes defaults to `%LOCALAPPDATA%\hermes\skills` (no leading dot).
        if let Some(first) = rel_segments.first().and_then(|s| s.strip_prefix('.')) {
            let mut dotless = vec![first];
            dotless.extend_from_slice(&rel_segments[1..]);
            for path in target_paths {
                if let Some(root) = match_ancestor_suffix(path, &dotless) {
                    return root;
                }
            }
        }
    }

    if recursive {
        for path in target_paths {
            if let Some(root) = match_ancestor_suffix(path, &[tool, "skills"]) {
                return root;
            }
        }
        for path in target_paths {
            if let Some(root) = match_ancestor_suffix(path, &["skills"]) {
                return root;
            }
        }
        if target_paths.len() > 1 {
            if let Some(common) = longest_common_parent_dir(target_paths) {
                return common;
            }
        }
    }

    target_paths
        .first()
        .map(|first| lexical_parent_and_leaf(first).0)
        .unwrap_or_default()
}

fn longest_common_parent_dir(paths: &[&str]) -> Option<String> {
    let first = *paths.first()?;
    let (prefix, first_segs, sep) = split_lexical_path(first);
    if first_segs.len() < 2 {
        return None;
    }
    let case_insensitive = sep == '\\';
    let mut common_len = first_segs.len() - 1;

    for path in &paths[1..] {
        let (other_prefix, other_segs, _) = split_lexical_path(path);
        let prefix_same = if case_insensitive {
            prefix
                .replace('/', "\\")
                .eq_ignore_ascii_case(&other_prefix.replace('/', "\\"))
        } else {
            prefix == other_prefix
        };
        if !prefix_same || other_segs.len() < 2 {
            return None;
        }
        let max = common_len.min(other_segs.len() - 1);
        let mut matched = 0;
        while matched < max
            && segments_equal(&first_segs[matched], &other_segs[matched], case_insensitive)
        {
            matched += 1;
        }
        common_len = matched;
    }

    if common_len == 0 {
        return None;
    }
    Some(join_lexical_path(&prefix, &first_segs[..common_len], sep))
}

/// Compute the normalized POSIX `relative_path` of `target_path` under `skills_dir`.
/// Falls back to the leaf directory name if `target_path` lies outside `skills_dir`.
pub(crate) fn derive_relative_path(skills_dir: &str, target_path: &str) -> String {
    if !skills_dir.is_empty() {
        if let Some(rel) = strip_lexical_prefix(target_path, skills_dir) {
            let normalized = normalize_relative_path(&rel);
            if !normalized.is_empty() {
                return normalized;
            }
        }
    }
    let (_, leaf) = lexical_parent_and_leaf(target_path);
    normalize_relative_path(&leaf)
}

/// Deterministic `deployment_targets.id` for a global agent target.
pub fn global_target_id(agent_key: &str) -> String {
    format!("global:{agent_key}")
}

/// Deterministic `deployment_targets.id` for a project skills directory target.
pub fn project_dir_target_id(project_id: &str, relative_skills_dir: &str) -> String {
    format!(
        "project:{project_id}:{}",
        normalize_relative_path(relative_skills_dir)
    )
}

/// Deterministic `deployment_targets.id` for a linked workspace target.
pub fn linked_workspace_target_id(project_id: &str) -> String {
    format!("linked:{project_id}")
}

/// Ensure a `deployment_targets` row exists for a global agent tool and upsert
/// the corresponding `deployments` row inside an active SQLite transaction.
pub(crate) fn sync_global_target_deployment(
    conn: &Connection,
    target: &SkillTargetRecord,
    previous_target_path: Option<&str>,
    specs: &HashMap<String, GlobalToolSpec>,
    now: i64,
) -> Result<()> {
    let spec = specs.get(&target.tool);
    let skills_dir = derive_global_skills_dir(&target.tool, spec, &[target.target_path.as_str()]);
    let target_id = ensure_global_deployment_target(conn, &target.tool, spec, &skills_dir, now)?;
    let relative_path = derive_relative_path(&skills_dir, &target.target_path);

    if let Some(old_path) = previous_target_path {
        if old_path != target.target_path {
            let still_referenced: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM skill_targets WHERE skill_id = ?1 AND target_path = ?2 AND tool != ?3)",
                params![target.skill_id, old_path, target.tool],
                |row| row.get(0),
            )?;
            if !still_referenced {
                conn.execute(
                    "DELETE FROM deployments
                     WHERE skill_id = ?1 AND target_path = ?2
                       AND target_id IN (SELECT id FROM deployment_targets WHERE kind = 'global_agent')",
                    params![target.skill_id, old_path],
                )?;
            }
        }
    }

    upsert_deployment_in_conn(
        conn,
        &DeploymentRecord {
            id: target.id.clone(),
            skill_id: target.skill_id.clone(),
            target_id,
            relative_path,
            target_path: target.target_path.clone(),
            mode: target.mode.clone(),
            enabled: true,
            status: target.status.clone(),
            synced_at: target.synced_at,
            last_error: target.last_error.clone(),
            source_hash: target.source_hash.clone(),
            deployed_tree_oid: None,
        },
        false,
    )?;

    Ok(())
}

pub(crate) fn ensure_global_deployment_target(
    conn: &Connection,
    tool: &str,
    spec: Option<&GlobalToolSpec>,
    skills_dir: &str,
    now: i64,
) -> Result<String> {
    if let Some(existing_id) = conn
        .query_row(
            "SELECT id FROM deployment_targets WHERE skills_dir = ?1",
            params![skills_dir],
            |row| row.get::<_, String>(0),
        )
        .optional()?
    {
        return Ok(existing_id);
    }

    let id = global_target_id(tool);
    if conn
        .query_row(
            "SELECT id FROM deployment_targets WHERE id = ?1",
            params![id],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .is_some()
    {
        if !skills_dir.is_empty() {
            conn.execute(
                "UPDATE deployment_targets SET skills_dir = ?1, updated_at = ?2 WHERE id = ?3",
                params![skills_dir, now, id],
            )?;
        }
        return Ok(id);
    }

    let display_name = spec
        .map(|s| s.display_name.as_str())
        .unwrap_or(tool);
    let recursive_scan = spec.is_some_and(|s| s.recursive_scan) || tool == "hermes";
    let discovery_source = if spec.is_some_and(|s| s.is_custom) {
        "custom_tool"
    } else {
        "builtin"
    };
    let enabled = spec.map(|s| s.enabled).unwrap_or(true);
    let effective_skills_dir = if skills_dir.is_empty() {
        format!("global://{tool}")
    } else {
        skills_dir.to_string()
    };

    conn.execute(
        "INSERT INTO deployment_targets (
            id, kind, agent_key, instance_key, project_id, display_name, skills_dir, disabled_dir,
            recursive_scan, sync_mode_override, auto_link_identical, discovery_source,
            enabled, hidden, created_at, updated_at
         )
         VALUES (?1, 'global_agent', ?2, NULL, NULL, ?3, ?4, NULL, ?5, NULL, 0, ?6, ?7, 0, ?8, ?8)",
        params![
            id,
            tool,
            display_name,
            effective_skills_dir,
            i32::from(recursive_scan),
            discovery_source,
            i32::from(enabled),
            now,
        ],
    )?;
    Ok(id)
}

pub(crate) fn delete_global_target_deployment(
    conn: &Connection,
    skill_id: &str,
    target_path: &str,
) -> Result<()> {
    let still_referenced: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM skill_targets WHERE skill_id = ?1 AND target_path = ?2)",
        params![skill_id, target_path],
        |row| row.get(0),
    )?;
    if still_referenced {
        return Ok(());
    }

    conn.execute(
        "DELETE FROM deployments
         WHERE skill_id = ?1 AND target_path = ?2
           AND target_id IN (SELECT id FROM deployment_targets WHERE kind = 'global_agent')",
        params![skill_id, target_path],
    )?;
    Ok(())
}

fn upsert_deployment_in_conn(
    conn: &Connection,
    deployment: &DeploymentRecord,
    overwrite_tree_oid: bool,
) -> Result<DeploymentRecord> {
    let relative_path = normalize_relative_path(&deployment.relative_path);
    let existing: Option<(String, Option<String>)> = conn
        .query_row(
            "SELECT id, deployed_tree_oid
             FROM deployments
             WHERE skill_id = ?1 AND target_id = ?2 AND relative_path = ?3",
            params![deployment.skill_id, deployment.target_id, relative_path],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;

    if let Some((existing_id, existing_oid)) = existing {
        let tree_oid = if overwrite_tree_oid {
            deployment.deployed_tree_oid.clone()
        } else {
            deployment.deployed_tree_oid.clone().or(existing_oid)
        };
        conn.execute(
            "UPDATE deployments
             SET target_path = ?1, mode = ?2, enabled = ?3, status = ?4,
                 synced_at = ?5, last_error = ?6, source_hash = ?7, deployed_tree_oid = ?8
             WHERE id = ?9",
            params![
                deployment.target_path,
                deployment.mode,
                i32::from(deployment.enabled),
                deployment.status,
                deployment.synced_at,
                deployment.last_error,
                deployment.source_hash,
                tree_oid,
                existing_id,
            ],
        )?;
        let mut updated = deployment.clone();
        updated.id = existing_id;
        updated.relative_path = relative_path;
        updated.deployed_tree_oid = tree_oid;
        return Ok(updated);
    }

    let id_taken: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM deployments WHERE id = ?1)",
        params![deployment.id],
        |row| row.get(0),
    )?;
    let persisted_id = if id_taken || deployment.id.is_empty() {
        uuid::Uuid::new_v4().to_string()
    } else {
        deployment.id.clone()
    };

    conn.execute(
        "INSERT INTO deployments (
            id, skill_id, target_id, relative_path, target_path, mode, enabled,
            status, synced_at, last_error, source_hash, deployed_tree_oid
         )
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        params![
            persisted_id,
            deployment.skill_id,
            deployment.target_id,
            relative_path,
            deployment.target_path,
            deployment.mode,
            i32::from(deployment.enabled),
            deployment.status,
            deployment.synced_at,
            deployment.last_error,
            deployment.source_hash,
            deployment.deployed_tree_oid,
        ],
    )?;

    let mut inserted = deployment.clone();
    inserted.id = persisted_id;
    inserted.relative_path = relative_path;
    Ok(inserted)
}

fn map_target_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<DeploymentTargetRecord> {
    let kind_raw: String = row.get(1)?;
    let kind = TargetKind::parse(&kind_raw).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(
            1,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                err.to_string(),
            )),
        )
    })?;
    Ok(DeploymentTargetRecord {
        id: row.get(0)?,
        kind,
        agent_key: row.get(2)?,
        instance_key: row.get(3)?,
        project_id: row.get(4)?,
        display_name: row.get(5)?,
        skills_dir: row.get(6)?,
        disabled_dir: row.get(7)?,
        recursive_scan: row.get::<_, i32>(8)? != 0,
        sync_mode_override: row.get(9)?,
        auto_link_identical: row.get::<_, i32>(10)? != 0,
        discovery_source: row.get(11)?,
        enabled: row.get::<_, i32>(12)? != 0,
        hidden: row.get::<_, i32>(13)? != 0,
        created_at: row.get(14)?,
        updated_at: row.get(15)?,
    })
}

fn map_deployment_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<DeploymentRecord> {
    Ok(DeploymentRecord {
        id: row.get(0)?,
        skill_id: row.get(1)?,
        target_id: row.get(2)?,
        relative_path: row.get(3)?,
        target_path: row.get(4)?,
        mode: row.get(5)?,
        enabled: row.get::<_, i32>(6)? != 0,
        status: row.get(7)?,
        synced_at: row.get(8)?,
        last_error: row.get(9)?,
        source_hash: row.get(10)?,
        deployed_tree_oid: row.get(11)?,
    })
}

fn map_projection_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<SkillDeploymentProjection> {
    let kind_raw: String = row.get(3)?;
    let target_kind = TargetKind::parse(&kind_raw).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(
            3,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                err.to_string(),
            )),
        )
    })?;
    Ok(SkillDeploymentProjection {
        id: row.get(0)?,
        skill_id: row.get(1)?,
        target_id: row.get(2)?,
        target_kind,
        agent_key: row.get(4)?,
        instance_key: row.get(5)?,
        display_name: row.get(6)?,
        project_id: row.get(7)?,
        project_name: row.get(8)?,
        relative_path: row.get(9)?,
        target_path: row.get(10)?,
        mode: row.get(11)?,
        enabled: row.get::<_, i32>(12)? != 0,
        status: row.get(13)?,
        synced_at: row.get(14)?,
    })
}

fn map_entry_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<TargetEntryRecord> {
    let class_raw: String = row.get(6)?;
    let ownership_class = OwnershipClass::parse(&class_raw).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(
            6,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                err.to_string(),
            )),
        )
    })?;
    let disp_raw: String = row.get(8)?;
    let user_disposition = UserDisposition::parse(&disp_raw).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(
            8,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                err.to_string(),
            )),
        )
    })?;
    Ok(TargetEntryRecord {
        id: row.get(0)?,
        target_id: row.get(1)?,
        relative_path: row.get(2)?,
        found_path: row.get(3)?,
        frontmatter_name: row.get(4)?,
        fingerprint: row.get(5)?,
        ownership_class,
        matched_skill_id: row.get(7)?,
        user_disposition,
        first_seen_at: row.get(9)?,
        last_seen_at: row.get(10)?,
    })
}

const TARGET_COLUMNS: &str = "id, kind, agent_key, instance_key, project_id, display_name,
    skills_dir, disabled_dir, recursive_scan, sync_mode_override, auto_link_identical,
    discovery_source, enabled, hidden, created_at, updated_at";

const DEPLOYMENT_COLUMNS: &str = "id, skill_id, target_id, relative_path, target_path, mode,
    enabled, status, synced_at, last_error, source_hash, deployed_tree_oid";

const ENTRY_COLUMNS: &str = "id, target_id, relative_path, found_path, frontmatter_name,
    fingerprint, ownership_class, matched_skill_id, user_disposition, first_seen_at, last_seen_at";

const PROJECTION_SELECT: &str = "SELECT d.id, d.skill_id, d.target_id, t.kind, t.agent_key,
    t.instance_key, t.display_name, t.project_id, p.name, d.relative_path, d.target_path,
    d.mode, d.enabled, d.status, d.synced_at
    FROM deployments d
    INNER JOIN deployment_targets t ON t.id = d.target_id
    LEFT JOIN projects p ON p.id = t.project_id";

impl SkillStore {
    pub fn list_deployment_targets(&self) -> Result<Vec<DeploymentTargetRecord>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(&format!(
            "SELECT {TARGET_COLUMNS} FROM deployment_targets ORDER BY kind, display_name, id"
        ))?;
        let rows = stmt
            .query_map([], map_target_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn list_deployment_targets_by_kind(
        &self,
        kind: TargetKind,
    ) -> Result<Vec<DeploymentTargetRecord>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(&format!(
            "SELECT {TARGET_COLUMNS} FROM deployment_targets WHERE kind = ?1 ORDER BY display_name, id"
        ))?;
        let rows = stmt
            .query_map(params![kind.as_str()], map_target_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn list_deployment_targets_for_project(
        &self,
        project_id: &str,
    ) -> Result<Vec<DeploymentTargetRecord>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(&format!(
            "SELECT {TARGET_COLUMNS} FROM deployment_targets WHERE project_id = ?1 ORDER BY display_name, id"
        ))?;
        let rows = stmt
            .query_map(params![project_id], map_target_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn get_deployment_target(&self, id: &str) -> Result<Option<DeploymentTargetRecord>> {
        let conn = self.conn.lock().unwrap();
        let row = conn
            .query_row(
                &format!("SELECT {TARGET_COLUMNS} FROM deployment_targets WHERE id = ?1"),
                params![id],
                map_target_row,
            )
            .optional()?;
        Ok(row)
    }

    pub fn get_deployment_target_by_skills_dir(
        &self,
        skills_dir: &str,
    ) -> Result<Option<DeploymentTargetRecord>> {
        let conn = self.conn.lock().unwrap();
        let row = conn
            .query_row(
                &format!("SELECT {TARGET_COLUMNS} FROM deployment_targets WHERE skills_dir = ?1"),
                params![skills_dir],
                map_target_row,
            )
            .optional()?;
        Ok(row)
    }

    /// Upsert a deployment target, resolving conflicts on either `skills_dir` or `id`
    /// while preserving `created_at` on updates.
    pub fn upsert_deployment_target(
        &self,
        target: &DeploymentTargetRecord,
    ) -> Result<DeploymentTargetRecord> {
        self.in_write_transaction(|conn| {
            let existing_by_dir: Option<(String, i64)> = conn
                .query_row(
                    "SELECT id, created_at FROM deployment_targets WHERE skills_dir = ?1",
                    params![target.skills_dir],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;

            let existing = match existing_by_dir {
                Some(found) => Some(found),
                None => conn
                    .query_row(
                        "SELECT id, created_at FROM deployment_targets WHERE id = ?1",
                        params![target.id],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()?,
            };

            if let Some((existing_id, created_at)) = existing {
                conn.execute(
                    "UPDATE deployment_targets
                     SET kind = ?1, agent_key = ?2, instance_key = ?3, project_id = ?4,
                         display_name = ?5, skills_dir = ?6, disabled_dir = ?7,
                         recursive_scan = ?8, sync_mode_override = ?9, auto_link_identical = ?10,
                         discovery_source = ?11, enabled = ?12, hidden = ?13, updated_at = ?14
                     WHERE id = ?15",
                    params![
                        target.kind.as_str(),
                        target.agent_key,
                        target.instance_key,
                        target.project_id,
                        target.display_name,
                        target.skills_dir,
                        target.disabled_dir,
                        i32::from(target.recursive_scan),
                        target.sync_mode_override,
                        i32::from(target.auto_link_identical),
                        target.discovery_source,
                        i32::from(target.enabled),
                        i32::from(target.hidden),
                        target.updated_at,
                        existing_id,
                    ],
                )?;
                let mut saved = target.clone();
                saved.id = existing_id;
                saved.created_at = created_at;
                return Ok(saved);
            }

            conn.execute(
                "INSERT INTO deployment_targets (
                    id, kind, agent_key, instance_key, project_id, display_name,
                    skills_dir, disabled_dir, recursive_scan, sync_mode_override,
                    auto_link_identical, discovery_source, enabled, hidden, created_at, updated_at
                 )
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
                params![
                    target.id,
                    target.kind.as_str(),
                    target.agent_key,
                    target.instance_key,
                    target.project_id,
                    target.display_name,
                    target.skills_dir,
                    target.disabled_dir,
                    i32::from(target.recursive_scan),
                    target.sync_mode_override,
                    i32::from(target.auto_link_identical),
                    target.discovery_source,
                    i32::from(target.enabled),
                    i32::from(target.hidden),
                    target.created_at,
                    target.updated_at,
                ],
            )?;
            Ok(target.clone())
        })
    }

    pub fn delete_deployment_target(&self, id: &str) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let changed = conn.execute("DELETE FROM deployment_targets WHERE id = ?1", params![id])?;
        Ok(changed > 0)
    }

    pub fn set_target_auto_link_identical(&self, target_id: &str, enabled: bool) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        let changed = conn.execute(
            "UPDATE deployment_targets SET auto_link_identical = ?1, updated_at = ?2 WHERE id = ?3",
            params![i32::from(enabled), now, target_id],
        )?;
        Ok(changed > 0)
    }

    pub fn get_deployment(&self, id: &str) -> Result<Option<DeploymentRecord>> {
        let conn = self.conn.lock().unwrap();
        let row = conn
            .query_row(
                &format!("SELECT {DEPLOYMENT_COLUMNS} FROM deployments WHERE id = ?1"),
                params![id],
                map_deployment_row,
            )
            .optional()?;
        Ok(row)
    }

    pub fn list_deployments_for_skill(&self, skill_id: &str) -> Result<Vec<DeploymentRecord>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(&format!(
            "SELECT {DEPLOYMENT_COLUMNS} FROM deployments WHERE skill_id = ?1 ORDER BY target_id, relative_path"
        ))?;
        let rows = stmt
            .query_map(params![skill_id], map_deployment_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn list_deployments_for_target(&self, target_id: &str) -> Result<Vec<DeploymentRecord>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(&format!(
            "SELECT {DEPLOYMENT_COLUMNS} FROM deployments WHERE target_id = ?1 ORDER BY relative_path"
        ))?;
        let rows = stmt
            .query_map(params![target_id], map_deployment_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Fetch every deployment across all skills joined with its target and project
    /// metadata in a single SQLite query (avoids N+1 queries in `get_managed_skills`).
    pub fn list_all_skill_deployment_projections(&self) -> Result<Vec<SkillDeploymentProjection>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(&format!(
            "{PROJECTION_SELECT} ORDER BY d.skill_id, t.kind, t.display_name, d.relative_path"
        ))?;
        let rows = stmt
            .query_map([], map_projection_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn list_skill_deployment_projections_for_skill(
        &self,
        skill_id: &str,
    ) -> Result<Vec<SkillDeploymentProjection>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(&format!(
            "{PROJECTION_SELECT} WHERE d.skill_id = ?1 ORDER BY t.kind, t.display_name, d.relative_path"
        ))?;
        let rows = stmt
            .query_map(params![skill_id], map_projection_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Upsert a deployment record. When the target is a `global_agent`, also keeps
    /// the legacy `skill_targets` projection synchronized inside the same transaction.
    pub fn upsert_deployment(&self, deployment: &DeploymentRecord) -> Result<DeploymentRecord> {
        let saved = self.in_write_transaction(|conn| {
            let saved = upsert_deployment_in_conn(conn, deployment, true).map_err(|err| {
                rusqlite::Error::ToSqlConversionFailure(Box::new(std::io::Error::other(
                    err.to_string(),
                )))
            })?;

            let global_agent: Option<String> = conn
                .query_row(
                    "SELECT agent_key FROM deployment_targets WHERE id = ?1 AND kind = 'global_agent'",
                    params![saved.target_id],
                    |row| row.get(0),
                )
                .optional()?;

            if let Some(tool) = global_agent {
                conn.execute(
                    "INSERT INTO skill_targets (
                        id, skill_id, tool, target_path, mode, status, synced_at, last_error, source_hash
                     )
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                     ON CONFLICT(skill_id, tool) DO UPDATE SET
                        target_path = excluded.target_path,
                        mode = excluded.mode,
                        status = excluded.status,
                        synced_at = excluded.synced_at,
                        last_error = excluded.last_error,
                        source_hash = excluded.source_hash",
                    params![
                        saved.id,
                        saved.skill_id,
                        tool,
                        saved.target_path,
                        saved.mode,
                        saved.status,
                        saved.synced_at,
                        saved.last_error,
                        saved.source_hash,
                    ],
                )?;
            }

            Ok(saved)
        })?;
        Ok(saved)
    }

    pub fn delete_deployment(&self, deployment_id: &str) -> Result<bool> {
        self.in_write_transaction(|conn| {
            let existing: Option<(String, String, String)> = conn
                .query_row(
                    "SELECT d.skill_id, d.target_path, t.kind
                     FROM deployments d
                     INNER JOIN deployment_targets t ON t.id = d.target_id
                     WHERE d.id = ?1",
                    params![deployment_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()?;

            let Some((skill_id, target_path, kind)) = existing else {
                return Ok(false);
            };

            conn.execute("DELETE FROM deployments WHERE id = ?1", params![deployment_id])?;
            if kind == TargetKind::GlobalAgent.as_str() {
                conn.execute(
                    "DELETE FROM skill_targets WHERE skill_id = ?1 AND target_path = ?2",
                    params![skill_id, target_path],
                )?;
            }
            Ok(true)
        })
    }

    /// B-8 seam: forget a deployment purely in SQLite without touching any file,
    /// symlink, or junction on disk.
    ///
    /// Deletes the `deployments` row (and any synchronized `skill_targets` row for
    /// `global_agent` targets). When `mark_external_owned` is true, records the entry
    /// in `target_entries` with `ownership_class = 'third_party'` and
    /// `user_disposition = 'external_owned'` so future scans do not re-surface it
    /// in the Inbox.
    pub fn forget_deployment_db_only(
        &self,
        deployment_id: &str,
        mark_external_owned: bool,
    ) -> Result<Option<DeploymentRecord>> {
        self.in_write_transaction(|conn| {
            let existing: Option<(DeploymentRecord, String)> = conn
                .query_row(
                    &format!(
                        "SELECT d.id, d.skill_id, d.target_id, d.relative_path, d.target_path,
                                d.mode, d.enabled, d.status, d.synced_at, d.last_error,
                                d.source_hash, d.deployed_tree_oid, t.kind
                         FROM deployments d
                         INNER JOIN deployment_targets t ON t.id = d.target_id
                         WHERE d.id = ?1"
                    ),
                    params![deployment_id],
                    |row| {
                        let dep = map_deployment_row(row)?;
                        let kind: String = row.get(12)?;
                        Ok((dep, kind))
                    },
                )
                .optional()?;

            let Some((deployment, kind)) = existing else {
                return Ok(None);
            };

            conn.execute("DELETE FROM deployments WHERE id = ?1", params![deployment.id])?;
            if kind == TargetKind::GlobalAgent.as_str() {
                conn.execute(
                    "DELETE FROM skill_targets WHERE skill_id = ?1 AND target_path = ?2",
                    params![deployment.skill_id, deployment.target_path],
                )?;
            }

            if mark_external_owned {
                let now = chrono::Utc::now().timestamp_millis();
                let entry_id = uuid::Uuid::new_v4().to_string();
                conn.execute(
                    "INSERT INTO target_entries (
                        id, target_id, relative_path, found_path, frontmatter_name, fingerprint,
                        ownership_class, matched_skill_id, user_disposition, first_seen_at, last_seen_at
                     )
                     VALUES (?1, ?2, ?3, ?4, NULL, ?5, ?6, ?7, ?8, ?9, ?9)
                     ON CONFLICT(target_id, relative_path) DO UPDATE SET
                        found_path = excluded.found_path,
                        ownership_class = excluded.ownership_class,
                        matched_skill_id = excluded.matched_skill_id,
                        user_disposition = excluded.user_disposition,
                        last_seen_at = excluded.last_seen_at",
                    params![
                        entry_id,
                        deployment.target_id,
                        deployment.relative_path,
                        deployment.target_path,
                        deployment.source_hash,
                        OwnershipClass::ThirdParty.as_str(),
                        deployment.skill_id,
                        UserDisposition::ExternalOwned.as_str(),
                        now,
                    ],
                )?;
            }

            Ok(Some(deployment))
        })
    }

    pub fn upsert_target_entry(&self, entry: &TargetEntryRecord) -> Result<TargetEntryRecord> {
        self.in_write_transaction(|conn| {
            let relative_path = normalize_relative_path(&entry.relative_path);
            let existing: Option<(String, i64)> = conn
                .query_row(
                    "SELECT id, first_seen_at FROM target_entries WHERE target_id = ?1 AND relative_path = ?2",
                    params![entry.target_id, relative_path],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;

            if let Some((existing_id, first_seen_at)) = existing {
                conn.execute(
                    "UPDATE target_entries
                     SET found_path = ?1, frontmatter_name = ?2, fingerprint = ?3,
                         ownership_class = ?4, matched_skill_id = ?5, user_disposition = ?6,
                         last_seen_at = ?7
                     WHERE id = ?8",
                    params![
                        entry.found_path,
                        entry.frontmatter_name,
                        entry.fingerprint,
                        entry.ownership_class.as_str(),
                        entry.matched_skill_id,
                        entry.user_disposition.as_str(),
                        entry.last_seen_at,
                        existing_id,
                    ],
                )?;
                let mut saved = entry.clone();
                saved.id = existing_id;
                saved.relative_path = relative_path;
                saved.first_seen_at = first_seen_at;
                return Ok(saved);
            }

            let persisted_id = if entry.id.is_empty() {
                uuid::Uuid::new_v4().to_string()
            } else {
                entry.id.clone()
            };
            conn.execute(
                "INSERT INTO target_entries (
                    id, target_id, relative_path, found_path, frontmatter_name, fingerprint,
                    ownership_class, matched_skill_id, user_disposition, first_seen_at, last_seen_at
                 )
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                params![
                    persisted_id,
                    entry.target_id,
                    relative_path,
                    entry.found_path,
                    entry.frontmatter_name,
                    entry.fingerprint,
                    entry.ownership_class.as_str(),
                    entry.matched_skill_id,
                    entry.user_disposition.as_str(),
                    entry.first_seen_at,
                    entry.last_seen_at,
                ],
            )?;
            let mut saved = entry.clone();
            saved.id = persisted_id;
            saved.relative_path = relative_path;
            Ok(saved)
        })
    }

    pub fn list_target_entries(&self, target_id: Option<&str>) -> Result<Vec<TargetEntryRecord>> {
        let conn = self.conn.lock().unwrap();
        if let Some(target_id) = target_id {
            let mut stmt = conn.prepare(&format!(
                "SELECT {ENTRY_COLUMNS} FROM target_entries WHERE target_id = ?1 ORDER BY relative_path"
            ))?;
            let rows = stmt
                .query_map(params![target_id], map_entry_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            return Ok(rows);
        }

        let mut stmt = conn.prepare(&format!(
            "SELECT {ENTRY_COLUMNS} FROM target_entries ORDER BY target_id, relative_path"
        ))?;
        let rows = stmt
            .query_map([], map_entry_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn delete_target_entry(&self, entry_id: &str) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let changed = conn.execute("DELETE FROM target_entries WHERE id = ?1", params![entry_id])?;
        Ok(changed > 0)
    }

    pub fn delete_target_entry_by_path(
        &self,
        target_id: &str,
        relative_path: &str,
    ) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let normalized = normalize_relative_path(relative_path);
        let changed = conn.execute(
            "DELETE FROM target_entries WHERE target_id = ?1 AND relative_path = ?2",
            params![target_id, normalized],
        )?;
        Ok(changed > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::central_repo::Scratch;
    use crate::core::skill_store::{ProjectRecord, SkillRecord};
    use std::fs;

    fn sample_skill(id: &str, central_path: &str) -> SkillRecord {
        SkillRecord {
            id: id.to_string(),
            name: id.to_string(),
            description: None,
            source_type: "local".to_string(),
            source_ref: None,
            source_ref_resolved: None,
            source_subpath: None,
            source_branch: None,
            source_revision: None,
            remote_revision: None,
            central_path: central_path.to_string(),
            content_hash: Some(format!("hash-{id}")),
            enabled: true,
            created_at: 100,
            updated_at: 100,
            status: "ok".to_string(),
            update_status: "local_only".to_string(),
            last_checked_at: None,
            last_check_error: None,
        }
    }

    #[test]
    fn derive_global_skills_dir_preserves_nested_hermes_category_paths() {
        let nested = r"C:\Users\jmdzi\AppData\Local\hermes\skills\mlops\evaluation\axolotl";
        let root = derive_global_skills_dir("hermes", None, &[nested]);
        assert_eq!(root, r"C:\Users\jmdzi\AppData\Local\hermes\skills");
        assert_eq!(derive_relative_path(&root, nested), "mlops/evaluation/axolotl");

        let posix_nested = "/home/openclaw/.hermes/skills/creative/visual-artifact-pilots";
        let posix_root = derive_global_skills_dir("hermes", None, &[posix_nested]);
        assert_eq!(posix_root, "/home/openclaw/.hermes/skills");
        assert_eq!(
            derive_relative_path(&posix_root, posix_nested),
            "creative/visual-artifact-pilots"
        );
    }

    #[test]
    fn target_crud_auto_link_toggle_and_project_cascade_delete() {
        let scratch = Scratch::new();
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();

        let project = ProjectRecord {
            id: "proj-1".to_string(),
            name: "lingotorte".to_string(),
            path: scratch.path().join("lingotorte").to_string_lossy().to_string(),
            workspace_type: "project".to_string(),
            linked_agent_key: None,
            linked_agent_name: None,
            disabled_path: None,
            sort_order: 0,
            created_at: 10,
            updated_at: 10,
        };
        store.insert_project(&project).unwrap();
        store
            .insert_skill(&sample_skill(
                "s-1",
                &scratch.path().join("center/s-1").to_string_lossy(),
            ))
            .unwrap();

        let skills_dir = scratch
            .path()
            .join("lingotorte/.agents/skills")
            .to_string_lossy()
            .to_string();
        let target = DeploymentTargetRecord {
            id: project_dir_target_id(&project.id, ".agents/skills"),
            kind: TargetKind::ProjectDir,
            agent_key: "antigravity".to_string(),
            instance_key: Some(".agents/skills".to_string()),
            project_id: Some(project.id.clone()),
            display_name: "lingotorte (.agents/skills)".to_string(),
            skills_dir: skills_dir.clone(),
            disabled_dir: Some(format!("{skills_dir}-disabled")),
            recursive_scan: true,
            sync_mode_override: None,
            auto_link_identical: false,
            discovery_source: "project".to_string(),
            enabled: true,
            hidden: false,
            created_at: 10,
            updated_at: 10,
        };
        let saved_target = store.upsert_deployment_target(&target).unwrap();
        assert!(!saved_target.auto_link_identical);

        assert!(store.set_target_auto_link_identical(&saved_target.id, true).unwrap());
        let reloaded = store.get_deployment_target(&saved_target.id).unwrap().unwrap();
        assert!(reloaded.auto_link_identical);

        let dep = DeploymentRecord {
            id: "dep-1".to_string(),
            skill_id: "s-1".to_string(),
            target_id: saved_target.id.clone(),
            relative_path: "ux-skill".to_string(),
            target_path: format!("{skills_dir}/ux-skill"),
            mode: "symlink".to_string(),
            enabled: true,
            status: "ok".to_string(),
            synced_at: Some(20),
            last_error: None,
            source_hash: Some("hash-s-1".to_string()),
            deployed_tree_oid: None,
        };
        store.upsert_deployment(&dep).unwrap();
        assert_eq!(store.list_deployments_for_skill("s-1").unwrap().len(), 1);
        assert_eq!(store.list_deployments_for_target(&saved_target.id).unwrap().len(), 1);

        let entry = TargetEntryRecord {
            id: "entry-1".to_string(),
            target_id: saved_target.id.clone(),
            relative_path: "local-only".to_string(),
            found_path: format!("{skills_dir}/local-only"),
            frontmatter_name: Some("local-only".to_string()),
            fingerprint: Some("fp".to_string()),
            ownership_class: OwnershipClass::AgentAuthored,
            matched_skill_id: None,
            user_disposition: UserDisposition::Inbox,
            first_seen_at: 15,
            last_seen_at: 15,
        };
        store.upsert_target_entry(&entry).unwrap();
        assert_eq!(store.list_target_entries(Some(&saved_target.id)).unwrap().len(), 1);

        // Removing the project cascades to deployment_targets, deployments, and target_entries.
        store.delete_project(&project.id).unwrap();
        assert!(store.get_deployment_target(&saved_target.id).unwrap().is_none());
        assert!(store.list_deployments_for_skill("s-1").unwrap().is_empty());
        assert!(store.list_target_entries(Some(&saved_target.id)).unwrap().is_empty());
    }

    #[test]
    fn forget_deployment_db_only_preserves_disk_and_marks_external_owned() {
        let scratch = Scratch::new();
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();

        let central_dir = scratch.path().join("center/orca-skill");
        let agent_skills = scratch.path().join("claude/skills");
        let deployed_dir = agent_skills.join("orca-skill");
        fs::create_dir_all(&central_dir).unwrap();
        fs::write(central_dir.join("SKILL.md"), "---\nname: orca-skill\n---\n").unwrap();
        fs::create_dir_all(&deployed_dir).unwrap();
        fs::write(deployed_dir.join("SKILL.md"), "---\nname: orca-skill\n---\n# external\n")
            .unwrap();

        store
            .insert_skill(&sample_skill("s-orca", &central_dir.to_string_lossy()))
            .unwrap();
        store
            .insert_target(&SkillTargetRecord {
                id: "t-orca".to_string(),
                skill_id: "s-orca".to_string(),
                tool: "claude_code".to_string(),
                target_path: deployed_dir.to_string_lossy().to_string(),
                mode: "symlink".to_string(),
                status: "ok".to_string(),
                synced_at: Some(100),
                last_error: None,
                source_hash: Some("hash-s-orca".to_string()),
            })
            .unwrap();

        let deps = store.list_deployments_for_skill("s-orca").unwrap();
        assert_eq!(deps.len(), 1);
        let dep_id = deps[0].id.clone();

        let forgotten = store
            .forget_deployment_db_only(&dep_id, true)
            .unwrap()
            .expect("deployment should have been forgotten");
        assert_eq!(forgotten.id, dep_id);

        // Both deployments and legacy skill_targets are cleared in SQLite.
        assert!(store.list_deployments_for_skill("s-orca").unwrap().is_empty());
        assert!(store.get_targets_for_skill("s-orca").unwrap().is_empty());

        // Disk content is completely untouched.
        assert!(deployed_dir.join("SKILL.md").is_file());
        assert!(
            fs::read_to_string(deployed_dir.join("SKILL.md"))
                .unwrap()
                .contains("# external")
        );

        // External ownership is recorded in target_entries.
        let entries = store.list_target_entries(Some(&forgotten.target_id)).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].relative_path, "orca-skill");
        assert_eq!(entries[0].ownership_class, OwnershipClass::ThirdParty);
        assert_eq!(entries[0].user_disposition, UserDisposition::ExternalOwned);
        assert_eq!(entries[0].matched_skill_id.as_deref(), Some("s-orca"));
    }

    #[test]
    fn skill_store_insert_and_delete_target_stay_synced_with_deployments() {
        let scratch = Scratch::new();
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();

        let hermes_root = scratch.path().join("AppData/Local/hermes/skills");
        let nested_path = hermes_root.join("mlops/evaluation/axolotl");
        store
            .set_setting(
                "custom_tool_paths",
                &serde_json::json!({ "hermes": hermes_root.to_string_lossy() }).to_string(),
            )
            .unwrap();
        store
            .insert_skill(&sample_skill(
                "s-axolotl",
                &scratch.path().join("center/axolotl").to_string_lossy(),
            ))
            .unwrap();

        store
            .insert_target(&SkillTargetRecord {
                id: "t-axolotl".to_string(),
                skill_id: "s-axolotl".to_string(),
                tool: "hermes".to_string(),
                target_path: nested_path.to_string_lossy().to_string(),
                mode: "symlink".to_string(),
                status: "ok".to_string(),
                synced_at: Some(500),
                last_error: None,
                source_hash: Some("hash-s-axolotl".to_string()),
            })
            .unwrap();

        let targets = store.list_deployment_targets_by_kind(TargetKind::GlobalAgent).unwrap();
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].id, "global:hermes");
        assert_eq!(targets[0].skills_dir, hermes_root.to_string_lossy());
        assert!(targets[0].recursive_scan);
        assert!(!targets[0].auto_link_identical);

        let deps = store.list_deployments_for_skill("s-axolotl").unwrap();
        assert_eq!(deps.len(), 1);
        assert_eq!(deps[0].relative_path, "mlops/evaluation/axolotl");
        assert_eq!(deps[0].target_id, "global:hermes");

        store.delete_target("s-axolotl", "hermes").unwrap();
        assert!(store.list_deployments_for_skill("s-axolotl").unwrap().is_empty());
        assert!(store.get_targets_for_skill("s-axolotl").unwrap().is_empty());
    }
}
