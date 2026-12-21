use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;

use super::{content_hash, skill_metadata};

static NEXT_SCAN_GENERATION: AtomicU64 = AtomicU64::new(1);
static PROCESS_BOOT_ID: OnceLock<String> = OnceLock::new();

fn next_scan_generation() -> u64 {
    NEXT_SCAN_GENERATION.fetch_add(1, Ordering::Relaxed)
}

/// Unique boot identifier for the current process so scan generations are only
/// compared within the same process, never across restarts or CLI invocations (M4).
pub fn process_boot_id() -> &'static str {
    PROCESS_BOOT_ID
        .get_or_init(|| uuid::Uuid::new_v4().to_string())
        .as_str()
}

/// Lightweight config describing where an agent keeps project-level skills.
#[derive(Debug, Clone)]
pub struct AgentSkillConfig {
    pub key: String,
    pub display_name: String,
    /// Relative path from project root to the skills directory (e.g. ".claude/skills").
    pub relative_skills_dir: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProjectSkillInfo {
    pub name: String,
    pub dir_name: String,
    #[serde(default)]
    pub relative_path: String,
    pub description: Option<String>,
    pub path: String,
    pub files: Vec<String>,
    pub enabled: bool,
    /// Agent key that owns this skill (e.g. "claude_code", "cursor").
    #[serde(default)]
    pub agent: String,
    /// Human-readable agent name (e.g. "Claude Code", "Cursor").
    #[serde(default)]
    pub agent_display_name: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub in_center: bool,
    #[serde(default)]
    pub sync_status: String,
    #[serde(default)]
    pub center_skill_id: Option<String>,
    /// Unified `deployments.id` when this project skill is tracked in `deployments`.
    #[serde(default)]
    pub deployment_id: Option<String>,
    /// Exact sync classification from `target_sync::classify_deployment_sync`
    /// (preserves legacy `sync_status` alongside it until Wave 3 UI migration).
    #[serde(default)]
    pub exact_sync_state: Option<String>,
    /// Authoritative backend eligibility for `convert_copy_to_symlink` (`CODEX-W3-9`).
    #[serde(default)]
    pub can_convert_to_symlink: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cannot_convert_reason: Option<String>,
    #[serde(skip_serializing)]
    pub last_modified_at: Option<i64>,
    #[serde(skip_serializing)]
    pub content_hash: Option<String>,
}

/// A broken symlink or NTFS junction discovered inside a project or linked
/// skills directory whose target no longer resolves on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DanglingSkillEntry {
    pub agent: String,
    pub relative_path: String,
    pub path: String,
    pub enabled: bool,
}

/// Scan completeness report for one agent skills directory pair (`skills` + `skills-disabled`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirScanReport {
    pub agent: String,
    pub relative_skills_dir: String,
    /// True only when both the enabled and disabled directories were read without
    /// I/O errors (a cleanly absent directory `NotFound` counts as complete).
    pub complete: bool,
    pub error: Option<String>,
}

/// Complete workspace scan result distinguishing offline/unreadable roots and
/// dangling links from genuinely empty directories so reconciliation never prunes
/// durable records on partial or offline scans.
#[derive(Debug, Clone, Default)]
pub struct WorkspaceScanReport {
    pub root_accessible: bool,
    /// Process-unique boot token scoping `observed_gen` to one process lifetime (M4).
    pub process_boot_id: String,
    /// Monotonic scan generation captured before observing the filesystem so
    /// reconciliation rejects stale scans that finish after newer commits (M4).
    pub observed_gen: u64,
    /// Durable per-project DB reconciliation epoch read before observing disk,
    /// used to detect concurrent cross-process commits while scanning (M4).
    pub pre_scan_db_epoch: Option<u64>,
    /// Wall-clock timestamp (ms) captured before observing the filesystem.
    pub observed_at_ms: i64,
    pub skills: Vec<ProjectSkillInfo>,
    pub dangling_links: Vec<DanglingSkillEntry>,
    pub dir_reports: Vec<DirScanReport>,
}

impl WorkspaceScanReport {
    pub fn is_agent_dir_complete(&self, agent: &str) -> bool {
        self.root_accessible
            && self
                .dir_reports
                .iter()
                .find(|r| r.agent == agent)
                .is_some_and(|r| r.complete)
    }

    /// True only when the workspace root was accessible AND every configured
    /// skills directory pair was read without I/O errors (M9).
    pub fn is_complete(&self) -> bool {
        self.root_accessible && self.dir_reports.iter().all(|r| r.complete)
    }
}

fn is_windows_junction(path: &Path) -> bool {
    #[cfg(windows)]
    {
        junction::exists(path).unwrap_or(false)
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        false
    }
}

#[cfg(test)]
std::thread_local! {
    static TEST_INJECT_DIR_ITER_ERR_PATH: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

/// Probe the first path segment of `rel` directly via native filesystem
/// `symlink_metadata` without following symlinks or pre-enumerating `project_path`
/// via lossy `read_dir` string matching (`Item A`).
///
/// Preserves native OS case semantics (case-insensitive on macOS APFS/HFS+ and
/// Windows, case-sensitive on POSIX case-sensitive mounts), avoids following a
/// symlink at the top segment before non-waking resolution, and propagates any
/// non-`NotFound` OS error so incomplete scans are never mistaken for absent dirs.
fn probe_top_level_segment_no_follow(project_path: &Path, rel: &str) -> Result<bool, String> {
    let Some(first) = rel
        .trim_start_matches(['/', '\\'])
        .split(['/', '\\'])
        .find(|s| !s.is_empty() && *s != ".")
    else {
        return Ok(true);
    };
    if first == ".." {
        return Ok(true);
    }
    let probe_path = project_path.join(first);
    match std::fs::symlink_metadata(&probe_path) {
        Ok(_) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(format!("failed to inspect {}: {err}", probe_path.display())),
    }
}

/// Scan all configured agents' project-level skill directories and report scan
/// completeness alongside any dangling symlinks or junctions.
pub fn scan_project_workspace(
    project_path: &Path,
    agent_configs: &[AgentSkillConfig],
) -> WorkspaceScanReport {
    let boot_id = process_boot_id().to_string();
    let observed_gen = next_scan_generation();
    let observed_at_ms = chrono::Utc::now().timestamp_millis();
    if matches!(
        crate::core::skill_identity::resolve_path_non_waking(project_path, true, false),
        crate::core::skill_identity::NonWakingPathStatus::UnavailableOffline { .. }
            | crate::core::skill_identity::NonWakingPathStatus::HopLimitOrLoop { .. }
    ) {
        return WorkspaceScanReport {
            root_accessible: false,
            process_boot_id: boot_id,
            observed_gen,
            observed_at_ms,
            ..Default::default()
        };
    }
    if std::fs::read_dir(project_path).is_err() {
        return WorkspaceScanReport {
            root_accessible: false,
            process_boot_id: boot_id,
            observed_gen,
            observed_at_ms,
            ..Default::default()
        };
    }

    let mut report = WorkspaceScanReport {
        root_accessible: true,
        process_boot_id: boot_id,
        observed_gen,
        observed_at_ms,
        ..Default::default()
    };

    for config in agent_configs {
        let disabled_rel = format!("{}-disabled", &config.relative_skills_dir);
        let skills_dir = project_path.join(&config.relative_skills_dir);
        let disabled_dir = project_path.join(&disabled_rel);

        let enabled_err = match probe_top_level_segment_no_follow(
            project_path,
            &config.relative_skills_dir,
        ) {
            Ok(true) => read_skills_from_dir_detailed(
                &skills_dir,
                true,
                &config.key,
                &config.display_name,
                &mut report.skills,
                &mut report.dangling_links,
                true,
            ),
            Ok(false) => None,
            Err(err) => Some(err),
        };
        let disabled_err = match probe_top_level_segment_no_follow(project_path, &disabled_rel) {
            Ok(true) => read_skills_from_dir_detailed(
                &disabled_dir,
                false,
                &config.key,
                &config.display_name,
                &mut report.skills,
                &mut report.dangling_links,
                true,
            ),
            Ok(false) => None,
            Err(err) => Some(err),
        };
        let error = enabled_err.or(disabled_err);
        report.dir_reports.push(DirScanReport {
            agent: config.key.clone(),
            relative_skills_dir: config.relative_skills_dir.clone(),
            complete: error.is_none(),
            error,
        });
    }

    report
        .skills
        .sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    report
}

/// Scan one linked-workspace directory (enabled OR disabled) independently so
/// callers can guard each root non-wakingly before probing (`CODEX-W10-W2-5`).
pub fn scan_linked_workspace_single_root(
    root: &Path,
    enabled: bool,
    agent_key: &str,
    agent_display_name: &str,
    recursive: bool,
) -> WorkspaceScanReport {
    let boot_id = process_boot_id().to_string();
    let observed_gen = next_scan_generation();
    let observed_at_ms = chrono::Utc::now().timestamp_millis();
    let mut report = WorkspaceScanReport {
        root_accessible: true,
        process_boot_id: boot_id,
        observed_gen,
        observed_at_ms,
        ..Default::default()
    };
    let error = read_skills_from_dir_detailed(
        root,
        enabled,
        agent_key,
        agent_display_name,
        &mut report.skills,
        &mut report.dangling_links,
        recursive,
    );
    report.dir_reports.push(DirScanReport {
        agent: agent_key.to_string(),
        relative_skills_dir: root.to_string_lossy().to_string(),
        complete: error.is_none(),
        error,
    });
    report
        .skills
        .sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    report
}

/// Scan a linked workspace root (and optional disabled root) with completeness
/// and dangling-link reporting.
pub fn scan_linked_workspace(
    skills_root: &Path,
    disabled_root: Option<&Path>,
    agent_key: &str,
    agent_display_name: &str,
    recursive: bool,
) -> WorkspaceScanReport {
    let boot_id = process_boot_id().to_string();
    let observed_gen = next_scan_generation();
    let observed_at_ms = chrono::Utc::now().timestamp_millis();
    if std::fs::read_dir(skills_root).is_err() {
        return WorkspaceScanReport {
            root_accessible: false,
            process_boot_id: boot_id,
            observed_gen,
            observed_at_ms,
            ..Default::default()
        };
    }

    let mut report = WorkspaceScanReport {
        root_accessible: true,
        process_boot_id: boot_id,
        observed_gen,
        observed_at_ms,
        ..Default::default()
    };

    let enabled_err = read_skills_from_dir_detailed(
        skills_root,
        true,
        agent_key,
        agent_display_name,
        &mut report.skills,
        &mut report.dangling_links,
        recursive,
    );
    let disabled_err = disabled_root.and_then(|root| {
        read_skills_from_dir_detailed(
            root,
            false,
            agent_key,
            agent_display_name,
            &mut report.skills,
            &mut report.dangling_links,
            recursive,
        )
    });
    let error = enabled_err.or(disabled_err);
    report.dir_reports.push(DirScanReport {
        agent: agent_key.to_string(),
        relative_skills_dir: skills_root.to_string_lossy().to_string(),
        complete: error.is_none(),
        error,
    });

    report
        .skills
        .sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    report
}

/// Read skills from all configured agents' project-level skill directories.
pub fn read_project_skills(
    project_path: &Path,
    agent_configs: &[AgentSkillConfig],
) -> Vec<ProjectSkillInfo> {
    scan_project_workspace(project_path, agent_configs).skills
}

pub fn read_linked_workspace_skills(
    skills_root: &Path,
    disabled_root: Option<&Path>,
    agent_key: &str,
    agent_display_name: &str,
    recursive: bool,
) -> Vec<ProjectSkillInfo> {
    scan_linked_workspace(
        skills_root,
        disabled_root,
        agent_key,
        agent_display_name,
        recursive,
    )
    .skills
}

fn should_skip_dir(root: &Path, dir: &Path) -> bool {
    let name = dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if name.starts_with('.')
        || name == "node_modules"
        || name == "__pycache__"
        || name == "venv"
    {
        return true;
    }

    // Ignore embedded plugin/cache bundle layouts such as:
    // <bundle>/<version>/skills/<skill>/SKILL.md
    // The workspace root itself may be named "skills", so only skip nested
    // container directories that introduce another "skills" subtree.
    dir != root && dir.join("skills").is_dir()
}

fn read_skills_from_dir_detailed(
    dir: &Path,
    enabled: bool,
    agent: &str,
    agent_display_name: &str,
    skills: &mut Vec<ProjectSkillInfo>,
    dangling_links: &mut Vec<DanglingSkillEntry>,
    recursive: bool,
) -> Option<String> {
    match crate::core::skill_identity::resolve_path_non_waking(dir, true, false) {
        crate::core::skill_identity::NonWakingPathStatus::UnavailableOffline { reason } => {
            return Some(reason);
        }
        crate::core::skill_identity::NonWakingPathStatus::HopLimitOrLoop { .. } => {
            return Some(format!("symlink loop or hop limit exceeded: {}", dir.display()));
        }
        _ => {}
    }
    let meta = match std::fs::symlink_metadata(dir) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return None,
        Err(err) => return Some(format!("failed to inspect {}: {err}", dir.display())),
    };
    if !dir.is_dir() {
        if meta.file_type().is_symlink() || is_windows_junction(dir) {
            return Some(format!("dangling skills root symlink: {}", dir.display()));
        }
        return Some(format!("skills root is not a directory: {}", dir.display()));
    }

    let mut visited = std::collections::HashSet::new();
    if let Ok(canon) = std::fs::canonicalize(dir) {
        visited.insert(canon);
    }
    let mut first_error: Option<String> = None;
    read_skills_from_dir_recursive(
        dir,
        dir,
        enabled,
        agent,
        agent_display_name,
        skills,
        dangling_links,
        &mut visited,
        recursive,
        &mut first_error,
    );
    first_error
}

#[allow(clippy::too_many_arguments)]
fn read_skills_from_dir_recursive(
    root: &Path,
    current: &Path,
    enabled: bool,
    agent: &str,
    agent_display_name: &str,
    skills: &mut Vec<ProjectSkillInfo>,
    dangling_links: &mut Vec<DanglingSkillEntry>,
    visited: &mut std::collections::HashSet<PathBuf>,
    recursive: bool,
    first_error: &mut Option<String>,
) {
    let entries = match std::fs::read_dir(current) {
        Ok(entries) => entries,
        Err(err) => {
            if first_error.is_none() {
                *first_error = Some(format!("failed to read {}: {err}", current.display()));
            }
            return;
        }
    };

    #[cfg(test)]
    if TEST_INJECT_DIR_ITER_ERR_PATH.with(|slot| slot.borrow().as_deref() == Some(current)) {
        if first_error.is_none() {
            *first_error = Some(format!(
                "simulated partial directory entry error in {}",
                current.display()
            ));
        }
    }

    for entry_res in entries {
        let entry = match entry_res {
            Ok(entry) => entry,
            Err(err) => {
                if first_error.is_none() {
                    *first_error = Some(format!("failed to read entry in {}: {err}", current.display()));
                }
                continue;
            }
        };
        let path = entry.path();
        let dir_name_str = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if dir_name_str.starts_with('.')
            || dir_name_str == "node_modules"
            || dir_name_str == "__pycache__"
            || dir_name_str == "venv"
        {
            continue;
        }

        let meta = match std::fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(err) => {
                if first_error.is_none() {
                    *first_error = Some(format!("failed to stat {}: {err}", path.display()));
                }
                continue;
            }
        };

        let is_link = meta.file_type().is_symlink() || is_windows_junction(&path);
        if is_link && !path.is_dir() {
            if !path.exists() {
                let relative_path = path
                    .strip_prefix(root)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .replace('\\', "/");
                dangling_links.push(DanglingSkillEntry {
                    agent: agent.to_string(),
                    relative_path,
                    path: path.to_string_lossy().to_string(),
                    enabled,
                });
            }
            continue;
        }

        if !path.is_dir() {
            continue;
        }

        if super::scanner::has_safe_skill_marker(&path) && skill_metadata::is_valid_skill_dir(&path) {
            let dir_name = path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| "unknown".to_string());
            let relative_path = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");

            let meta = skill_metadata::parse_skill_md(&path);
            let name = meta
                .name
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| dir_name.clone());

            let files = list_files(&path);

            // One recursive walk feeds both the content hash and the
            // last-modified time (#248). Previously this ran three separate
            // walks per skill: `hash_directory`, plus `latest_modified_millis`
            // which called `canonicalize()` on every node, so the workspace
            // scan cost scaled at ~3× the necessary syscalls per skill.
            let content_entries = content_hash::list_content_files(&path);
            let content_hash = Some(content_hash::hash_entries(&content_entries));
            let last_modified_at = content_hash::latest_modified_ms(&content_entries);

            skills.push(ProjectSkillInfo {
                name,
                dir_name: dir_name.clone(),
                relative_path,
                description: meta.description,
                path: path.to_string_lossy().to_string(),
                files,
                enabled,
                agent: agent.to_string(),
                agent_display_name: agent_display_name.to_string(),
                tags: Vec::new(),
                in_center: false,
                sync_status: "project_only".to_string(),
                center_skill_id: None,
                deployment_id: None,
                exact_sync_state: None,
                can_convert_to_symlink: false,
                cannot_convert_reason: None,
                last_modified_at,
                content_hash,
            });
            continue;
        }

        // Only check visited set before recursing into namespace dirs
        // to prevent symlink cycles. Skill dirs (above) are leaf nodes and
        // are allowed to alias the same canonical target.

        if !recursive || should_skip_dir(root, &path) {
            continue;
        }

        let canon = match std::fs::canonicalize(&path) {
            Ok(c) => c,
            Err(err) => {
                if first_error.is_none() {
                    *first_error = Some(format!("failed to resolve {}: {err}", path.display()));
                }
                continue;
            }
        };
        if !visited.insert(canon) {
            continue;
        }
        read_skills_from_dir_recursive(
            root,
            &path,
            enabled,
            agent,
            agent_display_name,
            skills,
            dangling_links,
            visited,
            recursive,
            first_error,
        );
    }
}

/// Scan a root directory for projects containing any agent's skills directory.
pub fn scan_projects_in_dir(
    root: &Path,
    max_depth: usize,
    agent_configs: &[AgentSkillConfig],
) -> Vec<String> {
    let mut results = Vec::new();
    scan_recursive(root, 0, max_depth, agent_configs, &mut results);
    results.sort();
    results
}

fn has_any_agent_skills(dir: &Path, agent_configs: &[AgentSkillConfig]) -> bool {
    agent_configs
        .iter()
        .any(|config| dir.join(&config.relative_skills_dir).is_dir())
}

fn scan_recursive(
    dir: &Path,
    depth: usize,
    max_depth: usize,
    agent_configs: &[AgentSkillConfig],
    results: &mut Vec<String>,
) {
    if depth > max_depth {
        return;
    }

    if has_any_agent_skills(dir, agent_configs) {
        results.push(dir.to_string_lossy().to_string());
        return; // don't recurse into subdirectories of a matched project
    }

    if depth == max_depth {
        return;
    }

    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.filter_map(|e| e.ok()) {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            // Skip hidden directories and common non-project dirs
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name.starts_with('.')
                || name == "node_modules"
                || name == "target"
                || name == "__pycache__"
            {
                continue;
            }
            scan_recursive(&path, depth + 1, max_depth, agent_configs, results);
        }
    }
}

fn list_files(dir: &Path) -> Vec<String> {
    let mut files = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.filter_map(|e| e.ok()) {
            let path = entry.path();
            if path.is_file() {
                if let Some(name) = path.file_name() {
                    files.push(name.to_string_lossy().to_string());
                }
            }
        }
    }
    files.sort();
    files
}

#[cfg(test)]
mod tests {
    use super::{read_linked_workspace_skills, read_project_skills, AgentSkillConfig};
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn reads_nested_project_skills_recursively() {
        let tmp = tempdir().unwrap();
        let root = tmp.path().join(".hermes").join("skills");
        let nested_skill = root.join("research").join("web-search");
        fs::create_dir_all(&nested_skill).unwrap();
        fs::write(
            nested_skill.join("SKILL.md"),
            "---\nname: Web Search\ndescription: Nested skill\n---\n",
        )
        .unwrap();

        let configs = vec![AgentSkillConfig {
            key: "hermes".to_string(),
            display_name: "Hermes".to_string(),
            relative_skills_dir: ".hermes/skills".to_string(),
        }];

        let skills = read_project_skills(tmp.path(), &configs);
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].dir_name, "web-search");
        assert_eq!(skills[0].relative_path, "research/web-search");
        assert_eq!(skills[0].name, "Web Search");
    }

    #[test]
    fn prefers_skill_dir_over_namespace_parent_dir() {
        let tmp = tempdir().unwrap();
        let root = tmp.path().join(".hermes").join("skills");
        let namespace = root.join("research");
        let nested_skill = namespace.join("web-search");
        fs::create_dir_all(&nested_skill).unwrap();
        fs::write(namespace.join("notes.txt"), "namespace").unwrap();
        fs::write(nested_skill.join("SKILL.md"), "# Nested").unwrap();

        let configs = vec![AgentSkillConfig {
            key: "hermes".to_string(),
            display_name: "Hermes".to_string(),
            relative_skills_dir: ".hermes/skills".to_string(),
        }];

        let skills = read_project_skills(tmp.path(), &configs);
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].relative_path, "research/web-search");
    }

    #[test]
    fn linked_workspace_skips_hidden_dirs_and_embedded_bundle_skills() {
        let tmp = tempdir().unwrap();
        let skills_root = tmp.path().join("skills");
        let disabled_root = tmp.path().join("skills-disabled");

        let top_level_skill = skills_root.join("understand");
        fs::create_dir_all(&top_level_skill).unwrap();
        fs::write(
            top_level_skill.join("SKILL.md"),
            "---\nname: understand\n---\n",
        )
        .unwrap();

        let hidden_skill = skills_root
            .join(".claude")
            .join("skills")
            .join("hidden-skill");
        fs::create_dir_all(&hidden_skill).unwrap();
        fs::write(
            hidden_skill.join("SKILL.md"),
            "---\nname: hidden-skill\n---\n",
        )
        .unwrap();

        let embedded_enabled = skills_root
            .join("understand-anything")
            .join("understand-anything")
            .join("311f2ad1aca5")
            .join("skills")
            .join("understand");
        fs::create_dir_all(&embedded_enabled).unwrap();
        fs::write(
            embedded_enabled.join("SKILL.md"),
            "---\nname: understand\n---\n",
        )
        .unwrap();

        let disabled_skill = disabled_root.join("understand-diff");
        fs::create_dir_all(&disabled_skill).unwrap();
        fs::write(
            disabled_skill.join("SKILL.md"),
            "---\nname: understand-diff\n---\n",
        )
        .unwrap();

        let embedded_disabled = disabled_root
            .join("claude-plugins-official")
            .join("superpowers")
            .join("5.0.7")
            .join("skills")
            .join("brainstorming");
        fs::create_dir_all(&embedded_disabled).unwrap();
        fs::write(
            embedded_disabled.join("SKILL.md"),
            "---\nname: brainstorming\n---\n",
        )
        .unwrap();

        let skills = read_linked_workspace_skills(
            &skills_root,
            Some(&disabled_root),
            "linked",
            "Linked",
            true,
        );

        let names: Vec<&str> = skills.iter().map(|skill| skill.name.as_str()).collect();
        assert_eq!(names, vec!["understand", "understand-diff"]);
        assert_eq!(
            skills
                .iter()
                .filter(|skill| skill.name == "understand")
                .count(),
            1
        );
        assert!(skills
            .iter()
            .any(|skill| skill.name == "understand" && skill.enabled));
        assert!(skills
            .iter()
            .any(|skill| skill.name == "understand-diff" && !skill.enabled));
    }

    #[test]
    fn linked_workspace_flat_scan_ignores_nested_skills() {
        let tmp = tempdir().unwrap();
        let skills_root = tmp.path().join("skills");

        let top_level_skill = skills_root.join("codex-tool");
        fs::create_dir_all(&top_level_skill).unwrap();
        fs::write(
            top_level_skill.join("SKILL.md"),
            "---\nname: codex-tool\n---\n",
        )
        .unwrap();

        let nested_skill = skills_root.join("vendor").join("nested-tool");
        fs::create_dir_all(&nested_skill).unwrap();
        fs::write(
            nested_skill.join("SKILL.md"),
            "---\nname: nested-tool\n---\n",
        )
        .unwrap();

        let skills = read_linked_workspace_skills(&skills_root, None, "codex", "Codex", false);

        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].name, "codex-tool");
    }

    #[test]
    fn post_r2_item_a_partial_dir_enumeration_marks_scan_incomplete_and_preserves_native_path_lookup() {
        let tmp = tempdir().unwrap();
        let project_root = tmp.path().join("proj");
        // Create `.Claude/skills/demo` with capitalized top-level segment to verify
        // direct native filesystem lookup without lossy `read_dir` case filtering.
        let skill_dir = project_root.join(".Claude/skills/demo");
        fs::create_dir_all(&skill_dir).unwrap();
        fs::write(skill_dir.join("SKILL.md"), "---\nname: demo\n---\n").unwrap();

        let configs = vec![AgentSkillConfig {
            key: "claude_code".to_string(),
            display_name: "Claude Code".to_string(),
            relative_skills_dir: ".claude/skills".to_string(),
        }];

        // On case-insensitive volumes (Windows, default macOS APFS/HFS+), direct native
        // lookup discovers `.Claude/skills/demo` via `.claude/skills`.
        let native_is_case_insensitive =
            fs::symlink_metadata(project_root.join(".claude")).is_ok();
        let clean_report = super::scan_project_workspace(&project_root, &configs);
        assert!(clean_report.root_accessible);
        assert!(clean_report.is_complete());
        if native_is_case_insensitive {
            assert_eq!(clean_report.skills.len(), 1);
            assert_eq!(clean_report.skills[0].name, "demo");
        }

        // Inject a partial directory entry iterator error on `.claude/skills` and verify
        // `dir_reports` records the error and `report.is_complete()` becomes `false`.
        let exact_dir = project_root.join(".claude/skills");
        fs::create_dir_all(&exact_dir).unwrap();
        super::TEST_INJECT_DIR_ITER_ERR_PATH
            .with(|slot| *slot.borrow_mut() = Some(exact_dir.clone()));
        let partial_report = super::scan_project_workspace(&project_root, &configs);
        super::TEST_INJECT_DIR_ITER_ERR_PATH.with(|slot| *slot.borrow_mut() = None);

        assert!(partial_report.root_accessible);
        assert!(
            !partial_report.is_complete(),
            "partial directory enumeration must mark WorkspaceScanReport incomplete"
        );
        assert!(partial_report
            .dir_reports
            .iter()
            .any(|d| !d.complete && d.error.is_some()));
    }
}
