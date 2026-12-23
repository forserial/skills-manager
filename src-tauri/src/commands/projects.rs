use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use rusqlite::OptionalExtension;

use serde::Serialize;
use tauri::State;

use crate::core::audit_log::AuditDraft;
use crate::core::deployment_diagnostics::{
    self, DeploymentOverlapDto, NameCollisionDto,
};
use crate::core::error::TargetConflictDetail;
use crate::core::repo_lock::RepoLock;
use crate::core::skill_identity::{self, NonWakingPathStatus, PhysicalEntryId};
use crate::core::skill_store::{ProjectRecord, SkillRecord, SkillStore};
use crate::core::target_registry::{
    self, DeploymentRecord, DeploymentTargetRecord, OwnershipClass, TargetEntryRecord, TargetKind,
    UserDisposition,
};
use crate::core::timing::should_log_first_or_slow;
use crate::core::{
    baseline, error::AppError, file_manager, installer, project_scanner, sync_engine, target_sync,
    tool_adapters, tool_service,
};

#[derive(Serialize, Default, Debug)]
pub struct SyncHealthDto {
    pub in_sync: usize,
    pub project_newer: usize,
    pub center_newer: usize,
    pub diverged: usize,
    pub project_only: usize,
}

#[derive(Serialize, Debug)]
pub struct ProjectDto {
    pub id: String,
    pub name: String,
    pub path: String,
    pub workspace_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub linked_agent_key: Option<String>,
    pub linked_agent_name: Option<String>,
    pub supports_skill_toggle: bool,
    pub sort_order: i32,
    pub skill_count: usize,
    pub sync_health: SyncHealthDto,
    pub created_at: i64,
    pub updated_at: i64,
    /// Non-blocking global + project double-load diagnostics (F8).
    #[serde(default)]
    pub overlaps: Vec<DeploymentOverlapDto>,
    /// Non-blocking duplicate frontmatter `name:` collision diagnostics (F8).
    #[serde(default)]
    pub name_collisions: Vec<NameCollisionDto>,
}

/// Complete project detail payload combining summary, agents, skills, and
/// non-blocking overlap/collision diagnostics (F7/F8).
#[derive(Serialize, Debug)]
pub struct ProjectDetailDto {
    pub project: ProjectDto,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub linked_agent_key: Option<String>,
    pub agents: Vec<ProjectAgentTargetDto>,
    pub skills: Vec<project_scanner::ProjectSkillInfo>,
    pub overlaps: Vec<DeploymentOverlapDto>,
    pub name_collisions: Vec<NameCollisionDto>,
}

/// Authoritative committed deployment metadata returned by
/// `export_skill_to_project` / `apply_project_deploy` so callers never have to
/// fabricate `relative_path`, `agent_key`, or binding `mode` (`CODEX-W3-4`).
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub struct CommittedProjectDeploymentDto {
    pub deployment_id: String,
    pub skill_id: String,
    pub agent_key: String,
    pub relative_path: String,
    pub target_path: String,
    pub mode: String,
}

#[derive(Serialize)]
pub struct ProjectSkillDocumentDto {
    pub skill_name: String,
    pub filename: String,
    pub content: String,
}

#[derive(Serialize, Clone, Debug)]
pub struct ProjectAgentTargetDto {
    pub key: String,
    pub display_name: String,
    pub enabled: bool,
    pub installed: bool,
    pub is_custom: bool,
}

pub(crate) fn agent_skill_configs(store: &SkillStore) -> Vec<project_scanner::AgentSkillConfig> {
    let mut grouped: Vec<(String, Vec<(String, String)>)> = Vec::new();
    for adapter in tool_adapters::all_tool_adapters(store) {
        let project_dir = adapter.project_relative_skills_dir().to_string();
        if project_dir.is_empty() {
            continue;
        }
        if let Some((_, agents)) = grouped.iter_mut().find(|(dir, _)| *dir == project_dir) {
            agents.push((adapter.key, adapter.display_name));
        } else {
            grouped.push((project_dir, vec![(adapter.key, adapter.display_name)]));
        }
    }

    grouped
        .into_iter()
        .filter_map(|(relative_skills_dir, agents)| {
            let (key, first_display_name) = agents.first()?.clone();
            let display_name = if agents.len() == 1 {
                first_display_name
            } else {
                agents
                    .into_iter()
                    .map(|(_, display_name)| display_name)
                    .collect::<Vec<_>>()
                    .join(" / ")
            };
            Some(project_scanner::AgentSkillConfig {
                key,
                display_name,
                relative_skills_dir,
            })
        })
        .collect()
}

/// The sync mode for the project skills directory `agent` writes into.
/// Antigravity does not load a project skill that links outside the
/// workspace (#653, measured with its CLI on macOS), and every link we deploy
/// points into the library, which is outside it. So a directory an installed,
/// enabled Antigravity reads gets copies on every platform, whatever the
/// setting; the other agents sharing that directory read the copies too.
fn project_sync_mode(store: &SkillStore, agent: &str, configured_mode: Option<&str>) -> sync_engine::SyncMode {
    let adapters = tool_adapters::all_tool_adapters(store);
    let disabled = tool_service::get_disabled_tools(store);
    if project_dir_read_by_antigravity(agent, &adapters, |adapter| {
        adapter.is_installed() && !disabled.contains(&adapter.key)
    }) {
        sync_engine::SyncMode::Copy
    } else {
        sync_engine::configured_sync_mode(configured_mode)
    }
}

/// Whether the project skills directory of `agent` is also Antigravity's,
/// with that same Antigravity adapter `usable`.
fn project_dir_read_by_antigravity(
    agent: &str,
    adapters: &[tool_adapters::ToolAdapter],
    usable: impl Fn(&tool_adapters::ToolAdapter) -> bool,
) -> bool {
    let Some(dir) = adapters
        .iter()
        .find(|adapter| adapter.key == agent)
        .map(|adapter| adapter.project_relative_skills_dir())
        .filter(|dir| !dir.is_empty())
    else {
        return false;
    };
    adapters.iter().any(|adapter| {
        adapter.key == sync_engine::ANTIGRAVITY
            && adapter.project_relative_skills_dir() == dir
            && usable(adapter)
    })
}

fn linked_workspace_agent_key(rec: &ProjectRecord) -> String {
    rec.linked_agent_key
        .clone()
        .unwrap_or_else(|| slugify_skill_dir_name(&rec.name))
}

fn linked_workspace_agent_name(rec: &ProjectRecord) -> String {
    rec.linked_agent_name
        .clone()
        .unwrap_or_else(|| rec.name.clone())
}

pub(crate) fn scan_workspace_with_report(
    rec: &ProjectRecord,
    configs: &[project_scanner::AgentSkillConfig],
) -> project_scanner::WorkspaceScanReport {
    if rec.workspace_type == "linked" {
        let agent_key = linked_workspace_agent_key(rec);
        let agent_name = linked_workspace_agent_name(rec);
        let enabled_root = Path::new(&rec.path);
        match skill_identity::resolve_path_non_waking(enabled_root, true, false) {
            NonWakingPathStatus::Resolved { is_dir: true, .. } => {}
            _ => {
                return project_scanner::WorkspaceScanReport {
                    root_accessible: false,
                    ..Default::default()
                };
            }
        }

        // Guard with `resolve_path_non_waking` above, then scan using the
        // registered `enabled_root` path (not the canonicalized path) so
        // aliased system prefixes like macOS `/var -> /private/var` preserve
        // exact path parity with recorded `deployments.target_path` rows.
        let mut report = project_scanner::scan_linked_workspace_single_root(
            enabled_root,
            true,
            &agent_key,
            &agent_name,
            true,
        );

        if let Some(disabled_raw) = rec
            .disabled_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let disabled_root = Path::new(disabled_raw);
            match skill_identity::resolve_path_non_waking(disabled_root, true, true) {
                NonWakingPathStatus::Resolved { is_dir: true, .. } => {
                    let disabled_report = project_scanner::scan_linked_workspace_single_root(
                        disabled_root,
                        false,
                        &agent_key,
                        &agent_name,
                        true,
                    );
                    report.skills.extend(disabled_report.skills);
                    report.dangling_links.extend(disabled_report.dangling_links);
                    report.dir_reports.extend(disabled_report.dir_reports);
                }
                NonWakingPathStatus::MissingTail { .. } => {}
                NonWakingPathStatus::UnavailableOffline { reason }
                | NonWakingPathStatus::IoError(reason) => {
                    report.dir_reports.push(project_scanner::DirScanReport {
                        agent: agent_key,
                        relative_skills_dir: disabled_raw.to_string(),
                        complete: false,
                        error: Some(reason),
                    });
                }
                NonWakingPathStatus::HopLimitOrLoop { .. } => {
                    report.dir_reports.push(project_scanner::DirScanReport {
                        agent: agent_key,
                        relative_skills_dir: disabled_raw.to_string(),
                        complete: false,
                        error: Some(format!(
                            "disabled skills root exceeded symlink hop limit or looped: {disabled_raw}"
                        )),
                    });
                }
                NonWakingPathStatus::Broken { .. }
                | NonWakingPathStatus::Resolved { is_dir: false, .. } => {
                    report.dir_reports.push(project_scanner::DirScanReport {
                        agent: agent_key,
                        relative_skills_dir: disabled_raw.to_string(),
                        complete: false,
                        error: Some(format!(
                            "disabled skills root is not an accessible directory: {disabled_raw}"
                        )),
                    });
                }
            }
        }

        report
            .skills
            .sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
        return report;
    }

    let project_root = Path::new(&rec.path);
    match skill_identity::resolve_path_non_waking(project_root, true, false) {
        NonWakingPathStatus::Resolved { is_dir: true, .. } => {}
        _ => {
            return project_scanner::WorkspaceScanReport {
                root_accessible: false,
                ..Default::default()
            };
        }
    }
    project_scanner::scan_project_workspace(project_root, configs)
}

pub(crate) fn read_workspace_skills(
    rec: &ProjectRecord,
    configs: &[project_scanner::AgentSkillConfig],
) -> Vec<project_scanner::ProjectSkillInfo> {
    scan_workspace_with_report(rec, configs).skills
}

/// Resolve the enabled and disabled skills root directories for a given agent in a workspace.
fn resolve_agent_skills_roots(
    store: &SkillStore,
    rec: &ProjectRecord,
    agent: &str,
) -> Option<(PathBuf, Option<PathBuf>)> {
    if rec.workspace_type == "linked" {
        if linked_workspace_agent_key(rec) != agent {
            return None;
        }
        return Some((
            PathBuf::from(&rec.path),
            rec.disabled_path.as_ref().map(PathBuf::from),
        ));
    }

    let adapter = tool_adapters::all_tool_adapters(store)
        .into_iter()
        .find(|adapter| adapter.key == agent)?;
    let project_dir = adapter.project_relative_skills_dir();
    let skills_root = Path::new(&rec.path).join(project_dir);
    let disabled_root = Path::new(&rec.path).join(format!("{}-disabled", project_dir));
    Some((skills_root, Some(disabled_root)))
}

fn project_agent_targets_for_record(
    store: &SkillStore,
    rec: &ProjectRecord,
) -> Vec<ProjectAgentTargetDto> {
    if rec.workspace_type == "linked" {
        return vec![ProjectAgentTargetDto {
            key: linked_workspace_agent_key(rec),
            display_name: linked_workspace_agent_name(rec),
            enabled: true,
            installed: true,
            is_custom: false,
        }];
    }

    let disabled_tools: std::collections::HashSet<String> = store
        .get_setting("disabled_tools")
        .ok()
        .flatten()
        .and_then(|value| serde_json::from_str::<Vec<String>>(&value).ok())
        .unwrap_or_default()
        .into_iter()
        .collect();

    let adapters = tool_adapters::all_tool_adapters(store);
    agent_skill_configs(store)
        .into_iter()
        .map(|config| {
            // One row stands for every agent that reads this project directory
            // (Cline, Warp and GitLab Duo all read `.agents/skills`), under the
            // key of whichever comes first. It is usable while any of them is
            // installed and enabled, not only the one whose key it carries.
            let sharing: Vec<_> = adapters
                .iter()
                .filter(|adapter| {
                    adapter.project_relative_skills_dir() == config.relative_skills_dir
                })
                .collect();
            let installed: Vec<bool> = sharing
                .iter()
                .map(|adapter| adapter.is_installed())
                .collect();
            let any_installed = installed.contains(&true);
            // Count only the agents that are installed; with none installed the
            // row is unavailable anyway and reports that first.
            let enabled = sharing
                .iter()
                .zip(&installed)
                .filter(|(_, installed)| **installed || !any_installed)
                .any(|(adapter, _)| !disabled_tools.contains(&adapter.key));
            ProjectAgentTargetDto {
                enabled,
                installed: any_installed,
                is_custom: sharing.first().is_some_and(|adapter| adapter.is_custom),
                key: config.key,
                display_name: config.display_name,
            }
        })
        .collect()
}

fn detect_deployment_mode(path: &Path) -> &'static str {
    #[cfg(windows)]
    if junction::exists(path).unwrap_or(false) {
        return "junction";
    }
    if std::fs::symlink_metadata(path)
        .map(|meta| meta.file_type().is_symlink())
        .unwrap_or(false)
    {
        "symlink"
    } else {
        "copy"
    }
}

/// Precomputed `O(M)` index of managed central library skills so project scans
/// canonicalize each library path at most once per invocation instead of
/// `3 × O(S × M)` (`AGY-5`).
pub(crate) struct CenterSkillIndex<'a> {
    by_id: HashMap<&'a str, &'a SkillRecord>,
    canonical_by_id: HashMap<&'a str, PathBuf>,
    physical_by_id: HashMap<&'a str, PhysicalEntryId>,
    by_canonical_central: HashMap<PathBuf, &'a SkillRecord>,
    by_physical_central: HashMap<PhysicalEntryId, &'a SkillRecord>,
    by_raw_source_ref: HashMap<&'a str, &'a SkillRecord>,
    by_canonical_source_ref: HashMap<PathBuf, &'a SkillRecord>,
    by_unique_hash: HashMap<&'a str, Option<&'a SkillRecord>>,
    by_central_dir_lower: HashMap<String, Vec<&'a SkillRecord>>,
    by_slug_name_lower: HashMap<String, Vec<&'a SkillRecord>>,
}

impl<'a> CenterSkillIndex<'a> {
    pub(crate) fn new(all_managed: &'a [SkillRecord]) -> Self {
        let mut by_id = HashMap::with_capacity(all_managed.len());
        let mut canonical_by_id = HashMap::with_capacity(all_managed.len());
        let mut physical_by_id = HashMap::with_capacity(all_managed.len());
        let mut by_canonical_central = HashMap::with_capacity(all_managed.len());
        let mut by_physical_central = HashMap::with_capacity(all_managed.len());
        let mut by_raw_source_ref = HashMap::new();
        let mut by_canonical_source_ref = HashMap::new();
        let mut by_unique_hash: HashMap<&'a str, Option<&'a SkillRecord>> = HashMap::new();
        let mut by_central_dir_lower: HashMap<String, Vec<&'a SkillRecord>> = HashMap::new();
        let mut by_slug_name_lower: HashMap<String, Vec<&'a SkillRecord>> = HashMap::new();

        for managed in all_managed {
            by_id.insert(managed.id.as_str(), managed);

            if let Some(canon) =
                skill_identity::canonicalize_dir_non_waking(Path::new(&managed.central_path))
            {
                if let Some(pid) = skill_identity::physical_entry_id_non_waking(&canon) {
                    physical_by_id.insert(managed.id.as_str(), pid);
                    by_physical_central.entry(pid).or_insert(managed);
                }
                canonical_by_id.insert(managed.id.as_str(), canon.clone());
                by_canonical_central.entry(canon).or_insert(managed);
            }

            if let Some(source_ref) = managed.source_ref.as_deref() {
                by_raw_source_ref.entry(source_ref).or_insert(managed);
                // Avoid filesystem syscalls on git/http URLs and offline roots.
                let looks_like_url = source_ref.starts_with("http://")
                    || source_ref.starts_with("https://")
                    || source_ref.starts_with("git@");
                if !looks_like_url {
                    if let Some(canon) =
                        skill_identity::canonicalize_existing_non_waking(Path::new(source_ref))
                    {
                        by_canonical_source_ref.entry(canon).or_insert(managed);
                    }
                }
            }

            if let Some(hash) = managed.content_hash.as_deref() {
                by_unique_hash
                    .entry(hash)
                    .and_modify(|slot| *slot = None)
                    .or_insert(Some(managed));
            }

            if let Some(dir_name) = Path::new(&managed.central_path).file_name() {
                by_central_dir_lower
                    .entry(dir_name.to_string_lossy().to_ascii_lowercase())
                    .or_default()
                    .push(managed);
            }

            by_slug_name_lower
                .entry(slugify_skill_dir_name(&managed.name).to_ascii_lowercase())
                .or_default()
                .push(managed);
        }

        Self {
            by_id,
            canonical_by_id,
            physical_by_id,
            by_canonical_central,
            by_physical_central,
            by_raw_source_ref,
            by_canonical_source_ref,
            by_unique_hash,
            by_central_dir_lower,
            by_slug_name_lower,
        }
    }

    pub(crate) fn by_id(&self, id: &str) -> Option<&'a SkillRecord> {
        self.by_id.get(id).copied()
    }

    /// Match a symlink or junction strictly by its non-waking physical/canonical
    /// destination inside the central library (`CODEX-12`, `CODEX-W10-W2-4`):
    /// never falls back to name/hash heuristics.
    pub(crate) fn match_symlink_to_center(&self, skill_path: &Path) -> Option<&'a SkillRecord> {
        let resolved = match skill_identity::resolve_path_non_waking(skill_path, true, false) {
            NonWakingPathStatus::Resolved {
                resolved_path,
                is_dir: true,
                ..
            } => resolved_path,
            _ => return None,
        };
        if let Some(pid) = skill_identity::physical_entry_id_non_waking(&resolved) {
            if let Some(managed) = self.by_physical_central.get(&pid).copied() {
                return Some(managed);
            }
        }
        let canon = skill_identity::canonicalize_dir_non_waking(&resolved)?;
        self.by_canonical_central.get(&canon).copied()
    }

    /// Check whether a symlink or junction still points to the bound managed
    /// skill's physical/canonical central directory.
    pub(crate) fn symlink_matches_skill(&self, skill_path: &Path, skill_id: &str) -> bool {
        let resolved = match skill_identity::resolve_path_non_waking(skill_path, true, false) {
            NonWakingPathStatus::Resolved {
                resolved_path,
                is_dir: true,
                ..
            } => resolved_path,
            _ => return false,
        };
        if let (Some(expected_pid), Some(actual_pid)) = (
            self.physical_by_id.get(skill_id),
            skill_identity::physical_entry_id_non_waking(&resolved),
        ) {
            return expected_pid == &actual_pid;
        }
        let Some(expected) = self.canonical_by_id.get(skill_id) else {
            return false;
        };
        skill_identity::canonicalize_dir_non_waking(&resolved)
            .is_some_and(|canon| &canon == expected)
    }

    /// Heuristic library match for copy-mode directories (same precedence as
    /// `find_best_center_match`, backed by `O(1)` index lookups).
    pub(crate) fn match_copy_to_center(
        &self,
        skill: &project_scanner::ProjectSkillInfo,
    ) -> Option<&'a SkillRecord> {
        if let Some(managed) = self.by_raw_source_ref.get(skill.path.as_str()).copied() {
            return Some(managed);
        }
        if let Some(canon) = skill_identity::canonicalize_dir_non_waking(Path::new(&skill.path)) {
            if let Some(managed) = self.by_canonical_source_ref.get(&canon).copied() {
                return Some(managed);
            }
        }

        let skill_hash = skill.content_hash.as_deref();
        if let Some(hash) = skill_hash {
            if let Some(Some(managed)) = self.by_unique_hash.get(hash) {
                return Some(*managed);
            }
        }

        let dir_lower = skill.dir_name.to_ascii_lowercase();
        if let Some(candidates) = self.by_central_dir_lower.get(&dir_lower) {
            if let Some(managed) = unique_center_match(candidates, skill_hash) {
                return Some(managed);
            }
        }

        if let Some(candidates) = self.by_slug_name_lower.get(&dir_lower) {
            if let Some(managed) = unique_center_match(candidates, skill_hash) {
                return Some(managed);
            }
        }

        None
    }

    /// Match a project skill when no prior DB deployment or disposition exists.
    pub(crate) fn match_skill(
        &self,
        skill: &project_scanner::ProjectSkillInfo,
        mode: &str,
    ) -> Option<&'a SkillRecord> {
        if matches!(mode, "symlink" | "junction") {
            self.match_symlink_to_center(Path::new(&skill.path))
        } else {
            self.match_copy_to_center(skill)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn reconcile_single_target_entries_in_conn(
    conn: &rusqlite::Connection,
    target_id: &str,
    skills: &[(usize, &project_scanner::ProjectSkillInfo)],
    dangling: &[&project_scanner::DanglingSkillEntry],
    dir_complete: bool,
    scan_observed_at_ms: i64,
    index: &CenterSkillIndex<'_>,
    now: i64,
    resolved_matches: &mut HashMap<usize, Option<String>>,
) -> rusqlite::Result<()> {
    let existing_deployments =
        target_registry::list_deployments_for_target_in_conn(conn, target_id)?;
    let existing_entries = target_registry::list_target_entries_in_conn(conn, Some(target_id))?;

    // When both `<dir>/foo` (`enabled=true`) and `<dir>-disabled/foo` (`enabled=false`)
    // exist simultaneously (`AGY-7`), `enabled=true` always wins and is never
    // overwritten by the disabled shadow.
    let mut effective_skills: std::collections::BTreeMap<
        String,
        (usize, &project_scanner::ProjectSkillInfo),
    > = std::collections::BTreeMap::new();
    let mut shadowed_disabled: Vec<(usize, &project_scanner::ProjectSkillInfo)> = Vec::new();
    for &(idx, skill) in skills {
        let rel_path = target_registry::normalize_relative_path(&skill.relative_path);
        match effective_skills.get(&rel_path) {
            Some(&(prev_idx, prev)) => {
                if !prev.enabled && skill.enabled {
                    shadowed_disabled.push((prev_idx, prev));
                    effective_skills.insert(rel_path, (idx, skill));
                } else {
                    shadowed_disabled.push((idx, skill));
                }
            }
            None => {
                effective_skills.insert(rel_path, (idx, skill));
            }
        }
    }

    let mut seen_deployment_ids: std::collections::HashSet<String> =
        std::collections::HashSet::new();
    let mut seen_entry_paths: std::collections::HashSet<String> = std::collections::HashSet::new();

    for (rel_path, (skill_idx, skill)) in &effective_skills {
        let mode = detect_deployment_mode(Path::new(&skill.path));
        let is_link = matches!(mode, "symlink" | "junction");

        // 1. Respect explicit user dispositions (`external_owned` / `ignored`) before
        //    any heuristic matching or deployment creation (`AGY-7`, `CODEX-11`).
        let existing_entry = existing_entries
            .iter()
            .find(|e| e.relative_path == *rel_path);
        if let Some(entry) = existing_entry {
            if matches!(
                entry.user_disposition,
                UserDisposition::ExternalOwned | UserDisposition::Ignored
            ) {
                seen_entry_paths.insert(rel_path.clone());
                let observation = TargetEntryRecord {
                    id: entry.id.clone(),
                    target_id: target_id.to_string(),
                    relative_path: rel_path.clone(),
                    found_path: skill.path.clone(),
                    frontmatter_name: Some(skill.name.clone()),
                    fingerprint: skill.content_hash.clone(),
                    ownership_class: entry.ownership_class,
                    matched_skill_id: entry.matched_skill_id.clone(),
                    user_disposition: entry.user_disposition,
                    owner_hint: entry.owner_hint.clone(),
                    link_target: entry.link_target.clone(),
                    first_seen_at: entry.first_seen_at,
                    last_seen_at: now,
                };
                target_registry::upsert_target_entry_observation_in_conn(conn, &observation)?;
                resolved_matches.insert(*skill_idx, None);
                continue;
            }
        }

        // 2. Preserve existing deployment identity and last-sync metadata (`CODEX-12`).
        let existing_dep = existing_deployments
            .iter()
            .find(|d| d.relative_path == *rel_path);
        if let Some(existing_dep) = existing_dep {
            seen_deployment_ids.insert(existing_dep.id.clone());
            if is_link {
                if index.symlink_matches_skill(Path::new(&skill.path), &existing_dep.skill_id) {
                    let record = DeploymentRecord {
                        id: existing_dep.id.clone(),
                        skill_id: existing_dep.skill_id.clone(),
                        target_id: target_id.to_string(),
                        relative_path: rel_path.clone(),
                        target_path: skill.path.clone(),
                        mode: mode.to_string(),
                        enabled: skill.enabled,
                        status: "ok".to_string(),
                        synced_at: existing_dep.synced_at,
                        last_error: None,
                        source_hash: existing_dep.source_hash.clone(),
                        deployed_tree_oid: existing_dep.deployed_tree_oid.clone(),
                    };
                    target_registry::upsert_deployment_in_conn(conn, &record, false).map_err(
                        |err| {
                            rusqlite::Error::ToSqlConversionFailure(Box::new(std::io::Error::other(
                                err.to_string(),
                            )))
                        },
                    )?;
                    resolved_matches.insert(*skill_idx, Some(existing_dep.skill_id.clone()));
                } else {
                    // Symlink/junction now points somewhere else: keep row as `foreign_replaced`
                    // rather than silently rebinding by name or hash.
                    let record = DeploymentRecord {
                        id: existing_dep.id.clone(),
                        skill_id: existing_dep.skill_id.clone(),
                        target_id: target_id.to_string(),
                        relative_path: rel_path.clone(),
                        target_path: skill.path.clone(),
                        mode: mode.to_string(),
                        enabled: skill.enabled,
                        status: "foreign_replaced".to_string(),
                        synced_at: existing_dep.synced_at,
                        last_error: Some(
                            "Symlink target no longer points to bound library skill".to_string(),
                        ),
                        source_hash: existing_dep.source_hash.clone(),
                        deployed_tree_oid: existing_dep.deployed_tree_oid.clone(),
                    };
                    target_registry::upsert_deployment_in_conn(conn, &record, false).map_err(
                        |err| {
                            rusqlite::Error::ToSqlConversionFailure(Box::new(std::io::Error::other(
                                err.to_string(),
                            )))
                        },
                    )?;
                    resolved_matches.insert(*skill_idx, None);
                }
            } else {
                // Copy directory on disk: preserve bound `skill_id`, `synced_at`,
                // `source_hash`, and `deployed_tree_oid` across edits and rescans.
                let record = DeploymentRecord {
                    id: existing_dep.id.clone(),
                    skill_id: existing_dep.skill_id.clone(),
                    target_id: target_id.to_string(),
                    relative_path: rel_path.clone(),
                    target_path: skill.path.clone(),
                    mode: mode.to_string(),
                    enabled: skill.enabled,
                    status: "ok".to_string(),
                    synced_at: existing_dep.synced_at,
                    last_error: None,
                    source_hash: existing_dep.source_hash.clone(),
                    deployed_tree_oid: existing_dep.deployed_tree_oid.clone(),
                };
                target_registry::upsert_deployment_in_conn(conn, &record, false).map_err(|err| {
                    rusqlite::Error::ToSqlConversionFailure(Box::new(std::io::Error::other(
                        err.to_string(),
                    )))
                })?;
                let matched_id = index
                    .by_id(&existing_dep.skill_id)
                    .map(|m| m.id.clone());
                resolved_matches.insert(*skill_idx, matched_id);
            }
            continue;
        }

        // 3. Newly discovered entry (not yet tracked in `deployments`).
        if is_link {
            if let Some(managed) = index.match_symlink_to_center(Path::new(&skill.path)) {
                let record = DeploymentRecord {
                    id: uuid::Uuid::new_v4().to_string(),
                    skill_id: managed.id.clone(),
                    target_id: target_id.to_string(),
                    relative_path: rel_path.clone(),
                    target_path: skill.path.clone(),
                    mode: mode.to_string(),
                    enabled: skill.enabled,
                    status: "ok".to_string(),
                    synced_at: skill.last_modified_at.or(Some(now)),
                    last_error: None,
                    source_hash: managed.content_hash.clone(),
                    deployed_tree_oid: None,
                };
                let saved = target_registry::upsert_deployment_in_conn(conn, &record, false)
                    .map_err(|err| {
                        rusqlite::Error::ToSqlConversionFailure(Box::new(std::io::Error::other(
                            err.to_string(),
                        )))
                    })?;
                seen_deployment_ids.insert(saved.id);
                target_registry::delete_target_entry_by_path_in_conn(conn, target_id, rel_path)?;
                resolved_matches.insert(*skill_idx, Some(managed.id.clone()));
            } else {
                // Foreign symlink/junction pointing outside the library: never fall
                // back to name/hash matching (`CODEX-12`).
                seen_entry_paths.insert(rel_path.clone());
                let entry = TargetEntryRecord {
                    id: existing_entry
                        .map(|e| e.id.clone())
                        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
                    target_id: target_id.to_string(),
                    relative_path: rel_path.clone(),
                    found_path: skill.path.clone(),
                    frontmatter_name: Some(skill.name.clone()),
                    fingerprint: skill.content_hash.clone(),
                    ownership_class: OwnershipClass::ThirdParty,
                    matched_skill_id: None,
                    user_disposition: UserDisposition::Inbox,
                    owner_hint: None,
                    link_target: None,
                    first_seen_at: existing_entry.map(|e| e.first_seen_at).unwrap_or(now),
                    last_seen_at: now,
                };
                target_registry::upsert_target_entry_observation_in_conn(conn, &entry)?;
                resolved_matches.insert(*skill_idx, None);
            }
        } else if let Some(managed) = index.match_copy_to_center(skill) {
            let record = DeploymentRecord {
                id: uuid::Uuid::new_v4().to_string(),
                skill_id: managed.id.clone(),
                target_id: target_id.to_string(),
                relative_path: rel_path.clone(),
                target_path: skill.path.clone(),
                mode: mode.to_string(),
                enabled: skill.enabled,
                status: "ok".to_string(),
                synced_at: skill.last_modified_at.or(Some(now)),
                last_error: None,
                source_hash: managed.content_hash.clone(),
                deployed_tree_oid: None,
            };
            let saved = target_registry::upsert_deployment_in_conn(conn, &record, false).map_err(
                |err| {
                    rusqlite::Error::ToSqlConversionFailure(Box::new(std::io::Error::other(
                        err.to_string(),
                    )))
                },
            )?;
            seen_deployment_ids.insert(saved.id);
            target_registry::delete_target_entry_by_path_in_conn(conn, target_id, rel_path)?;
            resolved_matches.insert(*skill_idx, Some(managed.id.clone()));
        } else {
            seen_entry_paths.insert(rel_path.clone());
            let entry = TargetEntryRecord {
                id: existing_entry
                    .map(|e| e.id.clone())
                    .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
                target_id: target_id.to_string(),
                relative_path: rel_path.clone(),
                found_path: skill.path.clone(),
                frontmatter_name: Some(skill.name.clone()),
                fingerprint: skill.content_hash.clone(),
                ownership_class: OwnershipClass::AgentAuthored,
                matched_skill_id: None,
                user_disposition: UserDisposition::Inbox,
                owner_hint: None,
                link_target: None,
                first_seen_at: existing_entry.map(|e| e.first_seen_at).unwrap_or(now),
                last_seen_at: now,
            };
            target_registry::upsert_target_entry_observation_in_conn(conn, &entry)?;
            resolved_matches.insert(*skill_idx, None);
        }
    }

    // Populate DTO matches for any shadowed disabled duplicates without writing to DB.
    for (shadow_idx, shadow) in shadowed_disabled {
        let mode = detect_deployment_mode(Path::new(&shadow.path));
        let matched_id = index.match_skill(shadow, mode).map(|m| m.id.clone());
        resolved_matches.insert(shadow_idx, matched_id);
    }

    // 4. Preserve dangling tracked symlinks/junctions as `status = 'missing'` (`CODEX-13`).
    let mut effective_dangling: std::collections::BTreeMap<
        String,
        &project_scanner::DanglingSkillEntry,
    > = std::collections::BTreeMap::new();
    for item in dangling {
        let rel_path = target_registry::normalize_relative_path(&item.relative_path);
        if effective_skills.contains_key(&rel_path) {
            continue;
        }
        match effective_dangling.get(&rel_path) {
            Some(prev) if prev.enabled && !item.enabled => {}
            _ => {
                effective_dangling.insert(rel_path, item);
            }
        }
    }

    for (rel_path, item) in &effective_dangling {
        if let Some(existing_dep) = existing_deployments
            .iter()
            .find(|d| d.relative_path == *rel_path && !seen_deployment_ids.contains(&d.id))
        {
            seen_deployment_ids.insert(existing_dep.id.clone());
            let record = DeploymentRecord {
                id: existing_dep.id.clone(),
                skill_id: existing_dep.skill_id.clone(),
                target_id: target_id.to_string(),
                relative_path: rel_path.clone(),
                target_path: item.path.clone(),
                mode: existing_dep.mode.clone(),
                enabled: item.enabled,
                status: "missing".to_string(),
                synced_at: existing_dep.synced_at,
                last_error: Some("Dangling symlink or junction target".to_string()),
                source_hash: existing_dep.source_hash.clone(),
                deployed_tree_oid: existing_dep.deployed_tree_oid.clone(),
            };
            target_registry::upsert_deployment_in_conn(conn, &record, false).map_err(|err| {
                rusqlite::Error::ToSqlConversionFailure(Box::new(std::io::Error::other(
                    err.to_string(),
                )))
            })?;
        }
        if existing_entries.iter().any(|e| e.relative_path == *rel_path) {
            seen_entry_paths.insert(rel_path.clone());
        }
    }

    // 5. Prune stale rows ONLY when the directory scan completed without I/O errors (`CODEX-13`)
    //    and the row was not created/updated after this scan started (`M4`).
    if dir_complete {
        for stale in existing_deployments {
            let committed_after_scan = scan_observed_at_ms > 0
                && stale.synced_at.is_some_and(|ts| ts > scan_observed_at_ms);
            if !seen_deployment_ids.contains(&stale.id) && !committed_after_scan {
                target_registry::delete_deployment_in_conn(conn, &stale.id)?;
            }
        }
        for stale in existing_entries {
            let observed_after_scan =
                scan_observed_at_ms > 0 && stale.last_seen_at > scan_observed_at_ms;
            if !seen_entry_paths.contains(&stale.relative_path) && !observed_after_scan {
                target_registry::delete_target_entry_in_conn(conn, &stale.id)?;
            }
        }
    }

    Ok(())
}

/// Process-wide per-project mutex map serializing `scan -> reconcile` so
/// concurrent readers cannot interleave an older observation after a newer commit (M4).
static PROJECT_RECONCILE_LOCKS: OnceLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> =
    OnceLock::new();

fn project_reconcile_lock(project_id: &str) -> Arc<Mutex<()>> {
    let map = PROJECT_RECONCILE_LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .entry(project_id.to_string())
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

fn project_reconcile_epoch_key(project_id: &str) -> String {
    format!("project_reconcile_epoch:{project_id}")
}

fn project_reconcile_proc_key(project_id: &str) -> String {
    format!("project_reconcile_proc:{project_id}")
}

fn legacy_project_reconcile_gen_key(project_id: &str) -> String {
    format!("project_reconcile_gen:{project_id}")
}

fn read_project_reconcile_epoch(store: &SkillStore, project_id: &str) -> u64 {
    store
        .get_setting(&project_reconcile_epoch_key(project_id))
        .ok()
        .flatten()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0)
}

fn parse_proc_reconcile_token(raw: &str) -> Option<(&str, u64)> {
    let (boot_id, gen_str) = raw.rsplit_once(':')?;
    let gen = gen_str.parse::<u64>().ok()?;
    Some((boot_id, gen))
}

/// Increment `project_reconcile_epoch:<project_id>` inside an active SQLite
/// write transaction so any in-flight workspace scan started before a direct
/// `target_deploy` mutation is rejected as stale (`AGY-W8-W1-2`, `CODEX-W8-W1-7`).
pub(crate) fn bump_project_reconcile_epoch_in_conn(
    conn: &rusqlite::Connection,
    project_id: &str,
) -> rusqlite::Result<u64> {
    let epoch_key = project_reconcile_epoch_key(project_id);
    let current_epoch: u64 = conn
        .query_row(
            "SELECT value FROM settings WHERE key = ?1",
            rusqlite::params![&epoch_key],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0);
    let next_epoch = current_epoch.saturating_add(1);
    write_project_reconcile_markers(conn, project_id, next_epoch, "", 0)?;
    Ok(next_epoch)
}

fn write_project_reconcile_markers(
    conn: &rusqlite::Connection,
    project_id: &str,
    next_epoch: u64,
    process_boot_id: &str,
    observed_gen: u64,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO settings (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        rusqlite::params![project_reconcile_epoch_key(project_id), next_epoch.to_string()],
    )?;
    if !process_boot_id.is_empty() && observed_gen > 0 {
        conn.execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            rusqlite::params![
                project_reconcile_proc_key(project_id),
                format!("{process_boot_id}:{observed_gen}"),
            ],
        )?;
    }
    conn.execute(
        "DELETE FROM settings WHERE key = ?1",
        rusqlite::params![legacy_project_reconcile_gen_key(project_id)],
    )?;
    Ok(())
}

/// Serialize filesystem observation and DB reconciliation for one project (M4).
fn scan_and_reconcile_project(
    store: &SkillStore,
    record: &ProjectRecord,
    index: &CenterSkillIndex<'_>,
    configs: &[project_scanner::AgentSkillConfig],
) -> Result<project_scanner::WorkspaceScanReport, AppError> {
    let lock = project_reconcile_lock(&record.id);
    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    let pre_scan_epoch = read_project_reconcile_epoch(store, &record.id);
    let mut scan = scan_workspace_with_report(record, configs);
    scan.pre_scan_db_epoch = Some(pre_scan_epoch);
    reconcile_project_deployments_from_scan(store, record, &mut scan, index, configs)?;
    Ok(scan)
}

/// Reconcile a project's or linked workspace's scanned skills into the unified
/// `deployment_targets`, `deployments`, and `target_entries` tables inside one
/// atomic transaction, populating `scan.skills[*].center_skill_id` in the same pass.
pub(crate) fn reconcile_project_deployments_from_scan(
    store: &SkillStore,
    record: &ProjectRecord,
    scan: &mut project_scanner::WorkspaceScanReport,
    index: &CenterSkillIndex<'_>,
    configs: &[project_scanner::AgentSkillConfig],
) -> Result<(), AppError> {
    if !scan.root_accessible {
        // Offline / unreadable workspace root: preserve durable DB records (`CODEX-13`).
        return Ok(());
    }

    let now = chrono::Utc::now().timestamp_millis();
    let epoch_key = project_reconcile_epoch_key(&record.id);
    let proc_key = project_reconcile_proc_key(&record.id);
    let mut resolved_matches: HashMap<usize, Option<String>> =
        HashMap::with_capacity(scan.skills.len());
    let mut skipped_stale = false;

    store
        .in_write_transaction(|conn| {
            // Reject stale scans ONLY when:
            // 1. A concurrent DB commit advanced `project_reconcile_epoch:<id>` after
            //    this scan started (cross-process or intra-process race), OR
            // 2. An earlier raw scan from the SAME process (`process_boot_id`) arrives
            //    after a newer scan in this same process already committed (M4).
            let current_db_epoch: u64 = conn
                .query_row(
                    "SELECT value FROM settings WHERE key = ?1",
                    rusqlite::params![&epoch_key],
                    |row| row.get::<_, String>(0),
                )
                .optional()?
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0);
            let last_proc: Option<String> = conn
                .query_row(
                    "SELECT value FROM settings WHERE key = ?1",
                    rusqlite::params![&proc_key],
                    |row| row.get::<_, String>(0),
                )
                .optional()?;

            let epoch_stale = scan
                .pre_scan_db_epoch
                .is_some_and(|pre| pre < current_db_epoch);
            let same_proc_stale = !scan.process_boot_id.is_empty()
                && scan.observed_gen > 0
                && last_proc
                    .as_deref()
                    .and_then(parse_proc_reconcile_token)
                    .is_some_and(|(last_boot, last_gen)| {
                        last_boot == scan.process_boot_id && last_gen > scan.observed_gen
                    });
            if epoch_stale || same_proc_stale {
                skipped_stale = true;
                return Ok(());
            }

            let next_epoch = current_db_epoch.saturating_add(1);
            let existing_targets =
                target_registry::list_deployment_targets_for_project_in_conn(conn, &record.id)?;

            if record.workspace_type == "linked" {
                let target_id = target_registry::linked_workspace_target_id(&record.id);
                let existing = existing_targets.iter().find(|t| t.id == target_id);
                let target = DeploymentTargetRecord {
                    id: target_id,
                    kind: TargetKind::LinkedWorkspace,
                    agent_key: linked_workspace_agent_key(record),
                    instance_key: None,
                    project_id: Some(record.id.clone()),
                    display_name: linked_workspace_agent_name(record),
                    skills_dir: record.path.clone(),
                    disabled_dir: record.disabled_path.clone(),
                    recursive_scan: true,
                    sync_mode_override: existing.and_then(|t| t.sync_mode_override.clone()),
                    auto_link_identical: existing.is_some_and(|t| t.auto_link_identical),
                    discovery_source: "linked".to_string(),
                    enabled: existing.map(|t| t.enabled).unwrap_or(true),
                    hidden: existing.is_some_and(|t| t.hidden),
                    created_at: existing.map(|t| t.created_at).unwrap_or(record.created_at),
                    updated_at: now,
                };
                let saved = target_registry::upsert_deployment_target_in_conn(conn, &target)?;
                let refs: Vec<(usize, &project_scanner::ProjectSkillInfo)> =
                    scan.skills.iter().enumerate().collect();
                let dangling_refs: Vec<&project_scanner::DanglingSkillEntry> =
                    scan.dangling_links.iter().collect();
                let dir_complete = scan.is_agent_dir_complete(&linked_workspace_agent_key(record));
                reconcile_single_target_entries_in_conn(
                    conn,
                    &saved.id,
                    &refs,
                    &dangling_refs,
                    dir_complete,
                    scan.observed_at_ms,
                    index,
                    now,
                    &mut resolved_matches,
                )?;
                write_project_reconcile_markers(
                    conn,
                    &record.id,
                    next_epoch,
                    &scan.process_boot_id,
                    scan.observed_gen,
                )?;
                return Ok(());
            }

            let mut skills_by_agent: HashMap<&str, Vec<(usize, &project_scanner::ProjectSkillInfo)>> =
                HashMap::new();
            for (idx, skill) in scan.skills.iter().enumerate() {
                skills_by_agent
                    .entry(skill.agent.as_str())
                    .or_default()
                    .push((idx, skill));
            }
            let mut dangling_by_agent: HashMap<&str, Vec<&project_scanner::DanglingSkillEntry>> =
                HashMap::new();
            for item in &scan.dangling_links {
                dangling_by_agent
                    .entry(item.agent.as_str())
                    .or_default()
                    .push(item);
            }

            let mut active_target_ids: std::collections::HashSet<String> =
                std::collections::HashSet::new();
            let mut completed_target_ids: std::collections::HashSet<String> =
                std::collections::HashSet::new();

            for config in configs {
                let target_id = target_registry::project_dir_target_id(
                    &record.id,
                    &config.relative_skills_dir,
                );
                let agent_skills = skills_by_agent
                    .get(config.key.as_str())
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let agent_dangling = dangling_by_agent
                    .get(config.key.as_str())
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let dir_complete = scan.is_agent_dir_complete(&config.key);
                if dir_complete {
                    completed_target_ids.insert(target_id.clone());
                }

                let existing = existing_targets.iter().find(|t| t.id == target_id);
                if agent_skills.is_empty() && agent_dangling.is_empty() {
                    if let Some(existing_target) = existing {
                        let committed_after_scan = scan.observed_at_ms > 0
                            && (existing_target.updated_at > scan.observed_at_ms
                                || target_registry::list_deployments_for_target_in_conn(
                                    conn,
                                    &existing_target.id,
                                )?
                                .iter()
                                .any(|d| d.synced_at.is_some_and(|ts| ts > scan.observed_at_ms)));
                        if !dir_complete || committed_after_scan {
                            // Directory hit an I/O error or received a newer write: preserve existing rows.
                            active_target_ids.insert(existing_target.id.clone());
                        }
                    }
                    continue;
                }

                let skills_dir = Path::new(&record.path)
                    .join(&config.relative_skills_dir)
                    .to_string_lossy()
                    .to_string();
                let disabled_dir = Some(
                    Path::new(&record.path)
                        .join(format!("{}-disabled", &config.relative_skills_dir))
                        .to_string_lossy()
                        .to_string(),
                );

                let target = DeploymentTargetRecord {
                    id: existing.map(|t| t.id.clone()).unwrap_or(target_id),
                    kind: TargetKind::ProjectDir,
                    agent_key: config.key.clone(),
                    instance_key: Some(config.relative_skills_dir.clone()),
                    project_id: Some(record.id.clone()),
                    display_name: format!("{} ({})", record.name, config.relative_skills_dir),
                    skills_dir,
                    disabled_dir,
                    recursive_scan: true,
                    sync_mode_override: existing.and_then(|t| t.sync_mode_override.clone()),
                    auto_link_identical: existing.is_some_and(|t| t.auto_link_identical),
                    discovery_source: "project".to_string(),
                    enabled: existing.map(|t| t.enabled).unwrap_or(true),
                    hidden: existing.is_some_and(|t| t.hidden),
                    created_at: existing.map(|t| t.created_at).unwrap_or(now),
                    updated_at: now,
                };
                let saved = target_registry::upsert_deployment_target_in_conn(conn, &target)?;
                reconcile_single_target_entries_in_conn(
                    conn,
                    &saved.id,
                    agent_skills,
                    agent_dangling,
                    dir_complete,
                    scan.observed_at_ms,
                    index,
                    now,
                    &mut resolved_matches,
                )?;

                // Keep the target active if it has live skills, remaining deployments
                // (e.g. dangling `missing` rows), or tracked entries, or if the scan was incomplete.
                let still_has_rows = !agent_skills.is_empty()
                    || !dir_complete
                    || !target_registry::list_deployments_for_target_in_conn(conn, &saved.id)?
                        .is_empty()
                    || !target_registry::list_target_entries_in_conn(conn, Some(&saved.id))?
                        .is_empty();
                if still_has_rows {
                    active_target_ids.insert(saved.id);
                }
            }

            for old_target in existing_targets {
                if old_target.kind == TargetKind::ProjectDir
                    && !active_target_ids.contains(&old_target.id)
                    && completed_target_ids.contains(&old_target.id)
                {
                    target_registry::delete_deployment_target_in_conn(conn, &old_target.id)?;
                }
            }

            write_project_reconcile_markers(
                conn,
                &record.id,
                next_epoch,
                &scan.process_boot_id,
                scan.observed_gen,
            )?;

            Ok(())
        })
        .map_err(AppError::db)?;

    for (idx, skill) in scan.skills.iter_mut().enumerate() {
        let matched_id = if !skipped_stale {
            resolved_matches.remove(&idx).flatten()
        } else {
            let mode = detect_deployment_mode(Path::new(&skill.path));
            index.match_skill(skill, mode).map(|m| m.id.clone())
        };
        skill.in_center = matched_id.is_some();
        skill.center_skill_id = matched_id;
    }

    Ok(())
}

/// Device-local setting marking that initial post-v10 project reconciliation has
/// scanned every registered project at least once while accessible (`CODEX-23`).
const PROJECTS_V10_RECONCILED_KEY: &str = "projects_v10_reconciled";

/// Result of loading authoritative unified deployment projections across SQLite
/// plus (when `projects_v10_reconciled != "1"`) strictly read-only, non-waking
/// in-memory synthesis of registered projects and linked workspaces
/// (`AGY-W10-W2-1`, `CODEX-W10-W2-1`, `CODEX-W10-W2-4`, `CODEX-W10-W2-5`).
#[derive(Debug, Clone)]
pub struct ReadOnlyProjectionsReport {
    pub projections: Vec<target_registry::SkillDeploymentProjection>,
    pub projects_v10_reconciled: bool,
    pub has_uninspected_offline_project_root: bool,
    pub incomplete_project_evidence: bool,
    pub uninspected_project_ids: Vec<String>,
    pub scanned_project_roots: usize,
}

static READ_ONLY_PROJECT_SCAN_COUNTER: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Reset and read the process-local read-only project scan counter for
/// single-snapshot regression tests (`AGY-W10-W2-7`, `CODEX-W10-W2-8`).
pub fn reset_read_only_project_scan_count() {
    READ_ONLY_PROJECT_SCAN_COUNTER.store(0, std::sync::atomic::Ordering::SeqCst);
}

pub fn read_only_project_scan_count() -> usize {
    READ_ONLY_PROJECT_SCAN_COUNTER.load(std::sync::atomic::Ordering::SeqCst)
}

/// Authoritative, strictly read-only unified deployment projection loader.
///
/// Never writes to SQLite and never wakes stopped WSL distributions or offline
/// roots. Uses the exact same `CenterSkillIndex` physical-link / unambiguous-copy
/// rules and recursive per-root linked-workspace scan as full reconciliation.
pub fn load_authoritative_deployment_projections_read_only(
    store: &SkillStore,
    all_managed: &[SkillRecord],
) -> Result<ReadOnlyProjectionsReport, AppError> {
    let mut projections = store
        .list_all_skill_deployment_projections()
        .map_err(AppError::db)?;
    let projects_v10_reconciled = store
        .get_setting(PROJECTS_V10_RECONCILED_KEY)
        .ok()
        .flatten()
        .as_deref()
        == Some("1");
    if projects_v10_reconciled {
        return Ok(ReadOnlyProjectionsReport {
            projections,
            projects_v10_reconciled: true,
            has_uninspected_offline_project_root: false,
            incomplete_project_evidence: false,
            uninspected_project_ids: Vec::new(),
            scanned_project_roots: 0,
        });
    }

    let projects = store.get_all_projects().map_err(AppError::db)?;
    if projects.is_empty() {
        return Ok(ReadOnlyProjectionsReport {
            projections,
            projects_v10_reconciled: false,
            has_uninspected_offline_project_root: false,
            incomplete_project_evidence: false,
            uninspected_project_ids: Vec::new(),
            scanned_project_roots: 0,
        });
    }

    let index = CenterSkillIndex::new(all_managed);
    let configs = agent_skill_configs(store);
    let mut has_uninspected_offline_project_root = false;
    let mut uninspected_project_ids = Vec::new();
    let mut scanned_project_roots = 0usize;

    for project in &projects {
        scanned_project_roots += 1;
        READ_ONLY_PROJECT_SCAN_COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let scan = scan_workspace_with_report(project, &configs);
        if !scan.root_accessible || !scan.is_complete() {
            has_uninspected_offline_project_root = true;
            uninspected_project_ids.push(project.id.clone());
        }
        if !scan.root_accessible {
            continue;
        }

        let target_kind = if project.workspace_type == "linked" {
            TargetKind::LinkedWorkspace
        } else {
            TargetKind::ProjectDir
        };

        // Mirror `reconcile_single_target_entries_in_conn`: when both an
        // enabled and disabled entry share a normalized `(target_id, rel_path)`,
        // the enabled entry wins.
        let mut effective_by_slot: std::collections::BTreeMap<
            (String, String),
            (&project_scanner::ProjectSkillInfo, String),
        > = std::collections::BTreeMap::new();

        for item in &scan.skills {
            let rel_skills_dir = configs
                .iter()
                .find(|c| c.key == item.agent)
                .map(|c| c.relative_skills_dir.as_str())
                .unwrap_or(&item.agent);
            let target_id = if target_kind == TargetKind::LinkedWorkspace {
                format!("linked:{}", project.id)
            } else {
                target_registry::project_dir_target_id(&project.id, rel_skills_dir)
            };
            let target_skills_dir = if target_kind == TargetKind::LinkedWorkspace {
                project.path.clone()
            } else {
                Path::new(&project.path)
                    .join(rel_skills_dir)
                    .to_string_lossy()
                    .to_string()
            };
            let rel_path = target_registry::normalize_relative_path(
                if item.relative_path.trim().is_empty() {
                    &item.dir_name
                } else {
                    &item.relative_path
                },
            );
            let slot_key = (target_id, rel_path.to_ascii_lowercase());
            match effective_by_slot.get(&slot_key) {
                Some(&(prev, _)) if !prev.enabled && item.enabled => {
                    effective_by_slot.insert(slot_key, (item, target_skills_dir));
                }
                None => {
                    effective_by_slot.insert(slot_key, (item, target_skills_dir));
                }
                _ => {}
            }
        }

        for ((target_id, _), (item, target_skills_dir)) in effective_by_slot {
            let mode = detect_deployment_mode(Path::new(&item.path));
            let Some(matched) = index.match_skill(item, mode) else {
                continue;
            };
            let rel_path = target_registry::normalize_relative_path(
                if item.relative_path.trim().is_empty() {
                    &item.dir_name
                } else {
                    &item.relative_path
                },
            );
            let already_present = projections.iter().any(|existing| {
                existing.skill_id == matched.id
                    && existing.target_id == target_id
                    && existing.relative_path.eq_ignore_ascii_case(&rel_path)
            });
            if already_present {
                continue;
            }
            projections.push(target_registry::SkillDeploymentProjection {
                id: format!("ro:{}:{target_id}:{rel_path}", matched.id),
                skill_id: matched.id.clone(),
                target_id,
                target_kind,
                agent_key: item.agent.clone(),
                instance_key: None,
                display_name: format!("{} ({})", project.name, item.agent_display_name),
                project_id: Some(project.id.clone()),
                project_name: Some(project.name.clone()),
                relative_path: rel_path,
                target_path: item.path.clone(),
                mode: mode.to_string(),
                enabled: item.enabled,
                target_enabled: true,
                target_skills_dir,
                status: "ok".to_string(),
                synced_at: None,
            });
        }
    }

    Ok(ReadOnlyProjectionsReport {
        projections,
        projects_v10_reconciled: false,
        has_uninspected_offline_project_root,
        incomplete_project_evidence: has_uninspected_offline_project_root,
        uninspected_project_ids,
        scanned_project_roots,
    })
}

/// Ensure existing registered projects (e.g. upgraded from v9 -> v10 without disk I/O
/// during SQLite migration) have been reconciled into `deployment_targets` and
/// `deployments` before serving unified deployment views (`CODEX-23`).
///
/// Fast-path `O(1)` once completed; if any registered project is offline/inaccessible,
/// accessible projects are reconciled immediately while leaving the marker unset so
/// the offline project is picked up automatically once reachable.
pub fn ensure_projects_reconciled_if_needed(store: &SkillStore) {
    if store
        .get_setting(PROJECTS_V10_RECONCILED_KEY)
        .ok()
        .flatten()
        .as_deref()
        == Some("1")
    {
        return;
    }

    let projects = match store.get_all_projects() {
        Ok(projects) => projects,
        Err(err) => {
            log::warn!("ensure_projects_reconciled_if_needed: failed to load projects: {err}");
            return;
        }
    };
    if projects.is_empty() {
        let _ = store.set_setting(PROJECTS_V10_RECONCILED_KEY, "1");
        return;
    }

    let all_managed = match store.get_all_skills_strict() {
        Ok(skills) => skills,
        Err(err) => {
            log::warn!("ensure_projects_reconciled_if_needed: failed to load managed skills: {err}");
            return;
        }
    };
    let index = CenterSkillIndex::new(&all_managed);
    let configs = agent_skill_configs(store);

    let mut all_reconciled = true;
    for record in &projects {
        match scan_and_reconcile_project(store, record, &index, &configs) {
            Ok(scan) => {
                // Keep initial discovery pending until the root AND every scanned
                // agent skills directory complete without I/O errors (M9).
                if !scan.is_complete() {
                    all_reconciled = false;
                }
            }
            Err(err) => {
                log::warn!(
                    "ensure_projects_reconciled_if_needed: failed to reconcile project '{}': {err}",
                    record.id
                );
                all_reconciled = false;
            }
        }
    }

    if all_reconciled {
        let _ = store.set_setting(PROJECTS_V10_RECONCILED_KEY, "1");
    }
}

/// Rescan and reconcile a single project by id after a mutation (deploy,
/// undeploy, toggle, update, or import).
fn reconcile_project_by_id(store: &SkillStore, project_id: &str) -> Result<(), AppError> {
    let Some(record) = store.get_project_by_id(project_id).map_err(AppError::db)? else {
        return Ok(());
    };
    let configs = agent_skill_configs(store);
    let all_managed = store.get_all_skills_strict().map_err(AppError::db)?;
    let index = CenterSkillIndex::new(&all_managed);
    let _ = scan_and_reconcile_project(store, &record, &index, &configs)?;
    Ok(())
}

#[cfg(test)]
/// Convert a project record into its DTO without reconciling DB state, folding
/// copies of one logical skill across agents together by relative path.
fn project_to_dto(
    rec: &ProjectRecord,
    all_managed: &[SkillRecord],
    configs: &[project_scanner::AgentSkillConfig],
) -> ProjectDto {
    let mut skills = read_workspace_skills(rec, configs);
    let index = CenterSkillIndex::new(all_managed);
    for skill in &mut skills {
        let mode = detect_deployment_mode(Path::new(&skill.path));
        let matched = index.match_skill(skill, mode);
        skill.in_center = matched.is_some();
        skill.center_skill_id = matched.map(|m| m.id.clone());
    }
    build_project_dto(rec, &skills, &index, Vec::new(), Vec::new())
}

fn project_to_dto_with_reconcile(
    store: &SkillStore,
    rec: &ProjectRecord,
    all_managed: &[SkillRecord],
    index: &CenterSkillIndex<'_>,
    configs: &[project_scanner::AgentSkillConfig],
    diag_ctx: &deployment_diagnostics::GlobalDiagnosticsContext,
) -> Result<ProjectDto, AppError> {
    let scan = scan_and_reconcile_project(store, rec, index, configs)?;
    let diagnostics = deployment_diagnostics::diagnose_project_skills_with_full_context(
        rec,
        &scan.skills,
        all_managed,
        diag_ctx,
    );
    Ok(build_project_dto(
        rec,
        &scan.skills,
        index,
        diagnostics.overlaps,
        diagnostics.name_collisions,
    ))
}

fn build_project_dto(
    rec: &ProjectRecord,
    skills: &[project_scanner::ProjectSkillInfo],
    index: &CenterSkillIndex<'_>,
    overlaps: Vec<DeploymentOverlapDto>,
    name_collisions: Vec<NameCollisionDto>,
) -> ProjectDto {
    let mut grouped_statuses: HashMap<String, String> = HashMap::new();

    for skill in skills {
        let matched = skill
            .center_skill_id
            .as_deref()
            .and_then(|id| index.by_id(id));
        let status = classify_sync_status(skill, matched);
        let key = skill.relative_path.to_lowercase();
        let existing = grouped_statuses
            .entry(key)
            .or_insert_with(|| status.clone());
        if sync_status_priority(&status) > sync_status_priority(existing) {
            *existing = status;
        }
    }

    let skill_count = grouped_statuses.len();
    let mut health = SyncHealthDto::default();
    for status in grouped_statuses.values() {
        match status.as_str() {
            "in_sync" => health.in_sync += 1,
            "project_newer" => health.project_newer += 1,
            "center_newer" => health.center_newer += 1,
            "diverged" => health.diverged += 1,
            _ => health.project_only += 1,
        }
    }

    ProjectDto {
        id: rec.id.clone(),
        name: rec.name.clone(),
        path: rec.path.clone(),
        workspace_type: rec.workspace_type.clone(),
        linked_agent_key: (rec.workspace_type == "linked")
            .then(|| linked_workspace_agent_key(rec)),
        linked_agent_name: rec.linked_agent_name.clone(),
        supports_skill_toggle: rec.workspace_type != "linked" || rec.disabled_path.is_some(),
        sort_order: rec.sort_order,
        skill_count,
        sync_health: health,
        created_at: rec.created_at,
        updated_at: rec.updated_at,
        overlaps,
        name_collisions,
    }
}

/// Severity of a sync status, used to reduce one logical skill's per-agent
/// copies to a single verdict: the worst one the group carries.
fn sync_status_priority(status: &str) -> u8 {
    match status {
        "diverged" => 5,
        "project_newer" => 4,
        "center_newer" => 3,
        "project_only" => 2,
        "in_sync" => 1,
        _ => 0,
    }
}

pub(crate) fn ensure_safe_skill_relative_path(skill_relative_path: &str) -> Result<(), AppError> {
    if skill_relative_path.trim().is_empty() {
        return Err(AppError::invalid_input("Invalid skill directory path"));
    }
    let mut saw_component = false;
    for component in Path::new(skill_relative_path).components() {
        if !matches!(component, Component::Normal(_)) {
            return Err(AppError::invalid_input("Invalid skill directory path"));
        }
        saw_component = true;
    }
    if !saw_component {
        return Err(AppError::invalid_input("Invalid skill directory path"));
    }
    Ok(())
}

pub(crate) fn ensure_dir_within_root(path: &Path, root: &Path) -> Result<(), AppError> {
    // First check that the lexical path (before symlink resolution) is under root.
    // This ensures the link itself lives where expected.
    let abs_path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let abs_root = if root.is_absolute() {
        root.to_path_buf()
    } else {
        std::env::current_dir()?.join(root)
    };
    if !abs_path.starts_with(&abs_root) {
        return Err(AppError::invalid_input("Invalid skill directory path"));
    }
    Ok(())
}

fn remove_workspace_skill_target(path: &Path) -> Result<(), AppError> {
    sync_engine::remove_target(path).map_err(AppError::io)
}

// Walks upward from `start`, removing each empty directory until reaching
// (and including) `root`. Stops at the first non-empty directory or any
// other error. `fs::remove_dir` only succeeds on empty directories, so this
// will never delete a directory that still holds skills.
fn cleanup_empty_dirs_up_to(start: &Path, root: &Path) {
    let Ok(root_canonical) = std::fs::canonicalize(root) else {
        return;
    };
    let mut current = start.to_path_buf();
    loop {
        let Ok(current_canonical) = std::fs::canonicalize(&current) else {
            return;
        };
        if !current_canonical.starts_with(&root_canonical) {
            return;
        }
        if std::fs::remove_dir(&current).is_err() {
            return;
        }
        if current_canonical == root_canonical {
            return;
        }
        match current.parent() {
            Some(parent) => current = parent.to_path_buf(),
            None => return,
        }
    }
}

fn remove_symlink_entry(path: &Path) -> Result<(), AppError> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(AppError::io(err)),
    };
    if !metadata.file_type().is_symlink() {
        return Err(AppError::invalid_input(
            "Duplicate skill entry is not a symlink — resolve manually",
        ));
    }
    sync_engine::remove_target(path).map_err(AppError::io)
}

fn set_project_skill_enabled_state(
    skills_dir: &Path,
    disabled_dir: &Path,
    skill_relative_path: &str,
    enabled: bool,
) -> Result<(), AppError> {
    ensure_safe_skill_relative_path(skill_relative_path)?;

    let enabled_path = skills_dir.join(skill_relative_path);
    let disabled_path = disabled_dir.join(skill_relative_path);

    if enabled {
        if enabled_path.is_dir() {
            ensure_dir_within_root(&enabled_path, skills_dir)?;
            if disabled_path.exists() {
                ensure_dir_within_root(&disabled_path, disabled_dir)?;
                remove_symlink_entry(&disabled_path)?;
                if let Some(parent) = disabled_path.parent() {
                    cleanup_empty_dirs_up_to(parent, disabled_dir);
                }
            }
            return Ok(());
        }

        if !disabled_path.is_dir() {
            return Err(AppError::not_found(
                "Skill directory not found in skills-disabled",
            ));
        }
        ensure_dir_within_root(&disabled_path, disabled_dir)?;
        if let Some(parent) = enabled_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        if enabled_path.exists() {
            return Err(AppError::invalid_input(
                "Skill already exists in skills directory",
            ));
        }
        std::fs::rename(&disabled_path, &enabled_path)?;
        if let Some(parent) = disabled_path.parent() {
            cleanup_empty_dirs_up_to(parent, disabled_dir);
        }
        return Ok(());
    }

    if disabled_path.is_dir() {
        ensure_dir_within_root(&disabled_path, disabled_dir)?;
        if enabled_path.exists() {
            ensure_dir_within_root(&enabled_path, skills_dir)?;
            remove_symlink_entry(&enabled_path)?;
        }
        return Ok(());
    }

    if !enabled_path.is_dir() {
        return Err(AppError::not_found("Skill directory not found"));
    }
    ensure_dir_within_root(&enabled_path, skills_dir)?;
    if let Some(parent) = disabled_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if disabled_path.exists() {
        return Err(AppError::invalid_input(
            "Skill already exists in skills-disabled directory",
        ));
    }
    std::fs::rename(&enabled_path, &disabled_path)?;
    Ok(())
}

fn ensure_distinct_linked_workspace_roots(
    skills_root: &Path,
    disabled_root: &Path,
) -> Result<(), AppError> {
    let skills_canonical = std::fs::canonicalize(skills_root)?;
    let disabled_canonical = std::fs::canonicalize(disabled_root)?;

    if skills_canonical == disabled_canonical
        || skills_canonical.starts_with(&disabled_canonical)
        || disabled_canonical.starts_with(&skills_canonical)
    {
        return Err(AppError::invalid_input(
            "Skills directory and disabled skills directory must not overlap",
        ));
    }

    Ok(())
}

pub(crate) fn slugify_skill_dir_name(name: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in name.chars().flat_map(|c| c.to_lowercase()) {
        let valid = ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' || ch == '.';
        if valid {
            out.push(ch);
            prev_dash = false;
        } else if !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_matches(|c| c == '-' || c == '_' || c == '.');
    if trimmed.is_empty() {
        "skill".to_string()
    } else {
        trimmed.to_string()
    }
}

pub(crate) fn source_ref_matches_skill_path(
    skill_path: &str,
    skill_canonical: Option<&PathBuf>,
    managed: &SkillRecord,
) -> bool {
    let Some(source_ref) = managed.source_ref.as_deref() else {
        return false;
    };
    if source_ref == skill_path {
        return true;
    }
    let Some(skill_canonical) = skill_canonical else {
        return false;
    };
    let Ok(source_canonical) = std::fs::canonicalize(source_ref) else {
        return false;
    };
    source_canonical == *skill_canonical
}

pub(crate) fn find_best_center_match<'a>(
    skill: &project_scanner::ProjectSkillInfo,
    all_managed: &'a [SkillRecord],
) -> Option<&'a SkillRecord> {
    let skill_hash = skill.content_hash.as_deref();
    let canonical_skill_path = std::fs::canonicalize(&skill.path).ok();

    // source_ref is the strongest direct link there is.
    if let Some(managed) = all_managed.iter().find(|managed| {
        source_ref_matches_skill_path(&skill.path, canonical_skill_path.as_ref(), managed)
    }) {
        return Some(managed);
    }

    // A content hash that names exactly one library skill outranks any
    // directory or name evidence: it says the two directories hold the same
    // bytes, while a directory name only says they were once called the same
    // thing. An export written under a slugified name can land on a directory
    // that now reads as a *different* skill (a library holding both
    // "Code Review" and "code-review" exports the first as `code-review`),
    // and this match also decides where an import writes back — binding the
    // wrong row there overwrites the other skill.
    //
    // Only a unique hash qualifies. Several skills sharing one hash is the
    // arbitrary-pick this fix exists to remove, and those fall through to the
    // directory and name layers below.
    if let Some(hash) = skill_hash {
        let mut by_hash = all_managed
            .iter()
            .filter(|managed| managed.content_hash.as_deref() == Some(hash));
        if let Some(first) = by_hash.next() {
            if by_hash.next().is_none() {
                return Some(first);
            }
        }
    }

    // The central directory name is steadier than the frontmatter name:
    // several skills shipped from one repo can share the latter.
    let by_central_dir: Vec<&SkillRecord> = all_managed
        .iter()
        .filter(|managed| {
            Path::new(&managed.central_path)
                .file_name()
                .map(|name| name.to_string_lossy().eq_ignore_ascii_case(&skill.dir_name))
                .unwrap_or(false)
        })
        .collect();
    if let Some(managed) = unique_center_match(&by_central_dir, skill_hash) {
        return Some(managed);
    }

    // Covers the ordinary skill whose name and directory agree.
    let by_name: Vec<&SkillRecord> = all_managed
        .iter()
        .filter(|managed| {
            slugify_skill_dir_name(&managed.name).eq_ignore_ascii_case(&skill.dir_name)
        })
        .collect();
    if let Some(managed) = unique_center_match(&by_name, skill_hash) {
        return Some(managed);
    }

    None
}

/// Pick the one skill among candidates sharing an identity signal,
/// disambiguating by content hash when the signal alone leaves several.
fn unique_center_match<'a>(
    candidates: &[&'a SkillRecord],
    skill_hash: Option<&str>,
) -> Option<&'a SkillRecord> {
    match candidates.len() {
        0 => None,
        1 => Some(candidates[0]),
        _ => {
            let hash = skill_hash?;
            let mut filtered = candidates
                .iter()
                .copied()
                .filter(|managed| managed.content_hash.as_deref() == Some(hash));
            let first = filtered.next()?;
            filtered.next().is_none().then_some(first)
        }
    }
}

pub(crate) fn classify_sync_status(
    skill: &project_scanner::ProjectSkillInfo,
    managed: Option<&SkillRecord>,
) -> String {
    let Some(managed) = managed else {
        return "project_only".to_string();
    };

    // Fast path: compare project hash against DB-stored center hash
    if skill.content_hash.is_some()
        && managed.content_hash.as_deref() == skill.content_hash.as_deref()
    {
        return "in_sync".to_string();
    }

    // The DB hash may be stale, and `updated_at` is the wrong clock for the
    // comparison further down, so read the center from disk once and answer
    // both questions from the same walk.
    let center_entries =
        crate::core::content_hash::list_content_files(Path::new(&managed.central_path));

    if let Some(project_hash) = skill.content_hash.as_deref() {
        if project_hash == crate::core::content_hash::hash_entries(&center_entries) {
            return "in_sync".to_string();
        }
    }

    let Some(project_modified_at) = skill.last_modified_at else {
        return "diverged".to_string();
    };

    // The project side is a filesystem mtime, so the center has to be one too.
    // `updated_at` is a database column stamped when the row was written:
    // editing files in the library does not move it, and a metadata-only write
    // moves it while no content changed. Comparing the two rulers reported
    // "center is newer" for a project copy the user had just edited, and that
    // status invites a pull, which overwrites the edit — the diagnosis behind
    // #328.
    let Some(center_modified_at) = crate::core::content_hash::latest_modified_ms(&center_entries)
    else {
        return "diverged".to_string();
    };
    let threshold_ms = 1_000;
    if project_modified_at > center_modified_at + threshold_ms {
        "project_newer".to_string()
    } else if center_modified_at > project_modified_at + threshold_ms {
        "center_newer".to_string()
    } else {
        "diverged".to_string()
    }
}

static GET_PROJECTS_FIRST_CALL: AtomicBool = AtomicBool::new(true);

#[tauri::command]
pub async fn get_projects(store: State<'_, Arc<SkillStore>>) -> Result<Vec<ProjectDto>, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || get_projects_internal(&store)).await?
}

pub fn get_projects_internal(store: &SkillStore) -> Result<Vec<ProjectDto>, AppError> {
    target_registry::hermes_profiles::with_wsl_probe_pass(|| get_projects_internal_in_pass(store))
}

fn get_projects_internal_in_pass(store: &SkillStore) -> Result<Vec<ProjectDto>, AppError> {
    let start = Instant::now();
    let records = store.get_all_projects().map_err(AppError::db)?;
    let all_managed = store.get_all_skills_strict().map_err(AppError::db)?;
    let index = CenterSkillIndex::new(&all_managed);
    let configs = agent_skill_configs(store);
    let diag_ctx = deployment_diagnostics::GlobalDiagnosticsContext::load(store)
        .map_err(AppError::db)?;
    let count = records.len();
    let mut dtos = Vec::with_capacity(count);
    for r in &records {
        dtos.push(project_to_dto_with_reconcile(
            store,
            r,
            &all_managed,
            &index,
            &configs,
            &diag_ctx,
        )?);
    }
    let elapsed_ms = start.elapsed().as_millis();
    if should_log_first_or_slow(&GET_PROJECTS_FIRST_CALL, elapsed_ms, 100) {
        log::info!("get_projects: {count} projects in {elapsed_ms} ms");
    }
    Ok(dtos)
}

#[tauri::command]
pub async fn add_project(
    store: State<'_, Arc<SkillStore>>,
    path: String,
) -> Result<ProjectDto, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || add_project_internal(&store, path)).await?
}

/// Validate a directory for registration and build its record without
/// touching the disk or the database, so a dry run sees the same refusals as
/// the real add.
///
/// The path is stored canonicalized and compared canonicalized: the `path`
/// column is UNIQUE on the raw string, so `/a/b`, `/a/b/` and a symlink to it
/// used to register as three projects, and a byte-identical repeat surfaced
/// only as a database error.
pub fn prepare_project_record(store: &SkillStore, path: &Path) -> Result<ProjectRecord, AppError> {
    if !path.is_dir() {
        return Err(AppError::invalid_input("Directory does not exist"));
    }
    let canonical = dunce::canonicalize(path)?;
    let stored = stored_project_path(&canonical, &std::path::absolute(path)?);
    let canonical_string = stored.to_string_lossy().to_string();
    let existing = store.get_all_projects().map_err(AppError::db)?;
    if let Some(project) = existing.iter().find(|project| {
        project.path == canonical_string
            || dunce::canonicalize(&project.path).is_ok_and(|p| p == canonical)
    }) {
        return Err(AppError::invalid_input(format!(
            "Project '{}' is already registered at {} (id: {})",
            project.name, project.path, project.id
        )));
    }

    let name = canonical
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "unknown".to_string());
    let now = chrono::Utc::now().timestamp_millis();
    Ok(ProjectRecord {
        id: uuid::Uuid::new_v4().to_string(),
        name,
        path: canonical_string,
        workspace_type: "project".to_string(),
        linked_agent_key: None,
        linked_agent_name: None,
        disabled_path: None,
        sort_order: 0,
        created_at: now,
        updated_at: now,
    })
}

/// The path to store for a project. On Windows `canonicalize` returns a
/// verbatim path (`\\?\C:\repo`), in which `/` is not a separator, so joining
/// a project-relative directory such as `.agents/skills` onto it names
/// nothing. `dunce::canonicalize` drops the prefix only where that keeps the
/// same meaning (plain drive paths); it keeps `\\?\UNC\…` and names Windows
/// would reinterpret (`repo.`, `CON`). For those, store the absolute form of
/// what the caller gave, which is what was stored before canonicalization.
fn stored_project_path(canonical: &Path, absolute_input: &Path) -> PathBuf {
    if canonical.to_string_lossy().starts_with(r"\\?\") {
        absolute_input.to_path_buf()
    } else {
        canonical.to_path_buf()
    }
}

pub fn add_project_internal(store: &SkillStore, path: String) -> Result<ProjectDto, AppError> {
    target_registry::hermes_profiles::with_wsl_probe_pass(|| add_project_internal_in_pass(store, path))
}

fn add_project_internal_in_pass(store: &SkillStore, path: String) -> Result<ProjectDto, AppError> {
    let record = prepare_project_record(store, Path::new(&path))?;

    // Lazy directory creation (F10): never create `.claude/skills*` eagerly on
    // registration. Project skill directories are created only when deploying
    // or disabling a skill into a specific agent target.
    store.insert_project(&record).map_err(AppError::db)?;
    let all_managed = store.get_all_skills_strict().map_err(AppError::db)?;
    let index = CenterSkillIndex::new(&all_managed);
    let configs = agent_skill_configs(store);
    let diag_ctx = deployment_diagnostics::GlobalDiagnosticsContext::load(store)
        .map_err(AppError::db)?;
    project_to_dto_with_reconcile(
        store,
        &record,
        &all_managed,
        &index,
        &configs,
        &diag_ctx,
    )
}

#[tauri::command]
pub async fn add_linked_workspace(
    store: State<'_, Arc<SkillStore>>,
    name: String,
    path: String,
    disabled_path: Option<String>,
) -> Result<ProjectDto, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        target_registry::hermes_profiles::with_wsl_probe_pass(|| {
            add_linked_workspace_in_pass(&store, name, path, disabled_path)
        })
    })
    .await?
}

fn add_linked_workspace_in_pass(
    store: &SkillStore,
    name: String,
    path: String,
    disabled_path: Option<String>,
) -> Result<ProjectDto, AppError> {
        let name = name.trim().to_string();
        if name.is_empty() {
            return Err(AppError::invalid_input("Workspace name is required"));
        }

        let skills_root = PathBuf::from(path.trim());
        if !skills_root.is_dir() {
            return Err(AppError::invalid_input("Skills directory does not exist"));
        }

        let disabled_path = disabled_path
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        let disabled_path = if let Some(disabled) = disabled_path {
            let disabled_root = PathBuf::from(&disabled);
            if !disabled_root.is_dir() {
                return Err(AppError::invalid_input(
                    "Disabled skills directory does not exist",
                ));
            }
            ensure_distinct_linked_workspace_roots(&skills_root, &disabled_root)?;
            Some(disabled)
        } else {
            let mut disabled_root = skills_root.clone();
            let derived = disabled_root
                .file_name()
                .and_then(|n| n.to_str())
                .map(|name| format!("{}-disabled", name));
            match derived {
                Some(name) => {
                    disabled_root.set_file_name(name);
                    match std::fs::create_dir_all(&disabled_root) {
                        Ok(()) => {
                            ensure_distinct_linked_workspace_roots(&skills_root, &disabled_root)?;
                            Some(disabled_root.to_string_lossy().to_string())
                        }
                        Err(_) => None,
                    }
                }
                None => None,
            }
        };

        let now = chrono::Utc::now().timestamp_millis();
        let record = ProjectRecord {
            id: uuid::Uuid::new_v4().to_string(),
            name: name.clone(),
            path: skills_root.to_string_lossy().to_string(),
            workspace_type: "linked".to_string(),
            linked_agent_key: Some(slugify_skill_dir_name(&name)),
            linked_agent_name: Some(name),
            disabled_path,
            sort_order: 0,
            created_at: now,
            updated_at: now,
        };

        store.insert_project(&record).map_err(AppError::db)?;
        let all_managed = store.get_all_skills_strict().map_err(AppError::db)?;
        let index = CenterSkillIndex::new(&all_managed);
        let configs = agent_skill_configs(store);
        let diag_ctx = deployment_diagnostics::GlobalDiagnosticsContext::load(store)
            .map_err(AppError::db)?;
        project_to_dto_with_reconcile(
            store,
            &record,
            &all_managed,
            &index,
            &configs,
            &diag_ctx,
        )
}

#[tauri::command]
pub async fn remove_project(store: State<'_, Arc<SkillStore>>, id: String) -> Result<(), AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || remove_project_internal(&store, id)).await?
}

pub fn remove_project_internal(store: &SkillStore, id: String) -> Result<(), AppError> {
    let _ = store.in_write_transaction(|conn| {
        conn.execute(
            "DELETE FROM settings WHERE key IN (?1, ?2, ?3)",
            rusqlite::params![
                project_reconcile_epoch_key(&id),
                project_reconcile_proc_key(&id),
                legacy_project_reconcile_gen_key(&id),
            ],
        )?;
        Ok(())
    });
    store.delete_project(&id).map_err(AppError::db)
}

/// Show a workspace's folder in the OS file manager, selected where the
/// platform can (Linux `xdg-open` opens the containing directory).
///
/// The path is resolved from the id here instead of being accepted from the
/// frontend, so a caller cannot ask the OS to open an arbitrary path. The
/// folder is checked first because a file manager given a missing path either
/// fails silently or opens somewhere the user did not ask for.
#[tauri::command]
pub async fn reveal_project_folder(
    store: State<'_, Arc<SkillStore>>,
    project_id: String,
) -> Result<(), AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let record = store
            .get_project_by_id(&project_id)
            .map_err(AppError::db)?
            .ok_or_else(|| AppError::not_found("Workspace not found"))?;

        let path = PathBuf::from(&record.path);
        if !path.is_dir() {
            return Err(AppError::invalid_input(format!(
                "Folder does not exist: {}",
                record.path
            )));
        }

        // explorer.exe exits non-zero even when it succeeds, so the platform
        // branch is judged by `exit_is_failure` rather than checked here.
        let status = file_manager::reveal_item(&path).map_err(AppError::io)?;
        if file_manager::exit_is_failure(status.success()) {
            return Err(AppError::io(format!(
                "File manager exited with status: {status}"
            )));
        }
        Ok(())
    })
    .await?
}

#[tauri::command]
pub async fn reorder_projects(
    ids: Vec<String>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<(), AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || store.reorder_projects(&ids).map_err(AppError::db))
        .await?
}

#[tauri::command]
pub async fn scan_projects(
    root: String,
    store: State<'_, Arc<SkillStore>>,
) -> Result<Vec<String>, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let root_path = Path::new(&root);
        if !root_path.is_dir() {
            return Err(AppError::invalid_input("Directory does not exist"));
        }
        let configs = agent_skill_configs(&store);
        Ok(project_scanner::scan_projects_in_dir(
            root_path, 4, &configs,
        ))
    })
    .await?
}

#[tauri::command]
pub async fn get_project_agent_targets(
    store: State<'_, Arc<SkillStore>>,
    project_id: String,
) -> Result<Vec<ProjectAgentTargetDto>, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        get_project_agent_targets_internal(&store, project_id)
    })
    .await?
}

pub fn get_project_agent_targets_internal(
    store: &SkillStore,
    project_id: String,
) -> Result<Vec<ProjectAgentTargetDto>, AppError> {
    let record = store
        .get_project_by_id(&project_id)
        .map_err(AppError::db)?
        .ok_or_else(|| AppError::not_found("Workspace not found"))?;
    Ok(project_agent_targets_for_record(&store, &record))
}

#[tauri::command]
pub async fn get_project_skills(
    store: State<'_, Arc<SkillStore>>,
    project_id: String,
) -> Result<Vec<project_scanner::ProjectSkillInfo>, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        get_project_skills_internal(&store, project_id)
    })
    .await?
}

/// Populate `tags`, legacy `sync_status`, and additive unified `deployment_id` +
/// `exact_sync_state` (`sm-w5y.6`) on scanned project skills.
fn enrich_project_skills_with_sync_state(
    store: &SkillStore,
    record: &ProjectRecord,
    skills: &mut [project_scanner::ProjectSkillInfo],
    index: &CenterSkillIndex<'_>,
    tags_map: &HashMap<String, Vec<String>>,
) {
    let project_targets = store
        .list_deployment_targets_for_project(&record.id)
        .unwrap_or_default();
    let deployments_by_target: Vec<(DeploymentTargetRecord, Vec<DeploymentRecord>)> =
        project_targets
            .into_iter()
            .map(|target| {
                let deps = store
                    .list_deployments_for_target(&target.id)
                    .unwrap_or_default();
                (target, deps)
            })
            .collect();

    for skill in skills {
        let matched = skill
            .center_skill_id
            .as_deref()
            .and_then(|id| index.by_id(id));
        skill.tags = skill
            .center_skill_id
            .as_ref()
            .and_then(|skill_id| tags_map.get(skill_id).cloned())
            .unwrap_or_default();
        skill.sync_status = classify_sync_status(skill, matched);

        let matched_deployment = deployments_by_target.iter().find_map(|(target, deps)| {
            deps.iter()
                .find(|dep| target_registry::same_platform_path(&dep.target_path, &skill.path))
                .map(|dep| (target, dep))
        });
        if let Some((target, dep)) = matched_deployment {
            skill.deployment_id = Some(dep.id.clone());
            // Derive exact sync state against the deployment's bound `dep.skill_id`
            // (falling back to `matched` only if needed) so redirected tracked
            // symlinks — whose `center_skill_id` was intentionally cleared during
            // reconciliation — still report `foreign_replaced` (`CODEX-W2-22`).
            let dep_managed = index.by_id(&dep.skill_id).or(matched);
            if dep.enabled {
                if let Some(status) = dep_managed.and_then(|managed| {
                    target_sync::classify_deployment_sync_records_with_store(
                        store, dep, target, managed,
                    )
                    .ok()
                }) {
                    skill.exact_sync_state = Some(status.state.as_str().to_string());
                    skill.can_convert_to_symlink = status.can_convert_to_symlink;
                    skill.cannot_convert_reason = status.cannot_convert_reason;
                } else {
                    skill.exact_sync_state = None;
                    skill.can_convert_to_symlink = false;
                    skill.cannot_convert_reason = None;
                }
            } else {
                skill.exact_sync_state = None;
                skill.can_convert_to_symlink = false;
                skill.cannot_convert_reason =
                    Some("Disabled deployments cannot be converted to a symlink".to_string());
            }
        } else {
            skill.deployment_id = None;
            skill.exact_sync_state = None;
            skill.can_convert_to_symlink = false;
            skill.cannot_convert_reason = None;
        }
    }
}

pub fn get_project_skills_internal(
    store: &SkillStore,
    project_id: String,
) -> Result<Vec<project_scanner::ProjectSkillInfo>, AppError> {
    target_registry::hermes_profiles::with_wsl_probe_pass(|| {
        get_project_skills_internal_in_pass(store, project_id)
    })
}

fn get_project_skills_internal_in_pass(
    store: &SkillStore,
    project_id: String,
) -> Result<Vec<project_scanner::ProjectSkillInfo>, AppError> {
    let record = store
        .get_project_by_id(&project_id)
        .map_err(AppError::db)?
        .ok_or_else(|| AppError::not_found("Workspace not found"))?;

    let configs = agent_skill_configs(store);
    let all_managed = store.get_all_skills_strict().map_err(AppError::db)?;
    let index = CenterSkillIndex::new(&all_managed);
    let tags_map = store.get_tags_map().unwrap_or_default();

    let mut scan = scan_and_reconcile_project(store, &record, &index, &configs)?;
    enrich_project_skills_with_sync_state(store, &record, &mut scan.skills, &index, &tags_map);

    Ok(scan.skills)
}

#[tauri::command]
pub async fn get_project_detail(
    store: State<'_, Arc<SkillStore>>,
    project_id: String,
) -> Result<ProjectDetailDto, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        get_project_detail_internal(&store, &project_id)
    })
    .await?
}

/// Load a project's full detail (summary, available agent targets, scanned
/// skills, and non-blocking overlap / frontmatter name-collision diagnostics)
/// while reconciling its deployments into `deployment_targets` and `deployments`.
pub fn get_project_detail_internal(
    store: &SkillStore,
    project_id: &str,
) -> Result<ProjectDetailDto, AppError> {
    target_registry::hermes_profiles::with_wsl_probe_pass(|| {
        get_project_detail_internal_in_pass(store, project_id)
    })
}

fn get_project_detail_internal_in_pass(
    store: &SkillStore,
    project_id: &str,
) -> Result<ProjectDetailDto, AppError> {
    let record = store
        .get_project_by_id(project_id)
        .map_err(AppError::db)?
        .ok_or_else(|| AppError::not_found("Workspace not found"))?;

    let configs = agent_skill_configs(store);
    let all_managed = store.get_all_skills_strict().map_err(AppError::db)?;
    let index = CenterSkillIndex::new(&all_managed);
    let tags_map = store.get_tags_map().unwrap_or_default();

    let mut scan = scan_and_reconcile_project(store, &record, &index, &configs)?;
    enrich_project_skills_with_sync_state(store, &record, &mut scan.skills, &index, &tags_map);

    let diag_ctx = deployment_diagnostics::GlobalDiagnosticsContext::load(store)
        .map_err(AppError::db)?;
    let diagnostics = deployment_diagnostics::diagnose_project_skills_with_full_context(
        &record,
        &scan.skills,
        &all_managed,
        &diag_ctx,
    );
    let project = build_project_dto(
        &record,
        &scan.skills,
        &index,
        diagnostics.overlaps.clone(),
        diagnostics.name_collisions.clone(),
    );
    let agents = project_agent_targets_for_record(store, &record);

    let linked_agent_key = project.linked_agent_key.clone();
    Ok(ProjectDetailDto {
        project,
        linked_agent_key,
        agents,
        skills: scan.skills,
        overlaps: diagnostics.overlaps,
        name_collisions: diagnostics.name_collisions,
    })
}

#[tauri::command]
pub async fn get_project_skill_document(
    project_id: String,
    skill_relative_path: String,
    agent: String,
    store: State<'_, Arc<SkillStore>>,
) -> Result<ProjectSkillDocumentDto, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        ensure_safe_skill_relative_path(&skill_relative_path)?;

        let record = store
            .get_project_by_id(&project_id)
            .map_err(AppError::db)?
            .ok_or_else(|| AppError::not_found("Workspace not found"))?;

        let (skills_root, disabled_root) = resolve_agent_skills_roots(&store, &record, &agent)
            .ok_or_else(|| AppError::not_found(format!("Unknown workspace agent: {}", agent)))?;
        let disabled_root_copy = disabled_root.clone();
        let skill_dir = skills_root.join(&skill_relative_path);
        let skill_dir = if skill_dir.is_dir() {
            ensure_dir_within_root(&skill_dir, &skills_root)?;
            skill_dir
        } else if let Some(disabled_root) = disabled_root {
            let disabled = disabled_root.join(&skill_relative_path);
            if disabled.is_dir() {
                ensure_dir_within_root(&disabled, &disabled_root)?;
                disabled
            } else {
                return Err(AppError::not_found("Skill directory not found"));
            }
        } else {
            return Err(AppError::not_found("Skill directory not found"));
        };

        // Collect all allowed roots for symlink target validation
        let mut allowed_roots: Vec<PathBuf> = vec![skills_root.clone()];
        if let Some(dr) = disabled_root_copy {
            allowed_roots.push(dr);
        }
        // For project workspaces, also allow the project root itself
        if record.workspace_type != "linked" {
            allowed_roots.push(PathBuf::from(&record.path));
        }

        let candidates = ["SKILL.md", "skill.md", "CLAUDE.md", "README.md"];
        for candidate in &candidates {
            let file_path = skill_dir.join(candidate);
            if !file_path.exists() {
                continue;
            }
            // For symlinks, verify the resolved target stays within an allowed root
            if let Ok(meta) = std::fs::symlink_metadata(&file_path) {
                if meta.file_type().is_symlink() {
                    let resolved = match std::fs::canonicalize(&file_path) {
                        Ok(r) => r,
                        Err(_) => continue, // broken symlink
                    };
                    let in_allowed_root = allowed_roots.iter().any(|root| {
                        std::fs::canonicalize(root)
                            .map(|canon| resolved.starts_with(&canon))
                            .unwrap_or(false)
                    });
                    if !in_allowed_root {
                        continue;
                    }
                }
            }
            if file_path.is_file() {
                let content = std::fs::read_to_string(&file_path)?;
                return Ok(ProjectSkillDocumentDto {
                    skill_name: skill_relative_path,
                    filename: candidate.to_string(),
                    content,
                });
            }
        }

        Err(AppError::not_found(
            "No document file found in skill directory",
        ))
    })
    .await?
}

#[tauri::command]
pub async fn import_project_skill_to_center(
    store: State<'_, Arc<SkillStore>>,
    project_id: String,
    skill_relative_path: String,
    agent: String,
) -> Result<(), AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        // "Update to center" is the user's explicit overwrite; the frontend
        // already refuses when several copies differ (pushSkillToCenterAndAlign).
        import_project_skill_to_center_internal(
            &store,
            project_id,
            skill_relative_path,
            agent,
            true,
        )
        .map(|_| ())
    })
    .await?
}

/// Push a project skill into the library: overwrite the library skill it
/// matches, or create a new local skill. Without `force`, refuses to overwrite
/// a library copy whose content differs. A copy already in sync is left alone.
pub fn import_project_skill_to_center_internal(
    store: &SkillStore,
    project_id: String,
    skill_relative_path: String,
    agent: String,
    force: bool,
) -> Result<ProjectImportResult, AppError> {
    target_registry::hermes_profiles::with_wsl_probe_pass(|| {
        import_project_skill_to_center_internal_in_pass(
            store,
            project_id,
            skill_relative_path,
            agent,
            force,
        )
    })
}

fn import_project_skill_to_center_internal_in_pass(
    store: &SkillStore,
    project_id: String,
    skill_relative_path: String,
    agent: String,
    force: bool,
) -> Result<ProjectImportResult, AppError> {
    // The CLI and the app can write the library at the same time, so the
    // destination is resolved and authorized under the lock: a plan made
    // before it could miss a same-named skill another writer just installed
    // and overwrite it without --force.
    let _lock = RepoLock::acquire_foreground("import project skill").map_err(AppError::io)?;
    let (mut outcome, skill) =
        resolve_project_import(store, &project_id, &skill_relative_path, &agent)?;
    if let Some(refusal) = project_import_refusal(&outcome, force) {
        return Err(refusal);
    }
    if outcome.action == ProjectImportAction::Unchanged {
        return Ok(outcome);
    }

    let source_path = PathBuf::from(&skill.path);
    let all_managed = store.get_all_skills().map_err(AppError::db)?;
    // Write to the library skill the authorized plan matched (by the same
    // find_best_center_match the UI uses), nothing re-derived after it.
    // After updating, bind source_ref so future imports match by exact path.
    let matched = outcome
        .skill_id
        .as_ref()
        .and_then(|id| all_managed.iter().find(|managed| &managed.id == id));
    if let Some(existing) = matched {
        let central_path = crate::commands::skills::library_dir(&existing.central_path)?;
        let result = installer::install_from_local_to_destination(
            &source_path,
            Some(&existing.name),
            &central_path,
        )
        .map_err(AppError::io)?;
        store
            .update_skill_after_install(
                &existing.id,
                &existing.name,
                result.description.as_deref(),
                existing.source_revision.as_deref(),
                existing.remote_revision.as_deref(),
                Some(&result.content_hash),
                "local_only",
            )
            .map_err(AppError::db)?;
        // Only update source_ref when the match was already by source_ref
        // path (not by hash or name). This avoids permanently rebinding
        // unrelated center skills that merely share a name or content.
        let already_matched_by_ref = source_ref_matches_skill_path(
            &skill.path,
            std::fs::canonicalize(&skill.path).ok().as_ref(),
            existing,
        );
        if existing.source_type == "local" && already_matched_by_ref {
            store
                .update_skill_source_ref(&existing.id, &skill.path)
                .map_err(AppError::db)?;
        }
        crate::core::skill_placement::write_skill_metadata_unlocked(store, &existing.id)
            .map_err(AppError::db)?;
        store.log_audit(
            AuditDraft::new("import")
                .skill(existing.id.clone(), existing.name.clone())
                .detail(format!("from project copy {}", skill.path))
                .ok(),
        );
        outcome.action = ProjectImportAction::Overwrite;
        outcome.skill_id = Some(existing.id.clone());
        outcome.name = existing.name.clone();
        outcome.central_path = Some(existing.central_path.clone());
        reconcile_project_by_id(store, &project_id)?;
        return Ok(outcome);
    }

    let result =
        installer::install_from_local(&source_path, Some(&skill.name)).map_err(AppError::io)?;

    // Keep folder placement, registration and metadata failure cleanup on the
    // same path as other installs; the CLI and GUI share this backend.
    let metadata = super::skills::InstallSourceMetadata {
        source_type: "local".to_string(),
        source_ref: Some(skill.path.clone()),
        source_ref_resolved: None,
        source_subpath: None,
        source_branch: None,
        source_revision: None,
        remote_revision: None,
        update_status: "local_only".to_string(),
    };
    let id = super::skills::store_installed_skill_unlocked(store, &result, &metadata, None)?;
    store.log_audit(
        AuditDraft::new("import")
            .skill(id.clone(), result.name.clone())
            .detail(format!("from project copy {}", skill.path))
            .ok(),
    );

    outcome.action = ProjectImportAction::Create;
    outcome.skill_id = Some(id);
    outcome.name = result.name;
    outcome.central_path = Some(result.central_path.to_string_lossy().to_string());
    reconcile_project_by_id(store, &project_id)?;
    Ok(outcome)
}

#[tauri::command]
pub async fn update_project_skill_to_center(
    store: State<'_, Arc<SkillStore>>,
    project_id: String,
    skill_relative_path: String,
    agent: String,
) -> Result<(), AppError> {
    import_project_skill_to_center(store, project_id, skill_relative_path, agent).await
}

#[tauri::command]
pub fn slugify_skill_names(names: Vec<String>) -> Vec<String> {
    names.iter().map(|n| slugify_skill_dir_name(n)).collect()
}

#[tauri::command]
pub async fn export_skill_to_project(
    store: State<'_, Arc<SkillStore>>,
    skill_id: String,
    project_id: String,
    agents: Option<Vec<String>>,
) -> Result<Vec<CommittedProjectDeploymentDto>, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        export_skill_to_project_internal(&store, skill_id, project_id, agents)
    })
    .await?
}

pub fn export_skill_to_project_internal(
    store: &SkillStore,
    skill_id: String,
    project_id: String,
    agents: Option<Vec<String>>,
) -> Result<Vec<CommittedProjectDeploymentDto>, AppError> {
    target_registry::hermes_profiles::with_wsl_probe_pass(|| {
        export_skill_to_project_internal_in_pass(store, skill_id, project_id, agents)
    })
}

fn export_skill_to_project_internal_in_pass(
    store: &SkillStore,
    skill_id: String,
    project_id: String,
    agents: Option<Vec<String>>,
) -> Result<Vec<CommittedProjectDeploymentDto>, AppError> {
    let project = get_project_record(store, &project_id)?;

    let skill = store
        .get_skill_by_id(&skill_id)
        .map_err(AppError::db)?
        .ok_or_else(|| AppError::not_found("Skill not found"))?;

    let source = PathBuf::from(&skill.central_path);
    let dir_name = sync_engine::target_dir_name(&source, &skill.name);
    ensure_safe_skill_relative_path(&dir_name)?;
    let requested_agent_keys = agents.filter(|items| !items.is_empty()).unwrap_or_else(|| {
        if project.workspace_type == "linked" {
            vec![linked_workspace_agent_key(&project)]
        } else {
            vec!["claude_code".to_string()]
        }
    });
    let agent_keys = if project.workspace_type == "linked" {
        requested_agent_keys
    } else {
        let available_targets: std::collections::HashSet<String> =
            project_agent_targets_for_record(store, &project)
                .into_iter()
                .filter(|target| target.installed && target.enabled)
                .map(|target| target.key)
                .collect();
        // A shared directory's row carries one member's key; map the others
        // onto it so naming any agent that reads the directory works.
        let mut filtered: Vec<String> = Vec::new();
        for key in requested_agent_keys {
            let key = map_to_group_key(store, &project, key);
            if available_targets.contains(&key) && !filtered.contains(&key) {
                filtered.push(key);
            }
        }
        if filtered.is_empty() {
            return Err(AppError::invalid_input(
                "No enabled installed agents selected for this project",
            ));
        }
        filtered
    };

    let plan = plan_project_deploy(store, &project_id, &[skill_id], &agent_keys)?;
    // The GUI only offers "add" where nothing is there yet, so anything in the
    // way, even this same skill, is refused as before.
    if let Some(occupied) = plan
        .iter()
        .find(|target| target.state != ProjectDeployState::Create)
    {
        return Err(AppError::invalid_input(format!(
            "Skill \"{}\" already exists in this workspace for agent {}",
            skill.name, occupied.agent
        )));
    }
    apply_project_deploy(store, &plan)
}

#[tauri::command]
pub async fn update_project_skill_from_center(
    store: State<'_, Arc<SkillStore>>,
    project_id: String,
    skill_relative_path: String,
    agent: String,
) -> Result<(), AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        update_project_skill_from_center_internal(&store, &project_id, &skill_relative_path, &agent)
    })
    .await?
}

fn update_project_skill_from_center_internal(
    store: &SkillStore,
    project_id: &str,
    skill_relative_path: &str,
    agent: &str,
) -> Result<(), AppError> {
    target_registry::hermes_profiles::with_wsl_probe_pass(|| {
        update_project_skill_from_center_internal_in_pass(
            store,
            project_id,
            skill_relative_path,
            agent,
        )
    })
}

fn update_project_skill_from_center_internal_in_pass(
    store: &SkillStore,
    project_id: &str,
    skill_relative_path: &str,
    agent: &str,
) -> Result<(), AppError> {
    ensure_safe_skill_relative_path(skill_relative_path)?;

    let record = store
        .get_project_by_id(project_id)
        .map_err(AppError::db)?
        .ok_or_else(|| AppError::not_found("Workspace not found"))?;

    let configs = agent_skill_configs(store);
    let skills = read_workspace_skills(&record, &configs);
    let skill = skills
        .iter()
        .find(|s| s.relative_path == skill_relative_path && s.agent == agent)
        .ok_or_else(|| AppError::not_found("Skill not found in workspace"))?;

    let all_managed = store.get_all_skills().unwrap_or_default();
    let managed = find_best_center_match(skill, &all_managed)
        .ok_or_else(|| AppError::not_found("No matching skill in center"))?;

    // Mirror the global-workspace protection (agent_workspace.rs): never
    // overwrite a project copy that has unsynced local edits (#225 review).
    if classify_sync_status(skill, Some(managed)) == "project_newer" {
        return Err(AppError::invalid_input(
            "Project skill is newer than the Skills Center version",
        ));
    }

    let (skills_root, disabled_root) = resolve_agent_skills_roots(store, &record, agent)
        .ok_or_else(|| AppError::not_found(format!("Unknown agent: {}", agent)))?;
    let target_path = PathBuf::from(&skill.path);
    if target_path.starts_with(&skills_root) {
        ensure_dir_within_root(&target_path, &skills_root)?;
    } else if disabled_root
        .as_ref()
        .map(|root| target_path.starts_with(root))
        .unwrap_or(false)
    {
        let disabled_root = disabled_root.expect("checked above");
        ensure_dir_within_root(&target_path, &disabled_root)?;
    } else {
        return Err(AppError::invalid_input("Invalid skill directory path"));
    }

    let source = PathBuf::from(&managed.central_path);
    let configured_mode = store.get_setting("sync_mode").map_err(AppError::db)?;
    let mode = project_sync_mode(store, agent, configured_mode.as_deref());
    // UserConfirmed: this intentionally replaces an existing project copy
    // the user chose to update, and project deployments never create
    // `skill_targets` rows, so no record could vouch for it. The
    // project_newer check above is the guard that makes this safe.
    sync_engine::sync_skill(
        &source,
        &target_path,
        mode,
        sync_engine::ReplacePolicy::UserConfirmed,
    )
    .map_err(AppError::io)?;
    reconcile_project_by_id(store, project_id)?;
    Ok(())
}

#[tauri::command]
pub async fn toggle_project_skill(
    store: State<'_, Arc<SkillStore>>,
    project_id: String,
    skill_relative_path: String,
    agent: String,
    enabled: bool,
) -> Result<(), AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        toggle_project_skill_internal(&store, &project_id, &skill_relative_path, &agent, enabled)
    })
    .await?
}

pub fn toggle_project_skill_internal(
    store: &SkillStore,
    project_id: &str,
    skill_relative_path: &str,
    agent: &str,
    enabled: bool,
) -> Result<(), AppError> {
    target_registry::hermes_profiles::with_wsl_probe_pass(|| {
        toggle_project_skill_internal_in_pass(
            store,
            project_id,
            skill_relative_path,
            agent,
            enabled,
        )
    })
}

fn toggle_project_skill_internal_in_pass(
    store: &SkillStore,
    project_id: &str,
    skill_relative_path: &str,
    agent: &str,
    enabled: bool,
) -> Result<(), AppError> {
    ensure_safe_skill_relative_path(skill_relative_path)?;

    let record = store
        .get_project_by_id(project_id)
        .map_err(AppError::db)?
        .ok_or_else(|| AppError::not_found("Workspace not found"))?;

    let (skills_dir, disabled_dir) = resolve_agent_skills_roots(store, &record, agent)
        .ok_or_else(|| AppError::not_found(format!("Unknown agent: {}", agent)))?;
    let disabled_dir = disabled_dir.ok_or_else(|| {
        AppError::invalid_input("This workspace does not support disabling skills")
    })?;

    set_project_skill_enabled_state(&skills_dir, &disabled_dir, skill_relative_path, enabled)?;
    reconcile_project_by_id(store, project_id)?;
    Ok(())
}

#[tauri::command]
pub async fn delete_project_skill(
    store: State<'_, Arc<SkillStore>>,
    project_id: String,
    skill_relative_path: String,
    agent: String,
) -> Result<(), AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        // The frontend has already asked before removing a copy that is not
        // in sync (confirmUnsyncedRemoval), so the guard below is the CLI's.
        delete_project_skill_internal(&store, project_id, skill_relative_path, agent, true)
    })
    .await?
}

/// Remove one skill directory from a project workspace: the enabled copy if
/// there is one, else the disabled one (the slot the GUI has always picked).
/// Without `force`, refuses unless that very directory is a recognizable
/// skill that is safe to remove.
pub fn delete_project_skill_internal(
    store: &SkillStore,
    project_id: String,
    skill_relative_path: String,
    agent: String,
    force: bool,
) -> Result<(), AppError> {
    target_registry::hermes_profiles::with_wsl_probe_pass(|| {
        delete_project_skill_internal_in_pass(store, project_id, skill_relative_path, agent, force)
    })
}

fn delete_project_skill_internal_in_pass(
    store: &SkillStore,
    project_id: String,
    skill_relative_path: String,
    agent: String,
    force: bool,
) -> Result<(), AppError> {
    ensure_safe_skill_relative_path(&skill_relative_path)?;

    let record = get_project_record(store, &project_id)?;
    ensure_workspace_path_exists(&record)?;

    let (skills_root, disabled_root) = resolve_agent_skills_roots(store, &record, &agent)
        .ok_or_else(|| AppError::not_found(format!("Unknown agent: {}", agent)))?;
    let skills_dir = skills_root.join(&skill_relative_path);
    let disabled_dir = disabled_root
        .as_ref()
        .map(|root| root.join(&skill_relative_path));

    let (target, target_root) = if skills_dir.is_dir() {
        (skills_dir, skills_root)
    } else if let Some(disabled_dir) = disabled_dir.filter(|path| path.is_dir()) {
        (
            disabled_dir,
            disabled_root.expect("present when disabled_dir exists"),
        )
    } else {
        return Err(AppError::not_found("Skill directory not found"));
    };

    ensure_dir_within_root(&target, &target_root)?;
    // Check the directory that is about to go, not one found by name: the
    // enabled and disabled slots can hold different things.
    if !force {
        ensure_removable(store, &record, &target)?;
    }
    remove_workspace_skill_target(&target)?;
    reconcile_project_by_id(store, &project_id)?;
    Ok(())
}

/// Remove a project skill copy that overlaps an active global deployment of the
/// exact same central library skill (`match_reason == "same_skill"`).
///
/// Under `RepoLock`:
/// 1. Refuses unconditionally if the folder is not a live `same_skill` overlap
///    bound to the overlapping central `skill_id` (always refuses
///    `same_frontmatter_name` distinct skills, even when `allow_discard_edits`
///    is true).
/// 2. Re-classifies live disk state via `target_sync::observe_deployment_for_redundancy`.
///    When `!allow_discard_edits`, requires `LinkedInSync` OR `InSync` with zero
///    target-only local/gitignored files and zero protected entries; otherwise
///    returns `ErrorKind::TargetConflict` so the UI asks for explicit discard
///    confirmation (`CODEX-W3-2`, `AGY-W3-1`).
#[tauri::command]
pub async fn remove_redundant_project_skill(
    store: State<'_, Arc<SkillStore>>,
    project_id: String,
    skill_relative_path: String,
    agent: String,
    allow_discard_edits: Option<bool>,
) -> Result<(), AppError> {
    let store = store.inner().clone();
    let allow_discard_edits = allow_discard_edits.unwrap_or(false);
    tauri::async_runtime::spawn_blocking(move || {
        remove_redundant_project_skill_internal(
            &store,
            &project_id,
            &skill_relative_path,
            &agent,
            allow_discard_edits,
        )
    })
    .await?
}

pub fn remove_redundant_project_skill_internal(
    store: &SkillStore,
    project_id: &str,
    skill_relative_path: &str,
    agent: &str,
    allow_discard_edits: bool,
) -> Result<(), AppError> {
    target_registry::hermes_profiles::with_wsl_probe_pass(|| {
        remove_redundant_project_skill_internal_in_pass(
            store,
            project_id,
            skill_relative_path,
            agent,
            allow_discard_edits,
        )
    })
}

fn remove_redundant_project_skill_internal_in_pass(
    store: &SkillStore,
    project_id: &str,
    skill_relative_path: &str,
    agent: &str,
    allow_discard_edits: bool,
) -> Result<(), AppError> {
    ensure_safe_skill_relative_path(skill_relative_path)?;
    let _repo_lock =
        RepoLock::acquire_foreground("remove redundant project skill").map_err(AppError::io)?;

    let record = get_project_record(store, project_id)?;
    // Non-waking lexical WSL guard BEFORE any filesystem access (`M4`).
    target_registry::hermes_profiles::ensure_wsl_path_running(&record.path)
        .map_err(|err| AppError::io(format!("{err:#}")))?;
    if let Some(disabled_path) = record.disabled_path.as_deref() {
        target_registry::hermes_profiles::ensure_wsl_path_running(disabled_path)
            .map_err(|err| AppError::io(format!("{err:#}")))?;
    }
    ensure_workspace_path_exists(&record)?;

    let group = project_agent_group(store, &record, agent)
        .ok_or_else(|| AppError::not_found(format!("Unknown agent: {agent}")))?;
    target_registry::hermes_profiles::ensure_wsl_path_running(&group.skills_root)
        .map_err(|err| AppError::io(format!("{err:#}")))?;
    if let Some(disabled_root) = group.disabled_root.as_deref() {
        target_registry::hermes_profiles::ensure_wsl_path_running(&disabled_root.to_string_lossy())
            .map_err(|err| AppError::io(format!("{err:#}")))?;
    }
    let skills_root = PathBuf::from(&group.skills_root);
    let target_path = skills_root.join(skill_relative_path);
    target_registry::hermes_profiles::ensure_wsl_path_running(&target_path.to_string_lossy())
        .map_err(|err| AppError::io(format!("{err:#}")))?;
    ensure_dir_within_root(&target_path, &skills_root)?;
    target_sync::ensure_no_symlink_ancestors(&skills_root, skill_relative_path)
        .map_err(|err| AppError::invalid_input(format!("{err:#}")))?;

    if std::fs::symlink_metadata(&target_path).is_err() {
        return Err(AppError::not_found("Skill directory not found"));
    }

    // Refuse unconditionally before scanning or deleting if destination coincides
    // with, resides inside, or encompasses central library storage (`B1`).
    deployment_diagnostics::ensure_removal_preserves_central_library(&target_path, None)
        .map_err(|err| AppError::invalid_input(format!("{err:#}")))?;

    let configs = agent_skill_configs(store);
    let all_managed = store.get_all_skills_strict().map_err(AppError::db)?;
    let index = CenterSkillIndex::new(&all_managed);
    let scan = scan_and_reconcile_project(store, &record, &index, &configs)?;

    let target_path_str = target_path.to_string_lossy().to_string();
    let variant = scan
        .skills
        .iter()
        .find(|s| s.enabled && target_registry::same_platform_path(&s.path, &target_path_str))
        .ok_or_else(|| {
            AppError::invalid_input(
                "Project skill is not an active enabled skill in this agent directory",
            )
        })?;

    let diag_ctx = deployment_diagnostics::GlobalDiagnosticsContext::load(store)
        .map_err(AppError::db)?;
    let diagnostics = deployment_diagnostics::diagnose_project_skills_with_full_context(
        &record,
        &scan.skills,
        &all_managed,
        &diag_ctx,
    );

    let matching_overlaps: Vec<&DeploymentOverlapDto> = diagnostics
        .overlaps
        .iter()
        .filter(|ov| target_registry::same_platform_path(&ov.project_path, &variant.path))
        .collect();

    let same_skill_overlap = matching_overlaps
        .iter()
        .find(|ov| ov.match_reason == "same_skill" && ov.skill_id.is_some());

    let Some(overlap) = same_skill_overlap else {
        if matching_overlaps
            .iter()
            .any(|ov| ov.match_reason == "same_frontmatter_name")
        {
            return Err(AppError::invalid_input(format!(
                "Refusing to remove '{}': this is a distinct skill sharing a frontmatter name (same_frontmatter_name), not a redundant copy of the global skill",
                variant.relative_path
            )));
        }
        return Err(AppError::invalid_input(format!(
            "Refusing to remove '{}': no active global same_skill overlap was found for this project skill",
            variant.relative_path
        )));
    };

    let overlap_skill_id = overlap
        .skill_id
        .as_deref()
        .expect("checked is_some above");

    // Verify the project folder is actually bound to the overlapping central `skill_id`.
    let project_targets = store
        .list_deployment_targets_for_project(&record.id)
        .map_err(AppError::db)?;
    let mut matched_dep: Option<(DeploymentTargetRecord, DeploymentRecord)> = None;
    for target in project_targets {
        let deps = store
            .list_deployments_for_target(&target.id)
            .map_err(AppError::db)?;
        if let Some(dep) = deps.into_iter().find(|d| {
            d.enabled && target_registry::same_platform_path(&d.target_path, &variant.path)
        }) {
            matched_dep = Some((target, dep));
            break;
        }
    }

    let Some((target_rec, dep_rec)) = matched_dep else {
        return Err(AppError::invalid_input(format!(
            "Refusing to remove '{}': folder is not tracked as a deployment of the overlapping central skill",
            variant.relative_path
        )));
    };
    if dep_rec.skill_id != overlap_skill_id {
        return Err(AppError::invalid_input(format!(
            "Refusing to remove '{}': folder is bound to skill '{}', not overlapping central skill '{}'",
            variant.relative_path, dep_rec.skill_id, overlap_skill_id
        )));
    }

    let skill_rec = all_managed
        .iter()
        .find(|s| s.id == overlap_skill_id)
        .ok_or_else(|| AppError::not_found("Overlapping central skill not found"))?;

    // Re-verify against the resolved central library skill directory itself (`B1`)
    // and ensure the matched deployment/target paths are not on a stopped WSL distro (`M4`).
    target_registry::hermes_profiles::ensure_wsl_path_running(&target_rec.skills_dir)
        .map_err(|err| AppError::io(format!("{err:#}")))?;
    target_registry::hermes_profiles::ensure_wsl_path_running(&dep_rec.target_path)
        .map_err(|err| AppError::io(format!("{err:#}")))?;
    deployment_diagnostics::ensure_removal_preserves_central_library(
        &target_path,
        Some(Path::new(&skill_rec.central_path)),
    )
    .map_err(|err| AppError::invalid_input(format!("{err:#}")))?;

    let observed = target_sync::observe_deployment_for_redundancy(&dep_rec, &target_rec, skill_rec)
        .map_err(|err| AppError::io(format!("{err:#}")))?;

    if !allow_discard_edits {
        let refusal_reason: Option<String> = match observed.status.state {
            target_sync::TargetSyncState::LinkedInSync => None,
            target_sync::TargetSyncState::InSync => {
                if !observed.protected_entries.is_empty() {
                    Some(format!(
                        "project copy contains protected entries ({}) that would be permanently lost",
                        observed.protected_entries.join(", ")
                    ))
                } else if observed.has_local_only_files {
                    Some(format!(
                        "project copy contains target-only local/gitignored files ({}) that would be permanently lost",
                        observed.local_only_files.join(", ")
                    ))
                } else {
                    None
                }
            }
            other => Some(format!(
                "project copy is '{}' (not provably in_sync with the library) and may hold unique local edits",
                other.as_str()
            )),
        };

        if let Some(reason) = refusal_reason {
            return Err(AppError::target_conflict(
                format!(
                    "Refusing to remove '{}' without discard confirmation: {reason}",
                    variant.relative_path
                ),
                vec![TargetConflictDetail {
                    path: target_path_str,
                    reason,
                }],
            ));
        }
    }

    remove_workspace_skill_target(&target_path)?;
    baseline::forget_deployment_tree(&dep_rec.id);
    reconcile_project_by_id(store, project_id)?;

    store.log_audit(
        AuditDraft::new("remove_redundant_project_skill")
            .skill(skill_rec.id.clone(), skill_rec.name.clone())
            .detail(format!(
                "removed overlapping project copy {} (allow_discard_edits={})",
                variant.path, allow_discard_edits
            ))
            .ok(),
    );
    Ok(())
}

/// Remove exactly the copy a removal plan named. Without `force`, the copy is
/// checked again first.
pub fn remove_planned_project_copy(
    store: &SkillStore,
    project_id: &str,
    target: &ProjectRemovalTarget,
    force: bool,
) -> Result<(), AppError> {
    let record = get_project_record(store, project_id)?;
    ensure_workspace_path_exists(&record)?;
    let group = project_agent_group(store, &record, &target.agent)
        .ok_or_else(|| AppError::not_found(format!("Unknown agent: {}", target.agent)))?;
    let path = PathBuf::from(&target.path);
    let root = std::iter::once(PathBuf::from(&group.skills_root))
        .chain(group.disabled_root.clone())
        .find(|root| path.starts_with(root))
        .ok_or_else(|| AppError::invalid_input("Invalid skill directory path"))?;
    ensure_dir_within_root(&path, &root)?;
    if !force {
        ensure_removable(store, &record, &path)?;
    }
    remove_workspace_skill_target(&path)?;
    reconcile_project_by_id(store, project_id)?;
    Ok(())
}

/// Refuse unless what sits at `target` is a scanned project skill whose
/// removal cannot lose content the library lacks.
fn ensure_removable(store: &SkillStore, record: &ProjectRecord, target: &Path) -> Result<(), AppError> {
    let configs = agent_skill_configs(store);
    let variants = read_workspace_skills(record, &configs);
    let all_managed = store.get_all_skills().map_err(AppError::db)?;
    let reason = match variants.iter().find(|v| Path::new(&v.path) == target) {
        None => Some("is not a recognizable skill directory".to_string()),
        Some(variant) => {
            let matched = find_best_center_match(variant, &all_managed);
            let status = classify_sync_status(variant, matched);
            (!removal_is_safe(variant, matched, &status))
                .then(|| unsafe_removal_reason(&status))
        }
    };
    match reason {
        None => Ok(()),
        Some(reason) => Err(AppError::target_conflict(
            "Refusing to remove a project skill copy that may hold content not in the library",
            vec![TargetConflictDetail {
                path: target.to_string_lossy().to_string(),
                reason,
            }],
        )),
    }
}

// ── Planning shared by the project commands and the projects CLI ──────────
//
// The GUI decides a lot in the frontend before it calls a project command: it
// only offers "add" where nothing sits in the way, and it asks before removing
// a copy that is not in sync. The CLI has no such frontend, so the checks it
// needs live here, where a dry run and the real run read the same answer.

fn get_project_record(store: &SkillStore, project_id: &str) -> Result<ProjectRecord, AppError> {
    store
        .get_project_by_id(project_id)
        .map_err(AppError::db)?
        .ok_or_else(|| AppError::not_found("Workspace not found"))
}

/// A workspace whose folder is gone scans as "no skills", and a deploy into it
/// would `create_dir_all` the project back into existence. Refuse instead.
fn ensure_workspace_path_exists(rec: &ProjectRecord) -> Result<(), AppError> {
    if Path::new(&rec.path).is_dir() {
        Ok(())
    } else {
        Err(AppError::invalid_input(format!(
            "Project path does not exist: {}",
            rec.path
        )))
    }
}

/// One project skills directory and the agents that read it. `key` is the
/// agent the directory's row is filed under (the first registered adapter
/// that reads it), which is the key project scans report as `agent`.
#[derive(Serialize, Clone, Debug)]
pub struct ProjectAgentGroup {
    pub key: String,
    pub shared_by: Vec<String>,
    pub skills_root: String,
    #[serde(skip)]
    pub disabled_root: Option<PathBuf>,
}

/// Resolve any agent key to the project directory it writes into. Warp, Cline
/// and GitLab Duo all read `.agents/skills`, and the row is filed under one of
/// them, so a caller naming another member must land on the same directory
/// instead of being told the agent is not available.
pub fn project_agent_group(
    store: &SkillStore,
    rec: &ProjectRecord,
    agent: &str,
) -> Option<ProjectAgentGroup> {
    if rec.workspace_type == "linked" {
        let key = linked_workspace_agent_key(rec);
        if key != agent {
            return None;
        }
        return Some(ProjectAgentGroup {
            shared_by: vec![key.clone()],
            key,
            skills_root: rec.path.clone(),
            disabled_root: rec.disabled_path.as_ref().map(PathBuf::from),
        });
    }

    let adapters = tool_adapters::all_tool_adapters(store);
    let dir = adapters
        .iter()
        .find(|adapter| adapter.key == agent)?
        .project_relative_skills_dir()
        .to_string();
    if dir.is_empty() {
        return None;
    }
    let key = agent_skill_configs(store)
        .into_iter()
        .find(|config| config.relative_skills_dir == dir)?
        .key;
    let shared_by = adapters
        .iter()
        .filter(|adapter| adapter.project_relative_skills_dir() == dir)
        .map(|adapter| adapter.key.clone())
        .collect();
    let (skills_root, disabled_root) = resolve_agent_skills_roots(store, rec, &key)?;
    Some(ProjectAgentGroup {
        key,
        shared_by,
        skills_root: skills_root.to_string_lossy().to_string(),
        disabled_root,
    })
}

/// Every directory group of a workspace, in the order its rows are listed.
pub fn project_agent_groups(store: &SkillStore, rec: &ProjectRecord) -> Vec<ProjectAgentGroup> {
    if rec.workspace_type == "linked" {
        return project_agent_group(store, rec, &linked_workspace_agent_key(rec))
            .into_iter()
            .collect();
    }
    agent_skill_configs(store)
        .into_iter()
        .filter_map(|config| project_agent_group(store, rec, &config.key))
        .collect()
}

fn map_to_group_key(store: &SkillStore, rec: &ProjectRecord, agent: String) -> String {
    project_agent_group(store, rec, &agent)
        .map(|group| group.key)
        .unwrap_or(agent)
}

/// The scanned copy of a skill directory for one directory group. Exact match
/// first; on a case-insensitive filesystem the directory may differ in case.
fn find_variant<'a>(
    variants: &'a [project_scanner::ProjectSkillInfo],
    agent: &str,
    relative_path: &str,
) -> Option<&'a project_scanner::ProjectSkillInfo> {
    variants
        .iter()
        .find(|v| v.agent == agent && v.relative_path == relative_path)
        .or_else(|| {
            variants.iter().find(|v| {
                v.agent == agent && v.relative_path.eq_ignore_ascii_case(relative_path)
            })
        })
}

#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProjectDeployState {
    Create,
    AlreadyDeployed,
    Conflict,
}

#[derive(Serialize, Clone, Debug)]
pub struct ProjectDeployTarget {
    pub skill_id: String,
    pub skill: String,
    pub agent: String,
    pub shared_by: Vec<String>,
    pub path: String,
    pub state: ProjectDeployState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sync_status: Option<String>,
    /// Non-blocking overlap and frontmatter name-collision warnings (F8).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    #[serde(skip)]
    source: PathBuf,
    #[serde(skip)]
    project_id: String,
}

/// Decide, without writing, what deploying `skill_ids` to `agents` in a
/// project would do for each (skill, directory) pair: create it, find this
/// very skill already there, or find something else in the way.
///
/// Agents must be installed and enabled (any member of a shared directory
/// counts, as in the project's agent rows); linked workspaces accept only
/// their own key.
pub fn plan_project_deploy(
    store: &SkillStore,
    project_id: &str,
    skill_ids: &[String],
    agents: &[String],
) -> Result<Vec<ProjectDeployTarget>, AppError> {
    target_registry::hermes_profiles::with_wsl_probe_pass(|| {
        plan_project_deploy_in_pass(store, project_id, skill_ids, agents)
    })
}

fn plan_project_deploy_in_pass(
    store: &SkillStore,
    project_id: &str,
    skill_ids: &[String],
    agents: &[String],
) -> Result<Vec<ProjectDeployTarget>, AppError> {
    let project = get_project_record(store, project_id)?;
    ensure_workspace_path_exists(&project)?;
    if agents.is_empty() {
        return Err(AppError::invalid_input("No agent selected"));
    }

    let rows = project_agent_targets_for_record(store, &project);
    let mut groups: Vec<ProjectAgentGroup> = Vec::new();
    for agent in agents {
        let group = project_agent_group(store, &project, agent)
            .ok_or_else(|| AppError::not_found(format!("Unknown agent: {}", agent)))?;
        if project.workspace_type != "linked" {
            let row = rows
                .iter()
                .find(|row| row.key == group.key)
                .ok_or_else(|| AppError::not_found(format!("Unknown agent: {}", agent)))?;
            if !row.installed {
                return Err(AppError::invalid_input(format!(
                    "Agent is not installed: {}",
                    agent
                )));
            }
            if !row.enabled {
                return Err(AppError::invalid_input(format!("Agent is disabled: {}", agent)));
            }
        }
        if !groups.iter().any(|existing| existing.key == group.key) {
            groups.push(group);
        }
    }

    let configs = agent_skill_configs(store);
    let variants = read_workspace_skills(&project, &configs);
    let all_managed = store.get_all_skills().map_err(AppError::db)?;
    let diag_ctx = deployment_diagnostics::GlobalDiagnosticsContext::load(store)
        .map_err(AppError::db)?;

    let mut plan = Vec::new();
    let mut plan_meta: Vec<(SkillRecord, String, String)> = Vec::new();
    for skill_id in skill_ids {
        let skill = store
            .get_skill_by_id(skill_id)
            .map_err(AppError::db)?
            .ok_or_else(|| AppError::not_found("Skill not found"))?;
        let source = PathBuf::from(&skill.central_path);
        // The write copies or links this directory; without it the run fails,
        // so the plan (and with it a dry run) fails first.
        if !source.is_dir() {
            return Err(AppError::not_found(format!(
                "Library copy of \"{}\" is missing: {}",
                skill.name,
                source.display()
            )));
        }
        let dir_name = sync_engine::target_dir_name(&source, &skill.name);
        ensure_safe_skill_relative_path(&dir_name)?;

        for group in &groups {
            let enabled_path = Path::new(&group.skills_root).join(&dir_name);
            let disabled_path = group.disabled_root.as_ref().map(|root| root.join(&dir_name));
            // symlink_metadata, not exists(): a dangling link is in the way too.
            let occupied = std::iter::once(enabled_path.clone())
                .chain(disabled_path)
                .find(|path| std::fs::symlink_metadata(path).is_ok());

            let (state, sync_status, path) = match occupied {
                None => (ProjectDeployState::Create, None, enabled_path),
                Some(path) => {
                    let variant = find_variant(&variants, &group.key, &dir_name);
                    let matched = variant.and_then(|v| find_best_center_match(v, &all_managed));
                    match (variant, matched) {
                        (Some(variant), Some(matched)) if matched.id == skill.id => (
                            ProjectDeployState::AlreadyDeployed,
                            Some(classify_sync_status(variant, Some(matched))),
                            path,
                        ),
                        _ => (ProjectDeployState::Conflict, None, path),
                    }
                }
            };
            let target_path_str = path.to_string_lossy().to_string();
            let rel_dir = configs
                .iter()
                .find(|cfg| cfg.key == group.key)
                .map(|cfg| cfg.relative_skills_dir.clone())
                .unwrap_or_else(|| group.skills_root.clone());
            plan_meta.push((skill.clone(), rel_dir, dir_name.clone()));
            plan.push(ProjectDeployTarget {
                skill_id: skill.id.clone(),
                skill: skill.name.clone(),
                agent: group.key.clone(),
                shared_by: group.shared_by.clone(),
                path: target_path_str,
                state,
                sync_status,
                warnings: Vec::new(),
                source: source.clone(),
                project_id: project.id.clone(),
            });
        }
    }

    // Two library skills whose directories share a name (`a/demo`, `b/demo`)
    // would both be written to one project directory; only the first would
    // land. Refuse the batch instead of reporting both as created.
    let mut collisions: Vec<TargetConflictDetail> = Vec::new();
    for (index, target) in plan.iter().enumerate() {
        if target.state != ProjectDeployState::Create {
            continue;
        }
        if let Some(earlier) = plan[..index].iter().find(|earlier| {
            earlier.state == ProjectDeployState::Create
                && earlier.path == target.path
                && earlier.skill_id != target.skill_id
        }) {
            collisions.push(TargetConflictDetail {
                path: target.path.clone(),
                // Names alone can match (both frontmatter names may be
                // "demo"), so say which library directories collide.
                reason: format!(
                    "skills \"{}\" ({}) and \"{}\" ({}) would both be written here",
                    earlier.skill,
                    earlier.source.display(),
                    target.skill,
                    target.source.display()
                ),
            });
        }
    }
    if !collisions.is_empty() {
        return Err(AppError::target_conflict(
            format!(
                "Refusing to deploy: {} project target(s) would receive two different skills",
                collisions.len()
            ),
            collisions,
        ));
    }

    // Evaluate non-blocking overlap & frontmatter name-collision warnings across
    // the effective combined set (existing active skills + all proposed batch entries) (`CODEX-19`).
    let candidates: Vec<deployment_diagnostics::PlannedDeployCandidate<'_>> = plan
        .iter()
        .zip(&plan_meta)
        .map(|(target, (skill, rel_dir, rel_path))| {
            deployment_diagnostics::PlannedDeployCandidate {
                skill,
                agent_group: &target.agent,
                relative_dir: rel_dir,
                relative_path: rel_path,
                target_path: &target.path,
            }
        })
        .collect();
    let batch_warnings = deployment_diagnostics::diagnose_planned_deploy_batch_with_full_context(
        &project,
        &variants,
        &all_managed,
        &diag_ctx,
        &candidates,
    );
    for (target, warnings) in plan.iter_mut().zip(batch_warnings) {
        target.warnings = warnings;
    }

    Ok(plan)
}

/// The refusal for a deploy plan that has something else in the way, in the
/// shape the CLI envelope and the frontend already read. `None` when clear.
pub fn project_deploy_conflicts(plan: &[ProjectDeployTarget]) -> Option<AppError> {
    let conflicts: Vec<TargetConflictDetail> = plan
        .iter()
        .filter(|target| target.state == ProjectDeployState::Conflict)
        .map(|target| TargetConflictDetail {
            path: target.path.clone(),
            reason: "exists and is not this library skill".to_string(),
        })
        .collect();
    if conflicts.is_empty() {
        return None;
    }
    Some(AppError::target_conflict(
        format!(
            "Refusing to deploy: {} of {} project target(s) already hold something else",
            conflicts.len(),
            plan.len()
        ),
        conflicts,
    ))
}

/// Write the `Create` targets of a plan. Callers decide first what to do about
/// conflicts and existing copies; NoClobber still refuses anything that
/// appeared since the plan was made.
pub fn apply_project_deploy(
    store: &SkillStore,
    plan: &[ProjectDeployTarget],
) -> Result<Vec<CommittedProjectDeploymentDto>, AppError> {
    // Serialize project deployment, reconciliation, ref pinning, and SQLite
    // persistence under `RepoLock` so a concurrent `sweep_deployment_refs`
    // cannot observe a freshly pinned ref before `deployed_tree_oid` is
    // committed (`R2-04`).
    let _repo_lock = RepoLock::acquire_foreground("apply project deploy").map_err(AppError::io)?;
    let configured_mode = store.get_setting("sync_mode").map_err(AppError::db)?;
    // Two agents can resolve to the same project skills root; write it once.
    let mut written: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    let mut touched_projects: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut deployed_records: Vec<(String, PathBuf, String, String)> = Vec::new();
    let mut pending_copy_trees: Vec<(String, PathBuf, String)> = Vec::new();
    for target in plan
        .iter()
        .filter(|target| target.state == ProjectDeployState::Create)
    {
        let target_dir = PathBuf::from(&target.path);
        if !written.insert(target_dir.clone()) {
            continue;
        }
        if let Some(parent) = target_dir.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mode = project_sync_mode(store, &target.agent, configured_mode.as_deref());
        let deployed = sync_engine::deploy_skill_with_fallback(
            &target.source,
            &target_dir,
            mode,
            sync_engine::ReplacePolicy::NoClobber,
            sync_engine::link_fallback_for_tool(&target.agent),
        )
        .map_err(AppError::io)?;
        if !target.project_id.is_empty() {
            touched_projects.insert(target.project_id.clone());
            deployed_records.push((
                target.project_id.clone(),
                target_dir.clone(),
                target.skill_id.clone(),
                target.agent.clone(),
            ));
            if deployed.mode == sync_engine::SyncMode::Copy {
                let can_pin = {
                    #[cfg(test)]
                    {
                        crate::core::central_repo::base_dir_override_active()
                    }
                    #[cfg(not(test))]
                    {
                        true
                    }
                };
                match deployed.written_tree_oid {
                    Some(tree_oid) => {
                        pending_copy_trees.push((target.project_id.clone(), target_dir, tree_oid));
                    }
                    None if can_pin => {
                        return Err(AppError::io(format!(
                            "Deployed project copy at {} without a baseline tree snapshot",
                            target_dir.display()
                        )));
                    }
                    None => {}
                }
            }
        }
    }
    for project_id in touched_projects {
        reconcile_project_by_id(store, &project_id)?;
    }
    for (project_id, target_dir, tree_oid) in pending_copy_trees {
        let target_str = target_dir.to_string_lossy();
        let targets = store
            .list_deployment_targets_for_project(&project_id)
            .map_err(AppError::db)?;
        // Collect ALL project reader deployments sharing this physical skill
        // directory (not just the first matching reader, `R2-06`).
        let mut matched_deps = Vec::new();
        for t in targets {
            let deps = store
                .list_deployments_for_target(&t.id)
                .map_err(AppError::db)?;
            for dep in deps {
                if target_registry::same_platform_path(&dep.target_path, &target_str) {
                    matched_deps.push(dep);
                }
            }
        }
        if matched_deps.is_empty() {
            return Err(AppError::internal(format!(
                "Deployed project copy at {} could not be matched to a reconciled deployment record to pin its base tree",
                target_dir.display()
            )));
        }

        // Pin and persist every sharing reader's deployment, reconciling and
        // surfacing any per-reader pin/DB/ref-rollback failure (`CODEX-W2-5`, `R2-05`, `R2-06`).
        let mut reader_errors = Vec::new();
        for mut dep in matched_deps {
            let ref_pin = match baseline::CommittedRefPin::pin(&dep.id, &tree_oid) {
                Ok(pin) => pin,
                Err(err) => {
                    let _ = store.clear_deployment_tree_oid(&dep.id);
                    reader_errors.push(format!(
                        "deployment {} (target {}): failed to pin base tree: {err:#}",
                        dep.id, dep.target_id
                    ));
                    continue;
                }
            };
            dep.deployed_tree_oid = Some(tree_oid.clone());
            #[cfg(test)]
            if let Err(err) = crate::core::target_sync::safety::invoke_before_db_commit_hook() {
                let rb_note = match ref_pin.rollback() {
                    Ok(()) => String::new(),
                    Err(rb_err) => format!(" (ref rollback failed: {rb_err:#})"),
                };
                reader_errors.push(format!(
                    "deployment {} (target {}): failed before persist: {err:#}{rb_note}",
                    dep.id, dep.target_id
                ));
                continue;
            }
            if let Err(err) = store.upsert_deployment(&dep) {
                let rb_note = match ref_pin.rollback() {
                    Ok(()) => String::new(),
                    Err(rb_err) => format!(" (ref rollback failed: {rb_err:#})"),
                };
                reader_errors.push(format!(
                    "deployment {} (target {}): failed to persist base tree: {err:#}{rb_note}",
                    dep.id, dep.target_id
                ));
                continue;
            }
            ref_pin.finalize();
        }
        if !reader_errors.is_empty() {
            return Err(AppError::db(format!(
                "Deployed project copy at {}, but base-tree persistence failed for {} reader(s): {}",
                target_dir.display(),
                reader_errors.len(),
                reader_errors.join("; ")
            )));
        }
    }

    let mut committed = Vec::with_capacity(deployed_records.len());
    for (project_id, target_dir, skill_id, agent_key) in deployed_records {
        let target_str = target_dir.to_string_lossy();
        let targets = store
            .list_deployment_targets_for_project(&project_id)
            .map_err(AppError::db)?;
        let mut found: Option<CommittedProjectDeploymentDto> = None;
        for t in &targets {
            let deps = store
                .list_deployments_for_target(&t.id)
                .map_err(AppError::db)?;
            for dep in deps {
                if target_registry::same_platform_path(&dep.target_path, &target_str) {
                    let dto = CommittedProjectDeploymentDto {
                        deployment_id: dep.id,
                        skill_id: dep.skill_id,
                        agent_key: t.agent_key.clone(),
                        relative_path: dep.relative_path,
                        target_path: dep.target_path,
                        mode: dep.mode,
                    };
                    let exact = dto.skill_id == skill_id && dto.agent_key == agent_key;
                    found = Some(dto);
                    if exact {
                        break;
                    }
                }
            }
            if found
                .as_ref()
                .is_some_and(|d| d.skill_id == skill_id && d.agent_key == agent_key)
            {
                break;
            }
        }
        if let Some(dto) = found {
            committed.push(dto);
        }
    }

    Ok(committed)
}

#[derive(Serialize, Clone, Debug)]
pub struct ProjectRemovalTarget {
    pub skill_id: String,
    pub skill: String,
    pub agent: String,
    pub shared_by: Vec<String>,
    pub relative_path: String,
    pub path: String,
    pub sync_status: String,
    /// False when the copy may hold content the library does not have.
    pub safe: bool,
}

/// Only a hash match proves a copy holds nothing of its own; `center_newer`
/// is reached after the hashes already differed (see pushSkillToCenterAndAlign
/// in ProjectDetail.tsx). A symlink holds no content of its own either.
///
/// A link is safe only when it resolves to the matched library skill's own
/// directory, i.e. it is our deployment. A link the user made to somewhere
/// else is their configuration, whatever its target holds.
fn removal_is_safe(
    variant: &project_scanner::ProjectSkillInfo,
    matched: Option<&SkillRecord>,
    sync_status: &str,
) -> bool {
    let is_link = std::fs::symlink_metadata(&variant.path)
        .is_ok_and(|meta| meta.file_type().is_symlink());
    if is_link {
        return matched.is_some_and(|managed| {
            match (
                dunce::canonicalize(&variant.path),
                dunce::canonicalize(&managed.central_path),
            ) {
                (Ok(link_target), Ok(library_copy)) => link_target == library_copy,
                _ => false,
            }
        });
    }
    // A real copy needs equal hashes *and* nothing the library copy lacks:
    // the hash skips `.gitignore`, `.git` and links, so equal hashes alone
    // would let those go with it (#593). An unreadable entry is not proof of
    // absence, so an error here is unsafe too.
    sync_status == "in_sync"
        && matched.is_some_and(|managed| {
            crate::core::removals::removed_paths(
                Path::new(&variant.path),
                Path::new(&managed.central_path),
            )
            .is_ok_and(|extra| extra.is_empty())
        })
}

/// Why a copy is not safe to remove. An in-sync copy can only be unsafe
/// because it holds entries the hash does not see.
fn unsafe_removal_reason(sync_status: &str) -> String {
    if sync_status == "in_sync" {
        "has content not in the library (files the library copy lacks, such as .gitignore, .git or links)".to_string()
    } else {
        format!("has content not in the library (sync status: {sync_status})")
    }
}

/// The project copies of library skills `skill_ids` that an undeploy would
/// remove. Empty `agents` means every directory of the project. Agents that
/// are disabled or uninstalled are accepted, so stale copies can be cleaned.
/// Copies that match no library skill (`project_only`) are never listed.
pub fn plan_project_undeploy(
    store: &SkillStore,
    project_id: &str,
    skill_ids: &[String],
    agents: &[String],
) -> Result<Vec<ProjectRemovalTarget>, AppError> {
    target_registry::hermes_profiles::with_wsl_probe_pass(|| {
        plan_project_undeploy_in_pass(store, project_id, skill_ids, agents)
    })
}

fn plan_project_undeploy_in_pass(
    store: &SkillStore,
    project_id: &str,
    skill_ids: &[String],
    agents: &[String],
) -> Result<Vec<ProjectRemovalTarget>, AppError> {
    let project = get_project_record(store, project_id)?;
    ensure_workspace_path_exists(&project)?;

    let groups = if agents.is_empty() {
        project_agent_groups(store, &project)
    } else {
        let mut groups: Vec<ProjectAgentGroup> = Vec::new();
        for agent in agents {
            let group = project_agent_group(store, &project, agent)
                .ok_or_else(|| AppError::not_found(format!("Unknown agent: {}", agent)))?;
            if !groups.iter().any(|existing| existing.key == group.key) {
                groups.push(group);
            }
        }
        groups
    };
    for skill_id in skill_ids {
        if store.get_skill_by_id(skill_id).map_err(AppError::db)?.is_none() {
            return Err(AppError::not_found("Skill not found"));
        }
    }

    let configs = agent_skill_configs(store);
    let variants = read_workspace_skills(&project, &configs);
    let all_managed = store.get_all_skills().map_err(AppError::db)?;

    let mut plan = Vec::new();
    for variant in &variants {
        let Some(group) = groups.iter().find(|group| group.key == variant.agent) else {
            continue;
        };
        let Some(matched) = find_best_center_match(variant, &all_managed) else {
            continue;
        };
        if !skill_ids.contains(&matched.id) {
            continue;
        }
        let sync_status = classify_sync_status(variant, Some(matched));
        plan.push(ProjectRemovalTarget {
            skill_id: matched.id.clone(),
            skill: matched.name.clone(),
            agent: group.key.clone(),
            shared_by: group.shared_by.clone(),
            relative_path: variant.relative_path.clone(),
            path: variant.path.clone(),
            safe: removal_is_safe(variant, Some(matched), &sync_status),
            sync_status,
        });
    }
    Ok(plan)
}

/// The refusal for removals that could lose content. `None` when all are safe.
pub fn project_removal_conflicts(plan: &[ProjectRemovalTarget]) -> Option<AppError> {
    let conflicts: Vec<TargetConflictDetail> = plan
        .iter()
        .filter(|target| !target.safe)
        .map(|target| TargetConflictDetail {
            path: target.path.clone(),
            reason: unsafe_removal_reason(&target.sync_status),
        })
        .collect();
    if conflicts.is_empty() {
        return None;
    }
    Some(AppError::target_conflict(
        format!(
            "Refusing to remove {} project skill copy(ies) that may hold content not in the library",
            conflicts.len()
        ),
        conflicts,
    ))
}

#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProjectImportAction {
    Create,
    Unchanged,
    Overwrite,
}

#[derive(Serialize, Clone, Debug)]
pub struct ProjectImportResult {
    pub action: ProjectImportAction,
    pub skill_id: Option<String>,
    pub name: String,
    pub central_path: Option<String>,
    pub agent: String,
    pub relative_path: String,
    pub path: String,
}

/// Find the project copy an import reads and decide what it would do to the
/// library. Refuses when more than one copy of the skill in the project holds
/// content the library lacks: there is then no copy that is safe to push, the
/// rule pushSkillToCenterAndAlign (ProjectDetail.tsx) enforces in the GUI.
fn resolve_project_import(
    store: &SkillStore,
    project_id: &str,
    skill_relative_path: &str,
    agent: &str,
) -> Result<(ProjectImportResult, project_scanner::ProjectSkillInfo), AppError> {
    ensure_safe_skill_relative_path(skill_relative_path)?;
    let project = get_project_record(store, project_id)?;
    ensure_workspace_path_exists(&project)?;
    let group_key = map_to_group_key(store, &project, agent.to_string());

    let configs = agent_skill_configs(store);
    let variants = read_workspace_skills(&project, &configs);
    let skill = variants
        .iter()
        .find(|s| s.relative_path == skill_relative_path && s.agent == group_key)
        .cloned()
        .ok_or_else(|| AppError::not_found("Skill not found in workspace"))?;
    let all_managed = store.get_all_skills().map_err(AppError::db)?;

    let key = skill.relative_path.to_lowercase();
    let unsynced: Vec<&project_scanner::ProjectSkillInfo> = variants
        .iter()
        .filter(|v| v.relative_path.to_lowercase() == key)
        .filter(|v| classify_sync_status(v, find_best_center_match(v, &all_managed)) != "in_sync")
        .collect();
    if unsynced.len() > 1 {
        return Err(AppError::target_conflict(
            format!(
                "Refusing to import: {} copies of this skill in the project hold content not in the library, so no single copy is safe to push",
                unsynced.len()
            ),
            unsynced
                .iter()
                .map(|v| TargetConflictDetail {
                    path: v.path.clone(),
                    reason: "another copy of this skill also differs from the library".to_string(),
                })
                .collect(),
        ));
    }

    let matched = find_best_center_match(&skill, &all_managed);
    if matched.is_none() {
        // The same name check install_from_local applies to a new skill, so
        // a dry run refuses a name the import itself would refuse.
        installer::resolve_local_skill_name(Path::new(&skill.path), Some(&skill.name))
            .map_err(|e| AppError::invalid_input(e.to_string()))?;
    }
    let action = match matched {
        None => ProjectImportAction::Create,
        Some(managed) if classify_sync_status(&skill, Some(managed)) == "in_sync" => {
            ProjectImportAction::Unchanged
        }
        Some(_) => ProjectImportAction::Overwrite,
    };
    Ok((
        ProjectImportResult {
            action,
            skill_id: matched.map(|m| m.id.clone()),
            name: matched.map(|m| m.name.clone()).unwrap_or_else(|| skill.name.clone()),
            central_path: matched.map(|m| m.central_path.clone()),
            agent: group_key,
            relative_path: skill.relative_path.clone(),
            path: skill.path.clone(),
        },
        skill,
    ))
}

/// The refusal an import plan meets without `force`: overwriting a library
/// copy whose content differs. Shared so a dry run refuses what the run would.
pub fn project_import_refusal(plan: &ProjectImportResult, force: bool) -> Option<AppError> {
    if plan.action != ProjectImportAction::Overwrite || force {
        return None;
    }
    Some(AppError::target_conflict(
        format!(
            "Refusing to overwrite the library copy of \"{}\": its content differs from the project copy",
            plan.name
        ),
        vec![TargetConflictDetail {
            path: plan.central_path.clone().unwrap_or_default(),
            reason: "library copy differs from the project copy".to_string(),
        }],
    ))
}

/// What importing a project skill would do, without writing anything.
pub fn plan_project_import(
    store: &SkillStore,
    project_id: &str,
    skill_relative_path: &str,
    agent: &str,
) -> Result<ProjectImportResult, AppError> {
    resolve_project_import(store, project_id, skill_relative_path, agent).map(|(plan, _)| plan)
}

#[cfg(test)]
mod tests {
    use super::{
        classify_sync_status, ensure_distinct_linked_workspace_roots, find_best_center_match,
        project_to_dto, remove_workspace_skill_target, set_project_skill_enabled_state,
    };
    use crate::core::content_hash;
    use crate::core::error::ErrorKind;
    use crate::core::project_scanner::{AgentSkillConfig, ProjectSkillInfo};
    use crate::core::skill_store::{ProjectRecord, SkillRecord, SkillStore};
    use std::fs;
    use tempfile::tempdir;

    /// Several agents share `.agents/skills` in a project, and their row carries
    /// the first one's key. That agent being off must not take the directory
    /// away from Warp; only all of them being off does. Which agent comes first
    /// changes as adapters are added (#605 put Antigravity ahead of Cline), so
    /// the test reads it instead of naming it.
    #[test]
    fn a_shared_project_dir_stays_usable_while_another_agent_reads_it() {
        let tmp = tempdir().unwrap();
        let store = SkillStore::new(&tmp.path().join("skills.db")).unwrap();
        // A path override counts as installed, whatever is on this machine.
        let warp_path = tmp.path().join("warp-skills").to_string_lossy().to_string();
        store
            .set_setting(
                "custom_tool_paths",
                &serde_json::json!({ "warp": warp_path }).to_string(),
            )
            .unwrap();
        let record = ProjectRecord {
            id: "p".to_string(),
            name: "p".to_string(),
            path: tmp.path().to_string_lossy().to_string(),
            workspace_type: "project".to_string(),
            linked_agent_key: None,
            linked_agent_name: None,
            disabled_path: None,
            sort_order: 0,
            created_at: 0,
            updated_at: 0,
        };
        let shared_row = |store: &SkillStore| {
            super::project_agent_targets_for_record(store, &record)
                .into_iter()
                .find(|target| target.display_name.contains("Warp"))
                .expect("a row for the shared .agents/skills directory")
        };

        let disable = |store: &SkillStore, keys: &[String]| {
            store
                .set_setting("disabled_tools", &serde_json::to_string(keys).unwrap())
                .unwrap();
        };

        let key = shared_row(&store).key;
        assert_ne!(key, "warp", "the row must be keyed under another agent");
        disable(&store, &[key.clone()]);
        let row = shared_row(&store);
        assert_eq!(row.key, key);
        assert!(row.installed, "Warp is installed");
        assert!(row.enabled, "Warp still reads the directory");

        let sharing: Vec<String> = crate::core::tool_adapters::all_tool_adapters(&store)
            .into_iter()
            .filter(|adapter| adapter.project_relative_skills_dir() == ".agents/skills")
            .map(|adapter| adapter.key)
            .collect();
        disable(&store, &sharing);
        assert!(!shared_row(&store).enabled, "nobody left to read it");
    }

    fn sample_managed_skill(
        central_path: String,
        content_hash: Option<String>,
        updated_at: i64,
    ) -> SkillRecord {
        SkillRecord {
            id: "skill-1".to_string(),
            name: "Example Skill".to_string(),
            description: None,
            source_type: "local".to_string(),
            source_ref: None,
            source_ref_resolved: None,
            source_subpath: None,
            source_branch: None,
            source_revision: None,
            remote_revision: None,
            central_path,
            content_hash,
            enabled: true,
            created_at: 0,
            updated_at,
            status: "ok".to_string(),
            update_status: "local_only".to_string(),
            last_checked_at: None,
            last_check_error: None,
        }
    }

    /// Build a library skill with the given identity fields, so a test can
    /// assert the order the layers resolve in.
    fn managed_skill_with_identity(
        id: &str,
        name: &str,
        central_path: String,
        content_hash: Option<String>,
    ) -> SkillRecord {
        SkillRecord {
            id: id.to_string(),
            name: name.to_string(),
            description: None,
            source_type: "skillssh".to_string(),
            source_ref: None,
            source_ref_resolved: None,
            source_subpath: None,
            source_branch: None,
            source_revision: None,
            remote_revision: None,
            central_path,
            content_hash,
            enabled: true,
            created_at: 0,
            updated_at: 0,
            status: "ok".to_string(),
            update_status: "unknown".to_string(),
            last_checked_at: None,
            last_check_error: None,
        }
    }

    fn sample_project_skill(
        path: String,
        content_hash: Option<String>,
        last_modified_at: Option<i64>,
    ) -> ProjectSkillInfo {
        ProjectSkillInfo {
            name: "Example Skill".to_string(),
            dir_name: "example-skill".to_string(),
            relative_path: "example-skill".to_string(),
            description: None,
            path,
            files: vec!["SKILL.md".to_string()],
            enabled: true,
            agent: "claude_code".to_string(),
            agent_display_name: "Claude Code".to_string(),
            tags: Vec::new(),
            in_center: true,
            sync_status: "project_only".to_string(),
            center_skill_id: Some("skill-1".to_string()),
            deployment_id: None,
            exact_sync_state: None,
            can_convert_to_symlink: false,
            cannot_convert_reason: None,
            last_modified_at,
            content_hash,
        }
    }

    /// Build a project skill with the given directory name and agent, to
    /// stand in for one per-agent copy.
    fn project_skill_with_dir(
        dir_name: &str,
        path: String,
        content_hash: Option<String>,
        agent: &str,
    ) -> ProjectSkillInfo {
        ProjectSkillInfo {
            name: dir_name.to_string(),
            dir_name: dir_name.to_string(),
            relative_path: dir_name.to_string(),
            description: None,
            path,
            files: vec!["SKILL.md".to_string()],
            enabled: true,
            agent: agent.to_string(),
            agent_display_name: agent.to_string(),
            tags: Vec::new(),
            in_center: false,
            sync_status: "project_only".to_string(),
            center_skill_id: None,
            deployment_id: None,
            exact_sync_state: None,
            can_convert_to_symlink: false,
            cannot_convert_reason: None,
            last_modified_at: Some(1_000),
            content_hash,
        }
    }

    /// Directory identity must win over a content hash several skills share.
    #[test]
    fn find_best_center_match_prefers_directory_identity_over_shared_hash() {
        let shared_hash = Some("same-content-hash".to_string());
        let project = project_skill_with_dir(
            "adapt",
            "/tmp/project/.claude/skills/adapt".to_string(),
            shared_hash.clone(),
            "claude_code",
        );
        let all_managed = vec![
            managed_skill_with_identity(
                "adapt-id",
                "adapt",
                "/tmp/center/adapt".to_string(),
                shared_hash.clone(),
            ),
            managed_skill_with_identity(
                "polish-id",
                "polish",
                "/tmp/center/polish".to_string(),
                shared_hash,
            ),
        ];

        let matched = find_best_center_match(&project, &all_managed).unwrap();

        assert_eq!(matched.id, "adapt-id");
    }

    /// The central directory name must win over a frontmatter name that repeats.
    #[test]
    fn find_best_center_match_uses_central_directory_before_frontmatter_name() {
        let project = project_skill_with_dir(
            "adapt",
            "/tmp/project/.claude/skills/adapt".to_string(),
            None,
            "claude_code",
        );
        let all_managed = vec![
            managed_skill_with_identity(
                "adapt-id",
                "impeccable",
                "/tmp/center/adapt".to_string(),
                None,
            ),
            managed_skill_with_identity(
                "layout-id",
                "impeccable",
                "/tmp/center/layout".to_string(),
                None,
            ),
        ];

        let matched = find_best_center_match(&project, &all_managed).unwrap();

        assert_eq!(matched.id, "adapt-id");
    }

    /// A unique content hash outranks a directory name owned by a different
    /// skill. A library holding both "Code Review" and "code-review" exports
    /// the first under the slug `code-review`, which is the second one's
    /// library directory — matching on the directory binds the copy to the
    /// wrong row, and that row is also where an import writes back.
    #[test]
    fn find_best_center_match_prefers_a_unique_hash_over_another_skills_directory() {
        let exported_hash = Some("code-review-content".to_string());
        let project = project_skill_with_dir(
            "code-review",
            "/tmp/project/.claude/skills/code-review".to_string(),
            exported_hash.clone(),
            "claude_code",
        );
        let all_managed = vec![
            managed_skill_with_identity(
                "spaced-id",
                "Code Review",
                "/tmp/center/Code Review".to_string(),
                exported_hash,
            ),
            managed_skill_with_identity(
                "slug-id",
                "code-review",
                "/tmp/center/code-review".to_string(),
                Some("unrelated-content".to_string()),
            ),
        ];

        let matched = find_best_center_match(&project, &all_managed).unwrap();

        assert_eq!(matched.id, "spaced-id");
    }

    /// The sidebar project count dedupes by logical skill rather than adding
    /// up per-agent copies.
    #[test]
    fn project_to_dto_counts_logical_skills_not_agent_copies() {
        let tmp = tempdir().unwrap();
        let project_path = tmp.path().join("project");
        let claude_skill = project_path.join(".claude/skills/shared-skill");
        let codex_skill = project_path.join(".codex/skills/shared-skill");
        fs::create_dir_all(&claude_skill).unwrap();
        fs::create_dir_all(&codex_skill).unwrap();
        fs::write(claude_skill.join("SKILL.md"), "# Shared\n").unwrap();
        fs::write(codex_skill.join("SKILL.md"), "# Shared\n").unwrap();

        let record = ProjectRecord {
            id: "project-1".to_string(),
            name: "Project".to_string(),
            path: project_path.to_string_lossy().to_string(),
            workspace_type: "project".to_string(),
            linked_agent_key: None,
            linked_agent_name: None,
            disabled_path: None,
            sort_order: 0,
            created_at: 0,
            updated_at: 0,
        };
        let configs = vec![
            AgentSkillConfig {
                key: "claude_code".to_string(),
                display_name: "Claude Code".to_string(),
                relative_skills_dir: ".claude/skills".to_string(),
            },
            AgentSkillConfig {
                key: "codex".to_string(),
                display_name: "Codex".to_string(),
                relative_skills_dir: ".codex/skills".to_string(),
            },
        ];

        let dto = project_to_dto(&record, &[], &configs);

        assert_eq!(dto.skill_count, 1);
        assert_eq!(dto.sync_health.project_only, 1);
    }

    #[test]
    fn classify_sync_status_uses_live_center_hash_when_db_hash_is_stale() {
        let center_dir = tempdir().unwrap();
        fs::write(center_dir.path().join("SKILL.md"), "# Example\n").unwrap();
        let live_hash = content_hash::hash_directory(center_dir.path()).unwrap();

        let managed = sample_managed_skill(
            center_dir.path().to_string_lossy().to_string(),
            Some("stale-db-hash".to_string()),
            1_000,
        );
        let project = sample_project_skill(
            center_dir.path().to_string_lossy().to_string(),
            Some(live_hash),
            Some(5_000),
        );

        assert_eq!(classify_sync_status(&project, Some(&managed)), "in_sync");
    }

    /// Newest content mtime of a directory, the same figure the project side
    /// is built from, so both sides of the comparison use one ruler.
    fn center_mtime_ms(dir: &std::path::Path) -> i64 {
        content_hash::latest_modified_ms(&content_hash::list_content_files(dir)).unwrap()
    }

    /// `updated_at` is a database column, not a filesystem mtime. With the
    /// project copy genuinely newer on disk, a much later `updated_at` must not
    /// flip the answer to "center_newer" — that reading invited a pull and
    /// overwrote the edit the user had just made (#328).
    #[test]
    fn classify_sync_status_ignores_the_db_column_when_the_project_is_newer_on_disk() {
        let center_dir = tempdir().unwrap();
        fs::write(center_dir.path().join("SKILL.md"), "# Center\n").unwrap();
        let center_mtime = center_mtime_ms(center_dir.path());

        let project_dir = tempdir().unwrap();
        fs::write(project_dir.path().join("SKILL.md"), "# Project changed\n").unwrap();
        let project_hash = content_hash::hash_directory(project_dir.path()).unwrap();

        let managed = sample_managed_skill(
            center_dir.path().to_string_lossy().to_string(),
            Some("stale-db-hash".to_string()),
            center_mtime + 60_000,
        );
        let project = sample_project_skill(
            project_dir.path().to_string_lossy().to_string(),
            Some(project_hash),
            Some(center_mtime + 5_000),
        );

        assert_eq!(
            classify_sync_status(&project, Some(&managed)),
            "project_newer"
        );
    }

    /// The other direction, and the reason the fix is not simply "always say
    /// project_newer": a center that really is ahead still reports so, with an
    /// `updated_at` old enough that only the real mtime can produce it.
    #[test]
    fn classify_sync_status_reports_a_center_that_is_newer_on_disk() {
        let center_dir = tempdir().unwrap();
        fs::write(center_dir.path().join("SKILL.md"), "# Center\n").unwrap();
        let center_mtime = center_mtime_ms(center_dir.path());

        let project_dir = tempdir().unwrap();
        fs::write(project_dir.path().join("SKILL.md"), "# Project older\n").unwrap();
        let project_hash = content_hash::hash_directory(project_dir.path()).unwrap();

        let managed = sample_managed_skill(
            center_dir.path().to_string_lossy().to_string(),
            Some("stale-db-hash".to_string()),
            0,
        );
        let project = sample_project_skill(
            project_dir.path().to_string_lossy().to_string(),
            Some(project_hash),
            Some(center_mtime - 5_000),
        );

        assert_eq!(
            classify_sync_status(&project, Some(&managed)),
            "center_newer"
        );
    }

    #[test]
    fn linked_workspace_roots_reject_same_directory() {
        let tmp = tempdir().unwrap();
        let root = tmp.path().join("skills");
        fs::create_dir_all(&root).unwrap();

        let err = ensure_distinct_linked_workspace_roots(&root, &root).unwrap_err();
        assert!(
            err.to_string().contains("must not overlap"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn linked_workspace_roots_reject_nested_directory() {
        let tmp = tempdir().unwrap();
        let root = tmp.path().join("skills");
        let nested = root.join("disabled");
        fs::create_dir_all(&nested).unwrap();

        let err = ensure_distinct_linked_workspace_roots(&root, &nested).unwrap_err();
        assert!(
            err.to_string().contains("must not overlap"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn linked_workspace_roots_allow_distinct_directories() {
        let tmp = tempdir().unwrap();
        let root = tmp.path().join("skills");
        let disabled = tmp.path().join("skills-disabled");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&disabled).unwrap();

        ensure_distinct_linked_workspace_roots(&root, &disabled).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn remove_workspace_skill_target_removes_symlink_without_touching_target() {
        let tmp = tempdir().unwrap();
        let real = tmp.path().join("real-skill");
        let link = tmp.path().join("linked-skill");
        fs::create_dir_all(&real).unwrap();
        fs::write(real.join("SKILL.md"), "# hello").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();

        remove_workspace_skill_target(&link).unwrap();

        assert!(!link.exists());
        assert!(real.exists());
        assert!(real.join("SKILL.md").exists());
    }

    #[cfg(windows)]
    #[test]
    fn remove_workspace_skill_target_removes_directory_symlink_without_touching_target() {
        let tmp = tempdir().unwrap();
        let real = tmp.path().join("real-skill");
        let link = tmp.path().join("linked-skill");
        fs::create_dir_all(&real).unwrap();
        fs::write(real.join("SKILL.md"), "# hello").unwrap();
        std::os::windows::fs::symlink_dir(&real, &link).unwrap();

        remove_workspace_skill_target(&link).unwrap();

        assert!(!link.exists());
        assert!(real.exists());
        assert!(real.join("SKILL.md").exists());
    }

    #[cfg(unix)]
    #[test]
    fn set_project_skill_enabled_state_disabling_cleans_duplicate_symlink_without_touching_target()
    {
        use std::os::unix::fs::symlink;

        let tmp = tempdir().unwrap();
        let central_skill = tmp.path().join("central").join("understand-diff");
        let skills_root = tmp.path().join("skills");
        let disabled_root = tmp.path().join("skills-disabled");
        let relative_path = "understand-diff";

        fs::create_dir_all(&central_skill).unwrap();
        fs::write(
            central_skill.join("SKILL.md"),
            "---\nname: understand-diff\n---\n",
        )
        .unwrap();
        fs::create_dir_all(&skills_root).unwrap();
        fs::create_dir_all(&disabled_root).unwrap();

        symlink(&central_skill, skills_root.join(relative_path)).unwrap();
        symlink(&central_skill, disabled_root.join(relative_path)).unwrap();

        set_project_skill_enabled_state(&skills_root, &disabled_root, relative_path, false)
            .unwrap();

        assert!(!skills_root.join(relative_path).exists());
        assert!(disabled_root.join(relative_path).exists());
        assert!(central_skill.exists());
        assert!(central_skill.join("SKILL.md").is_file());
    }

    #[cfg(unix)]
    #[test]
    fn set_project_skill_enabled_state_enabling_cleans_duplicate_symlink_without_touching_target() {
        use std::os::unix::fs::symlink;

        let tmp = tempdir().unwrap();
        let central_skill = tmp.path().join("central").join("understand-diff");
        let skills_root = tmp.path().join("skills");
        let disabled_root = tmp.path().join("skills-disabled");
        let relative_path = "understand-diff";

        fs::create_dir_all(&central_skill).unwrap();
        fs::write(
            central_skill.join("SKILL.md"),
            "---\nname: understand-diff\n---\n",
        )
        .unwrap();
        fs::create_dir_all(&skills_root).unwrap();
        fs::create_dir_all(&disabled_root).unwrap();

        symlink(&central_skill, skills_root.join(relative_path)).unwrap();
        symlink(&central_skill, disabled_root.join(relative_path)).unwrap();

        set_project_skill_enabled_state(&skills_root, &disabled_root, relative_path, true).unwrap();

        assert!(skills_root.join(relative_path).exists());
        assert!(!disabled_root.join(relative_path).exists());
        assert!(central_skill.exists());
        assert!(central_skill.join("SKILL.md").is_file());
    }

    #[test]
    fn set_project_skill_enabled_state_enabling_removes_emptied_disabled_dir() {
        let tmp = tempdir().unwrap();
        let skills_root = tmp.path().join("skills");
        let disabled_root = tmp.path().join("skills-disabled");
        let relative_path = "my-skill";

        let real_disabled = disabled_root.join(relative_path);
        fs::create_dir_all(&skills_root).unwrap();
        fs::create_dir_all(&real_disabled).unwrap();
        fs::write(real_disabled.join("SKILL.md"), "---\nname: my-skill\n---\n").unwrap();

        set_project_skill_enabled_state(&skills_root, &disabled_root, relative_path, true).unwrap();

        assert!(skills_root.join(relative_path).join("SKILL.md").is_file());
        assert!(!disabled_root.exists());
    }

    #[test]
    fn set_project_skill_enabled_state_enabling_keeps_disabled_dir_when_other_skills_remain() {
        let tmp = tempdir().unwrap();
        let skills_root = tmp.path().join("skills");
        let disabled_root = tmp.path().join("skills-disabled");
        let relative_path = "skill-a";

        let real_disabled_a = disabled_root.join(relative_path);
        let real_disabled_b = disabled_root.join("skill-b");
        fs::create_dir_all(&skills_root).unwrap();
        fs::create_dir_all(&real_disabled_a).unwrap();
        fs::create_dir_all(&real_disabled_b).unwrap();
        fs::write(
            real_disabled_a.join("SKILL.md"),
            "---\nname: skill-a\n---\n",
        )
        .unwrap();
        fs::write(
            real_disabled_b.join("SKILL.md"),
            "---\nname: skill-b\n---\n",
        )
        .unwrap();

        set_project_skill_enabled_state(&skills_root, &disabled_root, relative_path, true).unwrap();

        assert!(skills_root.join(relative_path).join("SKILL.md").is_file());
        assert!(disabled_root.is_dir());
        assert!(real_disabled_b.join("SKILL.md").is_file());
    }

    #[test]
    fn set_project_skill_enabled_state_enabling_removes_empty_nested_disabled_dirs() {
        let tmp = tempdir().unwrap();
        let skills_root = tmp.path().join("skills");
        let disabled_root = tmp.path().join("skills-disabled");
        let relative_path = "category/sub/skill-a";

        let real_disabled = disabled_root.join(relative_path);
        fs::create_dir_all(&skills_root).unwrap();
        fs::create_dir_all(&real_disabled).unwrap();
        fs::write(real_disabled.join("SKILL.md"), "---\nname: skill-a\n---\n").unwrap();

        set_project_skill_enabled_state(&skills_root, &disabled_root, relative_path, true).unwrap();

        assert!(skills_root.join(relative_path).join("SKILL.md").is_file());
        assert!(!disabled_root.exists());
    }

    #[test]
    fn set_project_skill_enabled_state_rejects_real_dir_duplicate_on_enable() {
        let tmp = tempdir().unwrap();
        let skills_root = tmp.path().join("skills");
        let disabled_root = tmp.path().join("skills-disabled");
        let relative_path = "my-skill";

        let real_enabled = skills_root.join(relative_path);
        let real_disabled = disabled_root.join(relative_path);
        fs::create_dir_all(&real_enabled).unwrap();
        fs::write(real_enabled.join("SKILL.md"), "---\nname: my-skill\n---\n").unwrap();
        fs::create_dir_all(&real_disabled).unwrap();
        fs::write(real_disabled.join("SKILL.md"), "---\nname: my-skill\n---\n").unwrap();

        let err =
            set_project_skill_enabled_state(&skills_root, &disabled_root, relative_path, true)
                .unwrap_err();
        assert_eq!(err.kind, ErrorKind::InvalidInput);
        // Both real dirs must still exist
        assert!(real_enabled.join("SKILL.md").exists());
        assert!(real_disabled.join("SKILL.md").exists());
    }

    #[test]
    fn set_project_skill_enabled_state_rejects_real_dir_duplicate_on_disable() {
        let tmp = tempdir().unwrap();
        let skills_root = tmp.path().join("skills");
        let disabled_root = tmp.path().join("skills-disabled");
        let relative_path = "my-skill";

        let real_enabled = skills_root.join(relative_path);
        let real_disabled = disabled_root.join(relative_path);
        fs::create_dir_all(&real_enabled).unwrap();
        fs::write(real_enabled.join("SKILL.md"), "---\nname: my-skill\n---\n").unwrap();
        fs::create_dir_all(&real_disabled).unwrap();
        fs::write(real_disabled.join("SKILL.md"), "---\nname: my-skill\n---\n").unwrap();

        let err =
            set_project_skill_enabled_state(&skills_root, &disabled_root, relative_path, false)
                .unwrap_err();
        assert_eq!(err.kind, ErrorKind::InvalidInput);
        assert!(real_enabled.join("SKILL.md").exists());
        assert!(real_disabled.join("SKILL.md").exists());
    }
}

#[cfg(test)]
mod add_project_tests {
    use super::add_project_internal;
    use crate::core::skill_store::SkillStore;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn add_project_does_not_create_claude_skill_roots_and_stores_the_canonical_path() {
        let tmp = tempdir().unwrap();
        let project_dir = tmp.path().join("repo");
        fs::create_dir(&project_dir).unwrap();
        let store = SkillStore::new(&tmp.path().join("skills.db")).unwrap();

        let dto = add_project_internal(&store, project_dir.to_string_lossy().to_string()).unwrap();

        let canonical = dunce::canonicalize(&project_dir).unwrap();
        assert_eq!(dto.path, canonical.to_string_lossy());
        assert_eq!(dto.name, "repo");
        assert!(
            !project_dir.join(".claude").exists(),
            "F10: add_project must not create empty .claude/skills* folders"
        );
        assert!(!project_dir.join(".claude/skills").exists());
        assert!(!project_dir.join(".claude/skills-disabled").exists());
        assert_eq!(store.get_all_projects().unwrap().len(), 1);
    }

    #[test]
    fn add_project_rejects_a_missing_directory_without_side_effects() {
        let tmp = tempdir().unwrap();
        let store = SkillStore::new(&tmp.path().join("skills.db")).unwrap();
        let missing = tmp.path().join("missing");

        let err = add_project_internal(&store, missing.to_string_lossy().to_string()).unwrap_err();

        assert!(err.to_string().contains("Directory does not exist"));
        assert!(!missing.exists());
        assert!(store.get_all_projects().unwrap().is_empty());
    }

    /// The stored path must not keep Windows' verbatim prefix: `/` in a
    /// project-relative dir like `.agents/skills` is not a separator there.
    /// dunce strips it from drive paths; it keeps UNC shares verbatim, so
    /// those fall back to the caller's own absolute spelling.
    #[test]
    fn stored_project_paths_never_keep_a_verbatim_prefix_dunce_left() {
        use super::stored_project_path as stored;
        use std::path::Path;
        assert_eq!(
            stored(Path::new(r"\\?\UNC\server\share\repo"), Path::new(r"\\server\share\repo")),
            Path::new(r"\\server\share\repo")
        );
        assert_eq!(
            stored(Path::new("/private/tmp/repo"), Path::new("/tmp/repo")),
            Path::new("/private/tmp/repo"),
            "an ordinary canonical path is stored canonical"
        );
    }

    /// dunce's own rules, which only exist on Windows: a drive path loses the
    /// prefix; a name Windows would reinterpret keeps it.
    #[cfg(windows)]
    #[test]
    fn dunce_simplifies_only_what_keeps_its_meaning() {
        use std::path::Path;
        assert_eq!(dunce::simplified(Path::new(r"\\?\C:\Users\me\repo")), Path::new(r"C:\Users\me\repo"));
        assert_eq!(dunce::simplified(Path::new(r"\\?\C:\repo.")), Path::new(r"\\?\C:\repo."));
        assert_eq!(dunce::simplified(Path::new(r"\\?\C:\CON\x")), Path::new(r"\\?\C:\CON\x"));
        assert_eq!(dunce::simplified(Path::new(r"\\?\UNC\server\share\repo")), Path::new(r"\\?\UNC\server\share\repo"));
    }

    /// `/a/b`, `/a/b/` and `/a/x/../b` are one project. The raw-string UNIQUE
    /// column let the spellings through as separate rows.
    #[test]
    fn add_project_rejects_another_spelling_of_a_registered_path() {
        let tmp = tempdir().unwrap();
        let project_dir = tmp.path().join("repo");
        fs::create_dir(&project_dir).unwrap();
        let store = SkillStore::new(&tmp.path().join("skills.db")).unwrap();
        let first = add_project_internal(&store, project_dir.to_string_lossy().to_string()).unwrap();

        for spelling in [
            format!("{}/", project_dir.to_string_lossy()),
            project_dir.join("..").join("repo").to_string_lossy().to_string(),
        ] {
            let err = add_project_internal(&store, spelling.clone()).unwrap_err();
            assert!(err.to_string().contains("already registered"), "{spelling}: {err}");
            assert!(err.to_string().contains(&first.id), "{spelling}: {err}");
        }
        assert_eq!(store.get_all_projects().unwrap().len(), 1);
    }
}

#[cfg(test)]
mod project_plan_tests {
    use super::*;
    use crate::core::{central_repo, content_hash, sync_metadata};
    use std::fs;
    use tempfile::{tempdir, TempDir};

    struct Fixture {
        _guard: std::sync::MutexGuard<'static, ()>,
        _tmp: TempDir,
        store: SkillStore,
        project_id: String,
        repo: PathBuf,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            central_repo::set_test_base_dir_override(None);
            central_repo::set_test_home_dir_override(None);
            central_repo::set_test_config_path_override(None);
        }
    }

    /// A store with one registered project. Path overrides make the named
    /// agents count as installed on any machine.
    fn fixture(installed_agents: &[&str]) -> Fixture {
        let guard = central_repo::test_base_dir_lock();
        let tmp = tempdir().unwrap();
        central_repo::set_test_base_dir_override(Some(tmp.path().join("center")));
        central_repo::set_test_home_dir_override(Some(tmp.path().join("home")));
        central_repo::set_test_config_path_override(Some(tmp.path().join("config.json")));
        let store = SkillStore::new(&tmp.path().join("skills.db")).unwrap();
        let overrides: serde_json::Map<String, serde_json::Value> = installed_agents
            .iter()
            .map(|key| {
                let dir = tmp.path().join("global").join(key);
                (key.to_string(), serde_json::Value::String(dir.to_string_lossy().to_string()))
            })
            .collect();
        store
            .set_setting("custom_tool_paths", &serde_json::Value::Object(overrides).to_string())
            .unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        let project_id = add_project_internal(&store, repo.to_string_lossy().to_string())
            .unwrap()
            .id;
        let repo = dunce::canonicalize(&repo).unwrap();
        Fixture { _guard: guard, _tmp: tmp, store, project_id, repo }
    }

    fn write_skill(dir: &Path, name: &str, body: &str) {
        fs::create_dir_all(dir).unwrap();
        fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: test\n---\n{body}\n"),
        )
        .unwrap();
    }

    /// A library skill in the (test) central skills directory.
    fn library_skill(fx: &Fixture, id: &str, dir: &str, body: &str) -> SkillRecord {
        let central = central_repo::skills_dir().join(dir);
        write_skill(&central, dir, body);
        let hash = content_hash::hash_entries(&content_hash::list_content_files(&central));
        let record = SkillRecord {
            id: id.to_string(),
            name: dir.to_string(),
            description: None,
            source_type: "local".to_string(),
            source_ref: None,
            source_ref_resolved: None,
            source_subpath: None,
            source_branch: None,
            source_revision: None,
            remote_revision: None,
            central_path: central.to_string_lossy().to_string(),
            content_hash: Some(hash),
            enabled: true,
            created_at: 0,
            updated_at: 0,
            status: "ok".to_string(),
            update_status: "local_only".to_string(),
            last_checked_at: None,
            last_check_error: None,
        };
        fx.store.insert_skill(&record).unwrap();
        record
    }

    fn ids(skills: &[&SkillRecord]) -> Vec<String> {
        skills.iter().map(|s| s.id.clone()).collect()
    }

    /// Compared as paths, not strings: on Windows a conflict path mixes `\` with
    /// the `/` of an agent directory such as `.claude/skills`.
    fn conflict_paths(err: &AppError) -> Vec<PathBuf> {
        assert_eq!(err.kind, crate::core::error::ErrorKind::TargetConflict, "{err}");
        err.details
            .as_ref()
            .unwrap()
            .conflicts
            .iter()
            .map(|c| PathBuf::from(&c.path))
            .collect()
    }

    #[test]
    fn deploy_plan_creates_then_recognizes_the_same_skill_without_writing_on_plan() {
        let fx = fixture(&["claude_code"]);
        let demo = library_skill(&fx, "s-demo", "demo", "# Demo");
        let target = fx.repo.join(".claude/skills/demo");

        let plan = plan_project_deploy(&fx.store, &fx.project_id, &ids(&[&demo]), &["claude_code".into()]).unwrap();
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].state, ProjectDeployState::Create);
        assert!(fs::symlink_metadata(&target).is_err(), "planning must not write");

        apply_project_deploy(&fx.store, &plan).unwrap();
        assert!(target.join("SKILL.md").is_file());

        let again = plan_project_deploy(&fx.store, &fx.project_id, &ids(&[&demo]), &["claude_code".into()]).unwrap();
        assert_eq!(again[0].state, ProjectDeployState::AlreadyDeployed);
        assert_eq!(again[0].sync_status.as_deref(), Some("in_sync"));

        // The GUI path keeps refusing anything already there, as before.
        let gui = export_skill_to_project_internal(&fx.store, demo.id.clone(), fx.project_id.clone(), None);
        assert!(gui.unwrap_err().to_string().contains("already exists"));
    }

    /// The directory name is taken, but by another library skill's content:
    /// deploying must not report it as done, and must not touch it.
    #[test]
    fn deploy_refuses_a_same_named_directory_that_belongs_to_another_skill() {
        let fx = fixture(&["claude_code"]);
        let demo = library_skill(&fx, "s-demo", "demo", "# Demo");
        let other = library_skill(&fx, "s-other", "other", "# Other");
        let squatter = fx.repo.join(".claude/skills/demo");
        fs::create_dir_all(squatter.parent().unwrap()).unwrap();
        // Byte-identical to `other`, so its unique hash names `other`.
        fs::create_dir_all(&squatter).unwrap();
        fs::copy(Path::new(&other.central_path).join("SKILL.md"), squatter.join("SKILL.md")).unwrap();
        let before = fs::read_to_string(squatter.join("SKILL.md")).unwrap();

        let plan = plan_project_deploy(&fx.store, &fx.project_id, &ids(&[&demo]), &["claude_code".into()]).unwrap();
        assert_eq!(plan[0].state, ProjectDeployState::Conflict);
        let err = project_deploy_conflicts(&plan).expect("a conflict");
        assert_eq!(conflict_paths(&err), vec![squatter.clone()]);

        // The GUI path refuses as well, and the directory is untouched.
        let gui = export_skill_to_project_internal(&fx.store, demo.id.clone(), fx.project_id.clone(), Some(vec!["claude_code".into()]));
        assert!(gui.unwrap_err().to_string().contains("already exists"));
        assert_eq!(fs::read_to_string(squatter.join("SKILL.md")).unwrap(), before);
    }

    /// Review finding 5: two library skills whose directories share a name
    /// (`a/demo`, `b/demo`) would both land in `<project>/.claude/skills/demo`.
    /// The batch is refused before anything is written.
    #[test]
    fn deploy_refuses_two_skills_that_land_on_the_same_directory() {
        let fx = fixture(&["claude_code"]);
        let mut skills = Vec::new();
        for (id, group, body) in [("s-a", "a", "# A's demo"), ("s-b", "b", "# B's demo")] {
            let central = central_repo::skills_dir().join(group).join("demo");
            write_skill(&central, "demo", body);
            let mut record = library_skill(&fx, &format!("{id}-tmp"), &format!("{group}-tmp"), body);
            fs::remove_dir_all(&record.central_path).unwrap();
            fx.store.delete_skill(&record.id).unwrap();
            record.id = id.to_string();
            record.name = format!("{group}-demo");
            record.central_path = central.to_string_lossy().to_string();
            fx.store.insert_skill(&record).unwrap();
            skills.push(record);
        }

        let err = plan_project_deploy(&fx.store, &fx.project_id, &ids(&[&skills[0], &skills[1]]), &["claude_code".into()])
            .expect_err("two skills on one directory");
        let target = fx.repo.join(".claude/skills/demo");
        assert_eq!(conflict_paths(&err), vec![target.clone()]);
        let reason = &err.details.as_ref().unwrap().conflicts[0].reason;
        assert!(reason.contains("a-demo") && reason.contains("b-demo"), "{reason}");
        assert!(
            reason.contains(&skills[0].central_path) && reason.contains(&skills[1].central_path),
            "names can coincide, so the library directories are named: {reason}"
        );
        assert!(fs::symlink_metadata(&target).is_err());
    }

    #[test]
    fn deploy_refuses_a_directory_that_is_not_a_skill() {
        let fx = fixture(&["claude_code"]);
        let demo = library_skill(&fx, "s-demo", "demo", "# Demo");
        let squatter = fx.repo.join(".claude/skills/demo");
        fs::create_dir_all(&squatter).unwrap();
        fs::write(squatter.join("notes.txt"), "mine").unwrap();

        let plan = plan_project_deploy(&fx.store, &fx.project_id, &ids(&[&demo]), &["claude_code".into()]).unwrap();
        assert_eq!(plan[0].state, ProjectDeployState::Conflict);
        assert!(project_deploy_conflicts(&plan).is_some());
    }

    /// Warp reads `.agents/skills`, whose row is filed under another agent.
    /// Naming Warp must reach that directory, from the CLI and the GUI path.
    #[test]
    fn any_agent_reading_a_shared_directory_can_deploy_into_it() {
        let fx = fixture(&["warp"]);
        let demo = library_skill(&fx, "s-demo", "demo", "# Demo");
        let rep = project_agent_group(&fx.store, &get_project_record(&fx.store, &fx.project_id).unwrap(), "warp").unwrap();
        assert_ne!(rep.key, "warp", "the row must be filed under another agent for this test to mean anything");
        assert!(rep.shared_by.contains(&"warp".to_string()));

        let plan = plan_project_deploy(&fx.store, &fx.project_id, &ids(&[&demo]), &["warp".into()]).unwrap();
        assert_eq!(plan[0].agent, rep.key);
        assert_eq!(PathBuf::from(&plan[0].path), fx.repo.join(".agents/skills/demo"));

        export_skill_to_project_internal(&fx.store, demo.id.clone(), fx.project_id.clone(), Some(vec!["warp".into()])).unwrap();
        assert!(fx.repo.join(".agents/skills/demo/SKILL.md").is_file());
    }

    #[test]
    fn a_missing_project_folder_is_refused_and_not_recreated() {
        let fx = fixture(&["claude_code"]);
        let demo = library_skill(&fx, "s-demo", "demo", "# Demo");
        fs::remove_dir_all(&fx.repo).unwrap();

        let err = plan_project_deploy(&fx.store, &fx.project_id, &ids(&[&demo]), &["claude_code".into()]).unwrap_err();
        assert!(err.to_string().contains("Project path does not exist"), "{err}");
        let gui = export_skill_to_project_internal(&fx.store, demo.id.clone(), fx.project_id.clone(), None);
        assert!(gui.unwrap_err().to_string().contains("Project path does not exist"));
        assert!(!fx.repo.exists(), "the project folder must not be recreated");
        assert!(plan_project_undeploy(&fx.store, &fx.project_id, &ids(&[&demo]), &[]).is_err());
        assert!(plan_project_import(&fx.store, &fx.project_id, "demo", "claude_code").is_err());
    }

    /// A copied deployment the user edited holds content the library lacks.
    #[test]
    fn undeploy_refuses_a_copy_that_is_not_in_sync_unless_forced() {
        let fx = fixture(&["claude_code"]);
        fx.store.set_setting("sync_mode", "copy").unwrap();
        let demo = library_skill(&fx, "s-demo", "demo", "# Demo");
        let plan = plan_project_deploy(&fx.store, &fx.project_id, &ids(&[&demo]), &["claude_code".into()]).unwrap();
        apply_project_deploy(&fx.store, &plan).unwrap();
        let copy = fx.repo.join(".claude/skills/demo");
        fs::write(copy.join("SKILL.md"), "---\nname: demo\n---\n# Edited in the project\n").unwrap();

        let removal = plan_project_undeploy(&fx.store, &fx.project_id, &ids(&[&demo]), &[]).unwrap();
        assert_eq!(removal.len(), 1);
        assert!(!removal[0].safe, "status {}", removal[0].sync_status);
        assert_eq!(conflict_paths(&project_removal_conflicts(&removal).unwrap()), vec![copy.clone()]);

        let err = delete_project_skill_internal(&fx.store, fx.project_id.clone(), "demo".into(), "claude_code".into(), false).unwrap_err();
        assert_eq!(conflict_paths(&err).len(), 1);
        assert!(copy.join("SKILL.md").is_file(), "a refused removal deletes nothing");

        delete_project_skill_internal(&fx.store, fx.project_id.clone(), "demo".into(), "claude_code".into(), true).unwrap();
        assert!(!copy.exists());
    }

    #[test]
    fn undeploy_removes_an_in_sync_copy_and_only_this_skills_copies() {
        let fx = fixture(&["claude_code"]);
        let demo = library_skill(&fx, "s-demo", "demo", "# Demo");
        let other = library_skill(&fx, "s-other", "other", "# Other");
        let plan = plan_project_deploy(&fx.store, &fx.project_id, &ids(&[&demo, &other]), &["claude_code".into()]).unwrap();
        apply_project_deploy(&fx.store, &plan).unwrap();
        // A skill written in the project, matching nothing in the library.
        write_skill(&fx.repo.join(".claude/skills/mine"), "mine", "# Mine");

        let removal = plan_project_undeploy(&fx.store, &fx.project_id, &ids(&[&demo]), &[]).unwrap();
        assert_eq!(removal.len(), 1);
        assert_eq!(removal[0].relative_path, "demo");
        assert!(removal[0].safe);
        assert!(fx.repo.join(".claude/skills/demo").exists(), "planning must not delete");

        delete_project_skill_internal(&fx.store, fx.project_id.clone(), "demo".into(), "claude_code".into(), false).unwrap();
        assert!(!fx.repo.join(".claude/skills/demo").exists());
        assert!(fx.repo.join(".claude/skills/other").exists());
        assert!(fx.repo.join(".claude/skills/mine").exists());
    }

    /// Without force, a project-only skill (nothing in the library holds its
    /// content) cannot be deleted through the shared path.
    #[test]
    fn delete_without_force_refuses_a_project_only_skill() {
        let fx = fixture(&["claude_code"]);
        write_skill(&fx.repo.join(".claude/skills/mine"), "mine", "# Mine");
        let err = delete_project_skill_internal(&fx.store, fx.project_id.clone(), "mine".into(), "claude_code".into(), false).unwrap_err();
        assert_eq!(conflict_paths(&err).len(), 1);
        assert!(fx.repo.join(".claude/skills/mine/SKILL.md").is_file());
    }

    /// A directory the scanner does not recognize as a skill (no SKILL.md)
    /// cannot be judged, so without force it is not deleted either.
    #[test]
    fn delete_without_force_refuses_a_directory_that_is_not_a_skill() {
        let fx = fixture(&["claude_code"]);
        let junk = fx.repo.join(".claude/skills/junk");
        fs::create_dir_all(&junk).unwrap();
        fs::write(junk.join("notes.txt"), "mine").unwrap();
        let err = delete_project_skill_internal(&fx.store, fx.project_id.clone(), "junk".into(), "claude_code".into(), false).unwrap_err();
        assert_eq!(conflict_paths(&err).len(), 1);
        assert!(junk.join("notes.txt").is_file());
    }

    /// The enabled slot holds the user's unrelated files; the disabled slot
    /// holds an in-sync copy. Whatever passes the check must be what is
    /// removed: the unrelated files are never touched without force.
    #[test]
    fn a_removal_deletes_exactly_the_copy_it_checked() {
        let fx = fixture(&["claude_code"]);
        let demo = library_skill(&fx, "s-demo", "demo", "# Demo");
        let disabled = fx.repo.join(".claude/skills-disabled/demo");
        fs::create_dir_all(&disabled).unwrap();
        fs::copy(Path::new(&demo.central_path).join("SKILL.md"), disabled.join("SKILL.md")).unwrap();
        let junk = fx.repo.join(".claude/skills/demo");
        fs::create_dir_all(&junk).unwrap();
        fs::write(junk.join("notes.txt"), "mine").unwrap();

        // By relative path: the slot that would be deleted is the junk one,
        // which is not a recognizable skill, so it is refused.
        let err = delete_project_skill_internal(&fx.store, fx.project_id.clone(), "demo".into(), "claude_code".into(), false).unwrap_err();
        assert_eq!(conflict_paths(&err), vec![junk.clone()]);
        assert!(junk.join("notes.txt").is_file());
    }

    /// Same layout, removing through the plan: the planned copy is the
    /// disabled one, and only it goes.
    #[test]
    fn a_planned_removal_deletes_exactly_the_planned_copy() {
        let fx = fixture(&["claude_code"]);
        let demo = library_skill(&fx, "s-demo", "demo", "# Demo");
        let disabled = fx.repo.join(".claude/skills-disabled/demo");
        fs::create_dir_all(&disabled).unwrap();
        fs::copy(Path::new(&demo.central_path).join("SKILL.md"), disabled.join("SKILL.md")).unwrap();
        let junk = fx.repo.join(".claude/skills/demo");
        fs::create_dir_all(&junk).unwrap();
        fs::write(junk.join("notes.txt"), "mine").unwrap();

        let plan = plan_project_undeploy(&fx.store, &fx.project_id, &ids(&[&demo]), &[]).unwrap();
        assert_eq!(plan.len(), 1);
        assert_eq!(PathBuf::from(&plan[0].path), disabled);
        remove_planned_project_copy(&fx.store, &fx.project_id, &plan[0], false).unwrap();
        assert!(!disabled.exists());
        assert!(junk.join("notes.txt").is_file());
    }

    /// A link the user made to somewhere else is their configuration, even
    /// when its target's content happens to equal the library's. Only a link
    /// that resolves to the matched library skill's own directory is ours.
    #[cfg(unix)]
    #[test]
    fn undeploy_refuses_a_symlink_that_does_not_point_at_the_library_copy() {
        let fx = fixture(&["claude_code"]);
        let demo = library_skill(&fx, "s-demo", "demo", "# Demo");
        let skills = fx.repo.join(".claude/skills");
        fs::create_dir_all(&skills).unwrap();
        let link = skills.join("demo");

        for (label, body) in [("different", "# Someone else's demo"), ("identical", "# Demo")] {
            let elsewhere = fx._tmp.path().join(format!("elsewhere-{label}/demo"));
            write_skill(&elsewhere, "demo", body);
            if label == "identical" {
                fs::copy(Path::new(&demo.central_path).join("SKILL.md"), elsewhere.join("SKILL.md")).unwrap();
            }
            let _ = fs::remove_file(&link);
            std::os::unix::fs::symlink(&elsewhere, &link).unwrap();

            let plan = plan_project_undeploy(&fx.store, &fx.project_id, &ids(&[&demo]), &[]).unwrap();
            assert_eq!(plan.len(), 1, "{label}");
            assert!(!plan[0].safe, "{label}: status {}", plan[0].sync_status);
            assert!(delete_project_skill_internal(&fx.store, fx.project_id.clone(), "demo".into(), "claude_code".into(), false).is_err(), "{label}");
            assert!(fs::symlink_metadata(&link).is_ok(), "{label}: the link stays");
        }

        // Our own deployment (a link to the library copy) is still removable.
        fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&demo.central_path, &link).unwrap();
        let plan = plan_project_undeploy(&fx.store, &fx.project_id, &ids(&[&demo]), &[]).unwrap();
        assert!(plan[0].safe);
        delete_project_skill_internal(&fx.store, fx.project_id.clone(), "demo".into(), "claude_code".into(), false).unwrap();
        assert!(fs::symlink_metadata(&link).is_err());
        assert!(Path::new(&demo.central_path).join("SKILL.md").is_file(), "the library copy survives");
    }

    /// Equal hashes do not prove a copy holds nothing of its own: the hash
    /// skips `.gitignore`, `.git` and links (#593). Anything in the copy that
    /// the library copy lacks makes the removal unsafe.
    #[cfg(unix)]
    #[test]
    fn undeploy_refuses_an_in_sync_copy_holding_entries_the_library_lacks() {
        let fx = fixture(&["claude_code"]);
        fx.store.set_setting("sync_mode", "copy").unwrap();
        let demo = library_skill(&fx, "s-demo", "demo", "# Demo");
        let copy = fx.repo.join(".claude/skills/demo");
        let extras: [(&str, fn(&Path)); 3] = [
            (".gitignore", |copy| fs::write(copy.join(".gitignore"), "secrets/\n").unwrap()),
            (".git", |copy| {
                fs::create_dir_all(copy.join(".git")).unwrap();
                fs::write(copy.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
            }),
            ("link", |copy| std::os::unix::fs::symlink("/tmp", copy.join("link")).unwrap()),
        ];

        for (label, add_extra) in extras {
            let _ = fs::remove_dir_all(&copy);
            let plan = plan_project_deploy(&fx.store, &fx.project_id, &ids(&[&demo]), &["claude_code".into()]).unwrap();
            apply_project_deploy(&fx.store, &plan).unwrap();
            add_extra(&copy);

            let removal = plan_project_undeploy(&fx.store, &fx.project_id, &ids(&[&demo]), &[]).unwrap();
            assert_eq!(removal[0].sync_status, "in_sync", "{label}: the hash cannot see it");
            assert!(!removal[0].safe, "{label}: must not be safe");
            assert!(delete_project_skill_internal(&fx.store, fx.project_id.clone(), "demo".into(), "claude_code".into(), false).is_err(), "{label}");
            assert!(copy.exists(), "{label}: kept");
        }

        // A plain copy with nothing extra is still removable.
        fs::remove_dir_all(&copy).unwrap();
        let plan = plan_project_deploy(&fx.store, &fx.project_id, &ids(&[&demo]), &["claude_code".into()]).unwrap();
        apply_project_deploy(&fx.store, &plan).unwrap();
        assert!(plan_project_undeploy(&fx.store, &fx.project_id, &ids(&[&demo]), &[]).unwrap()[0].safe);
    }

    /// Review finding 4: whether an import may overwrite is decided under the
    /// repo lock. Here another writer installs a differing "mine" while the
    /// import waits for the lock; without --force it must be refused, not
    /// overwritten on the strength of a plan made before the lock.
    #[test]
    fn import_decides_whether_it_overwrites_under_the_lock() {
        let fx = fixture(&["claude_code"]);
        write_skill(&fx.repo.join(".claude/skills/mine"), "mine", "# Project version");
        let held = RepoLock::acquire_foreground("test holds the lock").unwrap();

        let result = std::thread::scope(|scope| {
            let import = scope.spawn(|| {
                import_project_skill_to_center_internal(&fx.store, fx.project_id.clone(), "mine".into(), "claude_code".into(), false)
            });
            // Long enough for the import to plan and block on the lock.
            std::thread::sleep(std::time::Duration::from_millis(500));
            library_skill(&fx, "s-mine", "mine", "# Someone else's version");
            drop(held);
            import.join().unwrap()
        });

        let err = result.expect_err("an overwrite without --force must be refused");
        assert_eq!(conflict_paths(&err).len(), 1);
        let library = central_repo::skills_dir().join("mine/SKILL.md");
        assert!(fs::read_to_string(library).unwrap().contains("Someone else's version"));
    }

    /// Review finding 7: a dry run must fail where the run certainly will.
    /// A library skill whose own directory is gone cannot be deployed.
    #[test]
    fn deploy_plan_refuses_a_library_skill_whose_directory_is_missing() {
        let fx = fixture(&["claude_code"]);
        let demo = library_skill(&fx, "s-demo", "demo", "# Demo");
        fs::remove_dir_all(&demo.central_path).unwrap();

        let err = plan_project_deploy(&fx.store, &fx.project_id, &ids(&[&demo]), &["claude_code".into()])
            .expect_err("the run would fail, so the plan must");
        assert!(err.to_string().contains(&demo.central_path), "{err}");
        assert!(fs::symlink_metadata(fx.repo.join(".claude/skills/demo")).is_err());
    }

    /// A skill name the installer rejects (`...` is empty once trailing dots
    /// go) fails the import plan as it fails the import.
    #[test]
    fn import_plan_refuses_a_name_the_installer_rejects() {
        let fx = fixture(&["claude_code"]);
        write_skill(&fx.repo.join(".claude/skills/dots"), "...", "# Dots");

        let real = import_project_skill_to_center_internal(&fx.store, fx.project_id.clone(), "dots".into(), "claude_code".into(), false);
        assert!(real.is_err(), "the installer rejects the name");
        let err = plan_project_import(&fx.store, &fx.project_id, "dots", "claude_code")
            .expect_err("the plan must refuse what the run refuses");
        assert!(err.to_string().contains("Invalid skill name"), "{err}");
        assert!(fx.store.get_all_skills().unwrap().is_empty());
    }

    /// Updating a library skill from a project replaces its directory, so a
    /// record that points outside the library is refused and that folder kept
    /// (#422).
    #[test]
    fn import_over_a_record_outside_the_library_is_refused() {
        let fx = fixture(&["claude_code"]);
        let outside = central_repo::skills_dir().join("../outside");
        write_skill(&outside, "demo", "# Old");
        fs::write(outside.join("keep.txt"), "mine").unwrap();
        let hash = content_hash::hash_entries(&content_hash::list_content_files(&outside));
        fx.store
            .insert_skill(&SkillRecord {
                id: "s-demo".to_string(),
                name: "demo".to_string(),
                description: None,
                source_type: "local".to_string(),
                source_ref: None,
                source_ref_resolved: None,
                source_subpath: None,
                source_branch: None,
                source_revision: None,
                remote_revision: None,
                central_path: outside.to_string_lossy().to_string(),
                content_hash: Some(hash),
                enabled: true,
                created_at: 0,
                updated_at: 0,
                status: "ok".to_string(),
                update_status: "local_only".to_string(),
                last_checked_at: None,
                last_check_error: None,
            })
            .unwrap();
        write_skill(&fx.repo.join(".claude/skills/demo"), "demo", "# New");

        let result = import_project_skill_to_center_internal(
            &fx.store,
            fx.project_id.clone(),
            "demo".into(),
            "claude_code".into(),
            true,
        );
        let err = result.unwrap_err();
        assert!(err.message.contains("outside the library"), "{err}");
        assert_eq!(fs::read_to_string(outside.join("keep.txt")).unwrap(), "mine");
    }

    #[test]
    fn import_creates_a_library_skill_with_metadata_and_audit() {
        let fx = fixture(&["claude_code"]);
        write_skill(&fx.repo.join(".claude/skills/mine"), "mine", "# Mine");
        assert!(!sync_metadata::has_complete_skill_snapshot());

        let plan = plan_project_import(&fx.store, &fx.project_id, "mine", "claude_code").unwrap();
        assert_eq!(plan.action, ProjectImportAction::Create);
        assert!(fx.store.get_all_skills().unwrap().is_empty(), "planning must not write the library");

        let done = import_project_skill_to_center_internal(&fx.store, fx.project_id.clone(), "mine".into(), "claude_code".into(), false).unwrap();
        assert_eq!(done.action, ProjectImportAction::Create);
        let skills = fx.store.get_all_skills().unwrap();
        assert_eq!(skills.len(), 1);
        assert_eq!(Some(skills[0].id.clone()), done.skill_id);
        assert!(Path::new(&skills[0].central_path).join("SKILL.md").is_file());
        assert!(fx.store.list_audit(None).unwrap().iter().any(|e| e.action == "import"));
        assert!(sync_metadata::has_complete_skill_snapshot(), "sync metadata must be written");

        let again = plan_project_import(&fx.store, &fx.project_id, "mine", "claude_code").unwrap();
        assert_eq!(again.action, ProjectImportAction::Unchanged);
    }

    #[test]
    fn import_needs_force_to_overwrite_a_differing_library_copy() {
        let fx = fixture(&["claude_code"]);
        fx.store.set_setting("sync_mode", "copy").unwrap();
        let demo = library_skill(&fx, "s-demo", "demo", "# Demo");
        let plan = plan_project_deploy(&fx.store, &fx.project_id, &ids(&[&demo]), &["claude_code".into()]).unwrap();
        apply_project_deploy(&fx.store, &plan).unwrap();
        fs::write(fx.repo.join(".claude/skills/demo/SKILL.md"), "---\nname: demo\n---\n# Better\n").unwrap();
        let library_file = Path::new(&demo.central_path).join("SKILL.md");
        let before = fs::read_to_string(&library_file).unwrap();

        assert_eq!(plan_project_import(&fx.store, &fx.project_id, "demo", "claude_code").unwrap().action, ProjectImportAction::Overwrite);
        let err = import_project_skill_to_center_internal(&fx.store, fx.project_id.clone(), "demo".into(), "claude_code".into(), false).unwrap_err();
        assert_eq!(conflict_paths(&err), vec![PathBuf::from(&demo.central_path)]);
        assert_eq!(fs::read_to_string(&library_file).unwrap(), before, "refused import must not write");

        let done = import_project_skill_to_center_internal(&fx.store, fx.project_id.clone(), "demo".into(), "claude_code".into(), true).unwrap();
        assert_eq!(done.action, ProjectImportAction::Overwrite);
        assert!(fs::read_to_string(&library_file).unwrap().contains("# Better"));
    }

    /// Two agents' copies both differ from the library: pushing either would
    /// make the other look stale and invite overwriting it.
    #[test]
    fn import_refuses_when_several_copies_differ_even_with_force() {
        let fx = fixture(&["claude_code", "cursor"]);
        write_skill(&fx.repo.join(".claude/skills/mine"), "mine", "# Claude edit");
        write_skill(&fx.repo.join(".cursor/skills/mine"), "mine", "# Cursor edit");

        for force in [false, true] {
            let err = import_project_skill_to_center_internal(&fx.store, fx.project_id.clone(), "mine".into(), "claude_code".into(), force).unwrap_err();
            assert_eq!(conflict_paths(&err).len(), 2, "force={force}");
        }
        assert!(plan_project_import(&fx.store, &fx.project_id, "mine", "cursor").is_err());
        assert!(fx.store.get_all_skills().unwrap().is_empty());
    }

    /// #653: a project directory Antigravity reads gets copies, whichever
    /// agent's row deploys into it and in whatever order the adapters come;
    /// not when Antigravity is unusable or the directory is someone else's.
    #[test]
    fn project_dir_read_by_antigravity_needs_a_usable_antigravity() {
        use crate::core::tool_adapters::default_tool_adapters;
        let adapters = default_tool_adapters();
        let sharer = adapters
            .iter()
            .find(|a| a.key != "antigravity" && a.project_relative_skills_dir() == ".agents/skills")
            .expect("another agent shares .agents/skills")
            .key
            .clone();
        let all = |_: &crate::core::tool_adapters::ToolAdapter| true;
        assert!(super::project_dir_read_by_antigravity(&sharer, &adapters, all));
        assert!(super::project_dir_read_by_antigravity("antigravity", &adapters, all));
        let mut reversed = default_tool_adapters();
        reversed.reverse();
        assert!(super::project_dir_read_by_antigravity(&sharer, &reversed, all));

        let not_antigravity = |a: &crate::core::tool_adapters::ToolAdapter| a.key != "antigravity";
        assert!(!super::project_dir_read_by_antigravity(&sharer, &adapters, not_antigravity));
        assert!(!super::project_dir_read_by_antigravity("claude_code", &adapters, all));
    }

    /// #653: a project directory an installed, enabled Antigravity reads gets
    /// a copy on every platform, even when another sharing agent's row deploys
    /// it, and updating it from the library keeps it a copy.
    #[test]
    fn a_project_directory_antigravity_reads_gets_copies() {
        let fx = fixture(&["antigravity", "gitlab_duo"]);
        let demo = library_skill(&fx, "s-demo", "demo", "# Demo");
        let plan = plan_project_deploy(&fx.store, &fx.project_id, &ids(&[&demo]), &["gitlab_duo".into()]).unwrap();
        apply_project_deploy(&fx.store, &plan).unwrap();
        let target = fx.repo.join(".agents/skills/demo");
        assert!(!fs::symlink_metadata(&target).unwrap().file_type().is_symlink(), "a copy, not a link");
        assert!(target.join("SKILL.md").is_file());

        let an_hour_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        fs::File::options()
            .write(true)
            .open(target.join("SKILL.md"))
            .unwrap()
            .set_modified(an_hour_ago)
            .unwrap();
        let central = central_repo::skills_dir().join("demo/SKILL.md");
        let v2 = format!("{}\nv2\n", fs::read_to_string(&central).unwrap());
        fs::write(&central, &v2).unwrap();
        update_project_skill_from_center_internal(&fx.store, &fx.project_id, "demo", &plan[0].agent).unwrap();
        assert!(!fs::symlink_metadata(&target).unwrap().file_type().is_symlink(), "still a copy");
        assert_eq!(fs::read_to_string(target.join("SKILL.md")).unwrap(), v2);
    }

    /// With Antigravity disabled the shared directory follows the setting.
    #[cfg(unix)]
    #[test]
    fn a_project_directory_without_a_usable_antigravity_keeps_links() {
        let fx = fixture(&["antigravity", "gitlab_duo"]);
        fx.store.set_setting("disabled_tools", r#"["antigravity"]"#).unwrap();
        let demo = library_skill(&fx, "s-demo", "demo", "# Demo");
        let plan = plan_project_deploy(&fx.store, &fx.project_id, &ids(&[&demo]), &["gitlab_duo".into()]).unwrap();
        apply_project_deploy(&fx.store, &plan).unwrap();
        let target = fx.repo.join(".agents/skills/demo");
        assert!(fs::symlink_metadata(&target).unwrap().file_type().is_symlink());
    }

    /// sm-1pg.2: a link a project got before Antigravity read its directory
    /// stays a link once it does, on every platform. Nothing converts project
    /// deployments; the Sync Mode description tells the user to deploy again.
    #[test]
    fn an_existing_project_link_stays_once_antigravity_reads_the_directory() {
        let fx = fixture(&["antigravity", "gitlab_duo"]);
        fx.store.set_setting("disabled_tools", r#"["antigravity"]"#).unwrap();
        let demo = library_skill(&fx, "s-demo", "demo", "# Demo");
        let plan = plan_project_deploy(&fx.store, &fx.project_id, &ids(&[&demo]), &["gitlab_duo".into()]).unwrap();
        apply_project_deploy(&fx.store, &plan).unwrap();
        let target = fx.repo.join(".agents/skills/demo");
        let is_link = || fs::symlink_metadata(&target).unwrap().file_type().is_symlink();
        assert!(is_link(), "a link while Antigravity is disabled");

        fx.store.set_setting("disabled_tools", "[]").unwrap();
        let conversion = crate::core::scenario_service::convert_targets_to_sync_mode(&fx.store).unwrap();
        assert!(conversion.converted.is_empty());
        assert!(conversion.error.is_none());
        assert!(is_link(), "existing project links are not converted");
    }

    #[test]
    fn project_deploy_reconciles_unified_deployments_and_appears_on_managed_skill_dto() {
        let fx = fixture(&["claude_code"]);
        let demo = library_skill(&fx, "s-demo", "demo", "# Demo");

        // F10: registering a project creates zero .claude/skills* directories.
        assert!(!fx.repo.join(".claude").exists());

        // Deploying lazily creates `.claude/skills` and reconciles into v10 tables.
        let plan = plan_project_deploy(
            &fx.store,
            &fx.project_id,
            &ids(&[&demo]),
            &["claude_code".into()],
        )
        .unwrap();
        apply_project_deploy(&fx.store, &plan).unwrap();

        assert!(fx.repo.join(".claude/skills/demo/SKILL.md").is_file());
        assert!(!fx.repo.join(".claude/skills-disabled").exists());

        let targets = fx
            .store
            .list_deployment_targets_for_project(&fx.project_id)
            .unwrap();
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].kind, TargetKind::ProjectDir);
        assert_eq!(targets[0].instance_key.as_deref(), Some(".claude/skills"));

        let dto = crate::commands::skills::managed_skill_by_id(&fx.store, &demo.id).unwrap();
        assert_eq!(dto.deployments.len(), 1);
        assert_eq!(dto.deployments[0].target_kind, "project_dir");
        assert_eq!(dto.deployments[0].project_id.as_deref(), Some(fx.project_id.as_str()));
        assert_eq!(dto.deployments[0].project_name.as_deref(), Some("repo"));
        assert!(dto.deployments[0].enabled);

        // Disabling lazily creates `.claude/skills-disabled` and flips enabled = false in DB.
        toggle_project_skill_internal(&fx.store, &fx.project_id, "demo", "claude_code", false)
            .unwrap();
        assert!(fx.repo.join(".claude/skills-disabled/demo/SKILL.md").is_file());
        let disabled_dto =
            crate::commands::skills::managed_skill_by_id(&fx.store, &demo.id).unwrap();
        assert_eq!(disabled_dto.deployments.len(), 1);
        assert!(!disabled_dto.deployments[0].enabled);

        // Unmatched project-local skill lands in target_entries as agent_authored.
        write_skill(&fx.repo.join(".claude/skills/authored-here"), "authored-here", "# local");
        let _ = get_project_detail_internal(&fx.store, &fx.project_id).unwrap();
        let entries = fx.store.list_target_entries(Some(&targets[0].id)).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].relative_path, "authored-here");
        assert_eq!(entries[0].ownership_class, OwnershipClass::AgentAuthored);
        assert_eq!(entries[0].user_disposition, UserDisposition::Inbox);

        // Removing the project cascades out deployment_targets and deployments without touching disk.
        remove_project_internal(&fx.store, fx.project_id.clone()).unwrap();
        let after_remove =
            crate::commands::skills::managed_skill_by_id(&fx.store, &demo.id).unwrap();
        assert!(after_remove.deployments.is_empty());
        assert!(fx.repo.join(".claude/skills-disabled/demo/SKILL.md").is_file());
    }

    #[test]
    fn project_detail_and_deploy_plan_surface_overlaps_and_name_collisions() {
        let fx = fixture(&["claude_code"]);
        let handoff = library_skill(&fx, "s-handoff", "handoff", "# Handoff");

        // Deploy handoff globally for claude_code (present on disk as an active global copy).
        let global_path = fx._tmp.path().join("global/claude_code/handoff");
        write_skill(&global_path, "handoff", "# Handoff");
        fx.store
            .insert_target(&crate::core::skill_store::SkillTargetRecord {
                id: "t-global-handoff".to_string(),
                skill_id: handoff.id.clone(),
                tool: "claude_code".to_string(),
                target_path: global_path.to_string_lossy().to_string(),
                mode: "symlink".to_string(),
                status: "ok".to_string(),
                synced_at: Some(10),
                last_error: None,
                source_hash: handoff.content_hash.clone(),
            })
            .unwrap();

        // Also place a colliding project-only skill declaring the same frontmatter `name: handoff`.
        write_skill(&fx.repo.join(".claude/skills/handoff-2"), "handoff", "# Second handoff");

        // Planning deploy of `handoff` warns about both global overlap and frontmatter collision.
        let plan = plan_project_deploy(
            &fx.store,
            &fx.project_id,
            &ids(&[&handoff]),
            &["claude_code".into()],
        )
        .unwrap();
        assert_eq!(plan.len(), 1);
        assert!(
            plan[0].warnings.iter().any(|w| w.contains("Global + project overlap")),
            "expected overlap warning, got {:?}",
            plan[0].warnings
        );
        assert!(
            plan[0].warnings.iter().any(|w| w.contains("Frontmatter name collision")),
            "expected collision warning, got {:?}",
            plan[0].warnings
        );

        // Apply deploy and verify get_project_detail_internal reports both diagnostics cleanly.
        apply_project_deploy(&fx.store, &plan).unwrap();
        let detail = get_project_detail_internal(&fx.store, &fx.project_id).unwrap();
        assert!(
            detail.overlaps.iter().any(|o| o.agent_key == "claude_code" && o.frontmatter_name == "handoff"),
            "expected overlap in detail, got {:?}",
            detail.overlaps
        );
        assert_eq!(detail.name_collisions.len(), 1);
        assert_eq!(detail.name_collisions[0].frontmatter_name, "handoff");
        assert_eq!(detail.name_collisions[0].entries.len(), 2);
    }

    #[test]
    fn get_managed_skills_batches_global_and_project_copy_deployments() {
        let fx = fixture(&["antigravity", "claude_code"]);
        let ux = library_skill(&fx, "s-ux", "lingotorte-ux", "# UX");

        // Global claude_code deployment + copy-mode project deployment in .agents/skills (Antigravity).
        let global_path = fx._tmp.path().join("global/claude_code/lingotorte-ux");
        fx.store
            .insert_target(&crate::core::skill_store::SkillTargetRecord {
                id: "t-global-ux".to_string(),
                skill_id: ux.id.clone(),
                tool: "claude_code".to_string(),
                target_path: global_path.to_string_lossy().to_string(),
                mode: "symlink".to_string(),
                status: "ok".to_string(),
                synced_at: Some(50),
                last_error: None,
                source_hash: ux.content_hash.clone(),
            })
            .unwrap();

        let plan = plan_project_deploy(
            &fx.store,
            &fx.project_id,
            &ids(&[&ux]),
            &["antigravity".into()],
        )
        .unwrap();
        apply_project_deploy(&fx.store, &plan).unwrap();

        let managed = crate::commands::skills::get_managed_skills_internal(&fx.store).unwrap();
        assert_eq!(managed.len(), 1);
        let dto = &managed[0];
        // Backward-compatible global `targets` stays intact.
        assert_eq!(dto.targets.len(), 1);
        assert_eq!(dto.targets[0].tool, "claude_code");
        // Unified `deployments` includes both global_agent and project_dir (copy mode).
        assert_eq!(dto.deployments.len(), 2);
        assert!(dto
            .deployments
            .iter()
            .any(|d| d.target_kind == "global_agent" && d.agent_key == "claude_code"));
        assert!(dto.deployments.iter().any(|d| {
            d.target_kind == "project_dir"
                && d.instance_key.as_deref() == Some(".agents/skills")
                && d.mode == "copy"
                && d.project_id.as_deref() == Some(fx.project_id.as_str())
        }));
    }

    fn create_test_dir_link(target: &Path, link: &Path) {
        if let Some(parent) = link.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        #[cfg(windows)]
        junction::create(target, link).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).unwrap();
    }

    #[test]
    fn r1_agy5_center_skill_index_resolves_symlinks_copies_and_reconcile_in_single_pass() {
        let fx = fixture(&["claude_code"]);
        let s_link = library_skill(&fx, "s-link", "linked-one", "# Linked");
        let s_copy = library_skill(&fx, "s-copy", "copied-one", "# Copied");

        // Symlink/junction + copy inside the same project.
        let link_dest = fx.repo.join(".claude/skills/linked-one");
        create_test_dir_link(Path::new(&s_link.central_path), &link_dest);
        write_skill(&fx.repo.join(".claude/skills/copied-one"), "copied-one", "# Copied");

        let detail = get_project_detail_internal(&fx.store, &fx.project_id).unwrap();
        assert_eq!(detail.skills.len(), 2);
        let linked_dto = detail.skills.iter().find(|s| s.dir_name == "linked-one").unwrap();
        let copied_dto = detail.skills.iter().find(|s| s.dir_name == "copied-one").unwrap();
        assert_eq!(linked_dto.center_skill_id.as_deref(), Some(s_link.id.as_str()));
        assert_eq!(copied_dto.center_skill_id.as_deref(), Some(s_copy.id.as_str()));
        assert_eq!(detail.project.sync_health.in_sync, 2);

        let all_deps = fx.store.list_all_skill_deployment_projections().unwrap();
        assert_eq!(all_deps.len(), 2);
    }

    #[test]
    fn r1_agy7_codex11_forgotten_external_owned_survives_rescan_and_enabled_beats_disabled() {
        let fx = fixture(&["claude_code"]);
        let forgotten_skill = library_skill(&fx, "s-forget", "forget-me", "# Forget");
        let dual_skill = library_skill(&fx, "s-dual", "dual-copy", "# Dual");

        // Deploy `forget-me` in copy mode and reconcile.
        fx.store.set_setting("sync_mode", "copy").unwrap();
        let plan = plan_project_deploy(
            &fx.store,
            &fx.project_id,
            &ids(&[&forgotten_skill]),
            &["claude_code".into()],
        )
        .unwrap();
        apply_project_deploy(&fx.store, &plan).unwrap();

        let deps = fx.store.list_deployments_for_skill(&forgotten_skill.id).unwrap();
        assert_eq!(deps.len(), 1);
        let target_id = deps[0].target_id.clone();

        // Forget DB-only with external_owned disposition (disk untouched).
        fx.store
            .forget_deployment_db_only(&deps[0].id, true)
            .unwrap()
            .expect("deployment should be forgotten");
        assert!(fx.repo.join(".claude/skills/forget-me/SKILL.md").is_file());

        // Subsequent project reads MUST NOT reclaim it as a deployment.
        let detail = get_project_detail_internal(&fx.store, &fx.project_id).unwrap();
        assert!(fx
            .store
            .list_deployments_for_skill(&forgotten_skill.id)
            .unwrap()
            .is_empty());
        let entries = fx.store.list_target_entries(Some(&target_id)).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].relative_path, "forget-me");
        assert_eq!(entries[0].user_disposition, UserDisposition::ExternalOwned);
        assert_eq!(entries[0].ownership_class, OwnershipClass::ThirdParty);
        let forget_dto = detail.skills.iter().find(|s| s.dir_name == "forget-me").unwrap();
        assert!(forget_dto.center_skill_id.is_none());

        // Repeat via get_projects_internal as well.
        get_projects_internal(&fx.store).unwrap();
        assert!(fx
            .store
            .list_deployments_for_skill(&forgotten_skill.id)
            .unwrap()
            .is_empty());

        // AGY-7: when BOTH enabled and disabled copies exist on disk, enabled=true wins!
        write_skill(&fx.repo.join(".claude/skills/dual-copy"), "dual-copy", "# Dual");
        write_skill(
            &fx.repo.join(".claude/skills-disabled/dual-copy"),
            "dual-copy",
            "# Dual",
        );
        get_project_detail_internal(&fx.store, &fx.project_id).unwrap();
        let dual_deps = fx.store.list_deployments_for_skill(&dual_skill.id).unwrap();
        assert_eq!(dual_deps.len(), 1);
        assert!(
            dual_deps[0].enabled,
            "enabled=true copy must win over disabled shadow"
        );
    }

    #[test]
    fn r1_codex12_edited_copy_preserves_identity_and_foreign_symlink_never_rebinds() {
        let fx = fixture(&["claude_code"]);
        let skill_a = library_skill(&fx, "s-a", "skill-a", "# Content A");
        let skill_b = library_skill(&fx, "s-b", "skill-b", "# Content B");

        // 1. Deploy skill_a in copy mode and record original deployment metadata.
        fx.store.set_setting("sync_mode", "copy").unwrap();
        let plan = plan_project_deploy(
            &fx.store,
            &fx.project_id,
            &ids(&[&skill_a]),
            &["claude_code".into()],
        )
        .unwrap();
        apply_project_deploy(&fx.store, &plan).unwrap();

        let before = fx.store.list_deployments_for_skill(&skill_a.id).unwrap();
        assert_eq!(before.len(), 1);
        let mut pinned = before[0].clone();
        pinned.synced_at = Some(123_456);
        pinned.source_hash = Some("original-hash-a".to_string());
        pinned.deployed_tree_oid = Some("oid-a".to_string());
        fx.store.upsert_deployment(&pinned).unwrap();

        // Overwrite deployed copy of skill_a with the exact bytes of skill_b!
        let copy_dir = fx.repo.join(".claude/skills/skill-a");
        fs::write(
            copy_dir.join("SKILL.md"),
            fs::read_to_string(Path::new(&skill_b.central_path).join("SKILL.md")).unwrap(),
        )
        .unwrap();

        // Rescan must preserve skill_a identity and original sync metadata.
        get_project_detail_internal(&fx.store, &fx.project_id).unwrap();
        let after_a = fx.store.list_deployments_for_skill(&skill_a.id).unwrap();
        assert_eq!(after_a.len(), 1, "edited copy must stay bound to skill_a");
        assert_eq!(after_a[0].synced_at, Some(123_456));
        assert_eq!(after_a[0].source_hash.as_deref(), Some("original-hash-a"));
        assert_eq!(after_a[0].deployed_tree_oid.as_deref(), Some("oid-a"));
        assert!(
            fx.store.list_deployments_for_skill(&skill_b.id).unwrap().is_empty(),
            "edited copy of A must NEVER be reassigned to B"
        );

        // 2. Newly discovered symlink pointing OUTSIDE central_repo (even with bytes matching skill_b)
        //    must be classified as OwnershipClass::ThirdParty and NEVER matched to skill_b.
        let external_dir = fx._tmp.path().join("third-party/ext-b");
        write_skill(&external_dir, "skill-b", "# Content B");
        let foreign_link = fx.repo.join(".claude/skills/foreign-b");
        create_test_dir_link(&external_dir, &foreign_link);

        get_project_detail_internal(&fx.store, &fx.project_id).unwrap();
        assert!(fx.store.list_deployments_for_skill(&skill_b.id).unwrap().is_empty());
        let target_id = target_registry::project_dir_target_id(&fx.project_id, ".claude/skills");
        let entries = fx.store.list_target_entries(Some(&target_id)).unwrap();
        let foreign_entry = entries
            .iter()
            .find(|e| e.relative_path == "foreign-b")
            .expect("foreign symlink should be recorded in target_entries");
        assert_eq!(foreign_entry.ownership_class, OwnershipClass::ThirdParty);
        assert!(foreign_entry.matched_skill_id.is_none());

        // 3. Tracked symlink repointed to an external dir becomes `status = 'foreign_replaced'`.
        let bound_link = fx.repo.join(".claude/skills/bound-a");
        create_test_dir_link(Path::new(&skill_a.central_path), &bound_link);
        get_project_detail_internal(&fx.store, &fx.project_id).unwrap();
        let bound_dep = fx
            .store
            .list_deployments_for_target(&target_id)
            .unwrap()
            .into_iter()
            .find(|d| d.relative_path == "bound-a")
            .expect("bound symlink deployment should exist");
        assert_eq!(bound_dep.skill_id, skill_a.id);
        assert_eq!(bound_dep.status, "ok");

        // Repoint bound-a to external_dir.
        sync_engine::remove_target(&bound_link).unwrap();
        create_test_dir_link(&external_dir, &bound_link);
        get_project_detail_internal(&fx.store, &fx.project_id).unwrap();
        let replaced_dep = fx
            .store
            .list_deployments_for_target(&target_id)
            .unwrap()
            .into_iter()
            .find(|d| d.relative_path == "bound-a")
            .expect("foreign-replaced deployment must be retained");
        assert_eq!(replaced_dep.skill_id, skill_a.id);
        assert_eq!(replaced_dep.status, "foreign_replaced");
    }

    #[test]
    fn r1_codex13_offline_root_and_dangling_symlink_preserve_durable_deployments() {
        let fx = fixture(&["claude_code"]);
        let skill_copy = library_skill(&fx, "s-copy", "copy-skill", "# Copy");
        let skill_link = library_skill(&fx, "s-link", "link-skill", "# Link");

        // Deploy one copy and one symlink/junction.
        write_skill(&fx.repo.join(".claude/skills/copy-skill"), "copy-skill", "# Copy");
        let link_path = fx.repo.join(".claude/skills/link-skill");
        create_test_dir_link(Path::new(&skill_link.central_path), &link_path);
        get_project_detail_internal(&fx.store, &fx.project_id).unwrap();

        let target_id = target_registry::project_dir_target_id(&fx.project_id, ".claude/skills");
        assert_eq!(fx.store.list_deployments_for_target(&target_id).unwrap().len(), 2);

        // 1. Move project root temporarily offline -> listing projects must NOT prune targets or deployments.
        let offline_path = fx._tmp.path().join("repo-offline");
        fs::rename(&fx.repo, &offline_path).unwrap();
        let projects = get_projects_internal(&fx.store).unwrap();
        assert_eq!(projects.len(), 1);
        assert_eq!(
            fx.store.list_deployment_targets_for_project(&fx.project_id).unwrap().len(),
            1,
            "offline project target must not be pruned"
        );
        assert_eq!(
            fx.store.list_deployments_for_target(&target_id).unwrap().len(),
            2,
            "offline project deployments must not be pruned"
        );

        // Bring project back online.
        fs::rename(&offline_path, &fx.repo).unwrap();

        // 2. Break `link-skill`'s target while retaining the link itself -> must mark `status = 'missing'`, not delete!
        fs::remove_dir_all(&skill_link.central_path).unwrap();
        get_project_detail_internal(&fx.store, &fx.project_id).unwrap();

        let deps = fx.store.list_deployments_for_target(&target_id).unwrap();
        assert_eq!(deps.len(), 2, "dangling link deployment must be retained as missing");
        let dangling_dep = deps.iter().find(|d| d.skill_id == skill_link.id).unwrap();
        assert_eq!(dangling_dep.status, "missing");
        let healthy_dep = deps.iter().find(|d| d.skill_id == skill_copy.id).unwrap();
        assert_eq!(healthy_dep.status, "ok");
    }

    #[test]
    fn r1_codex19_plan_project_deploy_warns_on_batch_frontmatter_collision() {
        let fx = fixture(&["claude_code"]);
        // Two distinct library skills with different dir names (`handoff`, `handoff-2`)
        // that both declare `name: handoff` in their SKILL.md frontmatter.
        let dir_1 = fx._tmp.path().join("center/handoff");
        let dir_2 = fx._tmp.path().join("center/handoff-2");
        write_skill(&dir_1, "handoff", "# First");
        write_skill(&dir_2, "handoff", "# Second");
        let s1 = make_library_record("s-h1", "handoff", &dir_1);
        let s2 = make_library_record("s-h2", "handoff-2", &dir_2);
        fx.store.insert_skill(&s1).unwrap();
        fx.store.insert_skill(&s2).unwrap();

        let plan = plan_project_deploy(
            &fx.store,
            &fx.project_id,
            &ids(&[&s1, &s2]),
            &["claude_code".into()],
        )
        .unwrap();
        assert_eq!(plan.len(), 2);
        assert!(
            plan[0]
                .warnings
                .iter()
                .any(|w| w.contains("Frontmatter name collision") && w.contains("handoff-2")),
            "expected batch collision warning on plan[0], got {:?}",
            plan[0].warnings
        );
        assert!(
            plan[1]
                .warnings
                .iter()
                .any(|w| w.contains("Frontmatter name collision") && w.contains("handoff")),
            "expected batch collision warning on plan[1], got {:?}",
            plan[1].warnings
        );
    }

    #[test]
    fn r2_m4_older_empty_scan_preserves_newer_committed_deployment() {
        let fx = fixture(&["claude_code"]);
        let skill_dir = fx._tmp.path().join("center/fresh-skill");
        write_skill(&skill_dir, "fresh-skill", "# Fresh");
        let skill = make_library_record("s-fresh", "fresh-skill", &skill_dir);
        fx.store.insert_skill(&skill).unwrap();

        let record = fx.store.get_project_by_id(&fx.project_id).unwrap().unwrap();
        let configs = agent_skill_configs(&fx.store);
        let all_managed = fx.store.get_all_skills_strict().unwrap();
        let index = CenterSkillIndex::new(&all_managed);

        // 1. Capture an older empty scan BEFORE the copy exists on disk.
        let mut older_empty_scan = scan_workspace_with_report(&record, &configs);
        assert!(older_empty_scan.root_accessible);
        assert!(older_empty_scan.skills.is_empty());

        // 2. Add the real project copy and commit a newer reconciliation via detail read.
        write_skill(
            &fx.repo.join(".claude/skills/fresh-skill"),
            "fresh-skill",
            "# Fresh",
        );
        get_project_detail_internal(&fx.store, &fx.project_id).unwrap();
        assert_eq!(
            fx.store.list_deployments_for_skill(&skill.id).unwrap().len(),
            1,
            "newer detail read must register the project deployment"
        );

        // 3. Publishing the earlier empty scan must NOT prune the newer committed deployment!
        reconcile_project_deployments_from_scan(
            &fx.store,
            &record,
            &mut older_empty_scan,
            &index,
            &configs,
        )
        .unwrap();

        let remaining = fx.store.list_deployments_for_skill(&skill.id).unwrap();
        assert_eq!(
            remaining.len(),
            1,
            "older empty scan must preserve the newer committed deployment"
        );
        assert_eq!(remaining[0].relative_path, "fresh-skill");
    }

    #[test]
    fn r2_signoff_m4_fresh_process_after_high_prior_generation_reconciles_and_populates_center_ids() {
        let fx = fixture(&["claude_code"]);
        let skill_dir = fx._tmp.path().join("center/restart-skill");
        write_skill(&skill_dir, "restart-skill", "# Restart");
        let skill = make_library_record("s-restart", "restart-skill", &skill_dir);
        fx.store.insert_skill(&skill).unwrap();

        // Process 1 runs 10 detail reads, leaving durable epoch = 10 and proc gen = 11.
        for _ in 0..10 {
            get_project_detail_internal(&fx.store, &fx.project_id).unwrap();
        }
        fx.store
            .set_setting(
                &project_reconcile_proc_key(&fx.project_id),
                "prior-process-boot-id:11",
            )
            .unwrap();
        fx.store
            .set_setting(&legacy_project_reconcile_gen_key(&fx.project_id), "11")
            .unwrap();

        // Add a matching skill on disk after Process 1 exited.
        write_skill(
            &fx.repo.join(".claude/skills/restart-skill"),
            "restart-skill",
            "# Restart",
        );

        // Re-open the same on-disk SQLite DB and simulate Process 2 with a fresh
        // `process_boot_id` and `observed_gen = 1` (much lower than Process 1's 11).
        let reopened = SkillStore::new(&fx._tmp.path().join("skills.db")).unwrap();
        let record = reopened.get_project_by_id(&fx.project_id).unwrap().unwrap();
        let configs = agent_skill_configs(&reopened);
        let all_managed = reopened.get_all_skills_strict().unwrap();
        let index = CenterSkillIndex::new(&all_managed);

        let mut fresh_proc_scan = scan_workspace_with_report(&record, &configs);
        fresh_proc_scan.process_boot_id = "fresh-process-boot-id".to_string();
        fresh_proc_scan.observed_gen = 1;
        fresh_proc_scan.pre_scan_db_epoch =
            Some(read_project_reconcile_epoch(&reopened, &record.id));

        reconcile_project_deployments_from_scan(
            &reopened,
            &record,
            &mut fresh_proc_scan,
            &index,
            &configs,
        )
        .unwrap();

        assert_eq!(fresh_proc_scan.skills.len(), 1);
        assert!(
            fresh_proc_scan.skills[0].in_center,
            "fresh process scan must populate in_center = true"
        );
        assert_eq!(
            fresh_proc_scan.skills[0].center_skill_id.as_deref(),
            Some("s-restart")
        );
        let deps = reopened.list_deployments_for_skill("s-restart").unwrap();
        assert_eq!(
            deps.len(),
            1,
            "fresh process with low observed_gen must reconcile and persist deployment"
        );

        // Also verify a concurrent cross-process commit (`pre_scan_db_epoch < current_db_epoch`)
        // skips pruning the committed row while still populating `in_center` on the scan.
        let mut raced_scan = scan_workspace_with_report(&record, &configs);
        raced_scan.process_boot_id = "third-process-boot-id".to_string();
        raced_scan.observed_gen = 1;
        raced_scan.pre_scan_db_epoch = Some(0); // older than current_db_epoch
        raced_scan.skills.clear();
        reconcile_project_deployments_from_scan(
            &reopened,
            &record,
            &mut raced_scan,
            &index,
            &configs,
        )
        .unwrap();
        assert_eq!(
            reopened.list_deployments_for_skill("s-restart").unwrap().len(),
            1,
            "concurrent cross-process stale scan must not prune newer committed deployment"
        );
    }

    #[test]
    fn r2_m9_initial_discovery_retries_when_project_agent_dir_was_incomplete() {
        let fx = fixture(&["claude_code"]);
        let skill_dir = fx._tmp.path().join("center/retry-skill");
        write_skill(&skill_dir, "retry-skill", "# Retry");
        let skill = make_library_record("s-retry", "retry-skill", &skill_dir);
        fx.store.insert_skill(&skill).unwrap();

        // Clear the initial reconciliation flag to simulate a fresh v9 -> v10 upgrade.
        fx.store
            .in_write_transaction(|conn| {
                conn.execute(
                    "DELETE FROM settings WHERE key = ?1",
                    rusqlite::params![PROJECTS_V10_RECONCILED_KEY],
                )?;
                Ok(())
            })
            .unwrap();

        // Make `.claude/skills` temporarily incomplete (a regular file instead of a directory)
        // while the project root itself remains accessible.
        fs::create_dir_all(fx.repo.join(".claude")).unwrap();
        let claude_skills = fx.repo.join(".claude/skills");
        fs::write(&claude_skills, "not a directory").unwrap();

        ensure_projects_reconciled_if_needed(&fx.store);
        assert!(
            fx.store.list_deployments_for_skill(&skill.id).unwrap().is_empty(),
            "incomplete directory yields no deployments yet"
        );
        assert_ne!(
            fx.store
                .get_setting(PROJECTS_V10_RECONCILED_KEY)
                .unwrap()
                .as_deref(),
            Some("1"),
            "projects_v10_reconciled must remain pending when any scanned agent dir was incomplete"
        );

        // Once `.claude/skills` becomes readable and contains the skill, the next
        // unified read retries discovery and registers the deployment + sets the marker!
        fs::remove_file(&claude_skills).unwrap();
        write_skill(&claude_skills.join("retry-skill"), "retry-skill", "# Retry");

        ensure_projects_reconciled_if_needed(&fx.store);
        let deps = fx.store.list_deployments_for_skill(&skill.id).unwrap();
        assert_eq!(
            deps.len(),
            1,
            "second ensure_projects_reconciled_if_needed must discover the now-readable deployment"
        );
        assert_eq!(
            fx.store
                .get_setting(PROJECTS_V10_RECONCILED_KEY)
                .unwrap()
                .as_deref(),
            Some("1"),
            "projects_v10_reconciled must be set once all scanned dirs complete cleanly"
        );
    }

    fn make_library_record(id: &str, name: &str, central_path: &Path) -> SkillRecord {
        SkillRecord {
            id: id.to_string(),
            name: name.to_string(),
            description: None,
            source_type: "local".to_string(),
            source_ref: None,
            source_ref_resolved: None,
            source_subpath: None,
            source_branch: None,
            source_revision: None,
            remote_revision: None,
            central_path: central_path.to_string_lossy().to_string(),
            content_hash: crate::core::content_hash::hash_directory(central_path).ok(),
            enabled: true,
            created_at: 1,
            updated_at: 1,
            status: "ok".to_string(),
            update_status: "local_only".to_string(),
            last_checked_at: None,
            last_check_error: None,
        }
    }

    #[test]
    fn r1b_redirected_project_symlink_retains_foreign_replaced_exact_sync_state() {
        let fx = fixture(&["claude_code"]);
        let skill_dir = central_repo::skills_dir().join("redir-skill");
        write_skill(&skill_dir, "redir-skill", "# library version");
        let skill = make_library_record("s-redir", "redir-skill", &skill_dir);
        fx.store.insert_skill(&skill).unwrap();

        let proj_id = fx.project_id.clone();

        // Deploy in symlink mode to `.claude/skills/redir-skill`.
        fx.store.set_setting("sync_mode", "symlink").unwrap();
        let plan = plan_project_deploy(
            &fx.store,
            &proj_id,
            &[skill.id.clone()],
            &["claude_code".to_string()],
        )
        .unwrap();
        apply_project_deploy(&fx.store, &plan).unwrap();

        let detail_before = get_project_detail_internal(&fx.store, &proj_id).unwrap();
        assert_eq!(detail_before.skills.len(), 1);
        assert_eq!(
            detail_before.skills[0].exact_sync_state.as_deref(),
            Some("linked_in_sync")
        );
        assert_eq!(
            detail_before.skills[0].center_skill_id.as_deref(),
            Some(skill.id.as_str())
        );

        // Redirect the tracked project symlink to a foreign directory outside central library (`CODEX-W2-22`).
        let foreign_dir = fx._tmp.path().join("foreign-override");
        write_skill(&foreign_dir, "redir-skill", "# foreign override");
        let deployed_link = fx.repo.join(".claude/skills/redir-skill");
        sync_engine::remove_target(&deployed_link).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&foreign_dir, &deployed_link).unwrap();
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_dir(&foreign_dir, &deployed_link).is_err() {
                junction::create(&foreign_dir, &deployed_link).unwrap();
            }
        }

        let detail_after = get_project_detail_internal(&fx.store, &proj_id).unwrap();
        assert_eq!(detail_after.skills.len(), 1);
        let item = &detail_after.skills[0];
        assert!(
            item.center_skill_id.is_none(),
            "scanner must still clear center_skill_id for redirected foreign link"
        );
        assert!(!item.in_center);
        assert!(
            item.deployment_id.is_some(),
            "tracked deployment_id must remain attached"
        );
        assert_eq!(
            item.exact_sync_state.as_deref(),
            Some("foreign_replaced"),
            "exact_sync_state must report foreign_replaced using dep.skill_id"
        );
    }

    #[test]
    fn r1b_project_deploy_surfaces_error_and_reconciles_ref_on_db_pin_failure() {
        let fx = fixture(&["claude_code"]);
        let skill_dir = central_repo::skills_dir().join("pin-fail-skill");
        write_skill(&skill_dir, "pin-fail-skill", "# copy deploy");
        let skill = make_library_record("s-pinfail", "pin-fail-skill", &skill_dir);
        fx.store.insert_skill(&skill).unwrap();

        let proj_id = fx.project_id.clone();
        fx.store.set_setting("sync_mode", "copy").unwrap();

        let plan = plan_project_deploy(
            &fx.store,
            &proj_id,
            &[skill.id.clone()],
            &["claude_code".to_string()],
        )
        .unwrap();

        // Inject a failure specifically when `apply_project_deploy` tries to persist
        // `deployed_tree_oid` on the reconciled deployment (`CODEX-W2-5`).
        fx.store
            .in_write_transaction(|conn| {
                conn.execute_batch(
                    "CREATE TRIGGER fail_dep_oid_update
                     BEFORE UPDATE OF deployed_tree_oid ON deployments
                     WHEN NEW.deployed_tree_oid IS NOT NULL
                     BEGIN
                         SELECT RAISE(ABORT, 'injected deployed_tree_oid persist failure');
                     END;",
                )
            })
            .unwrap();

        let err = apply_project_deploy(&fx.store, &plan)
            .expect_err("apply_project_deploy must surface DB pin persistence failure");
        assert!(
            err.message
                .contains("injected deployed_tree_oid persist failure"),
            "unexpected error: {}",
            err.message
        );

        let deps = fx.store.list_deployments_for_skill(&skill.id).unwrap();
        assert_eq!(deps.len(), 1);
        assert!(
            deps[0].deployed_tree_oid.is_none(),
            "deployed_tree_oid must remain NULL after failed persist"
        );
        assert!(
            baseline::pinned_deployment_tree_oid(&deps[0].id)
                .unwrap()
                .is_none(),
            "git deployment ref must be restored/cleared when SQLite persist fails"
        );
    }

    #[test]
    fn review_r2_shared_project_dir_pins_all_readers() {
        // `codex` and `warp` both read `.agents/skills` in project scope (`R2-06`).
        let fx = fixture(&["codex", "warp"]);
        let skill_dir = central_repo::skills_dir().join("shared-proj-skill");
        write_skill(&skill_dir, "shared-proj-skill", "# shared project copy");
        let skill = make_library_record("s-shared-proj", "shared-proj-skill", &skill_dir);
        fx.store.insert_skill(&skill).unwrap();

        let proj_id = fx.project_id.clone();
        fx.store.set_setting("sync_mode", "copy").unwrap();

        let plan = plan_project_deploy(
            &fx.store,
            &proj_id,
            &[skill.id.clone()],
            &["codex".to_string(), "warp".to_string()],
        )
        .unwrap();
        apply_project_deploy(&fx.store, &plan).unwrap();

        let deps = fx.store.list_deployments_for_skill(&skill.id).unwrap();
        assert!(
            deps.len() >= 2,
            "expected at least 2 sharing project reader deployments, got {}",
            deps.len()
        );
        let first_oid = deps[0]
            .deployed_tree_oid
            .as_deref()
            .expect("first sharing deployment must have deployed_tree_oid");
        for dep in &deps {
            assert_eq!(
                dep.deployed_tree_oid.as_deref(),
                Some(first_oid),
                "every sharing project reader deployment ({}) must pin deployed_tree_oid",
                dep.id
            );
            assert_eq!(
                baseline::pinned_deployment_tree_oid(&dep.id)
                    .unwrap()
                    .as_deref(),
                Some(first_oid),
                "every sharing project reader deployment ({}) must have a verified Git ref pin",
                dep.id
            );
        }
    }

    #[test]
    fn signoff_project_deploy_serializes_with_concurrent_sweep() {
        let fx = fixture(&["claude_code"]);
        let skill_dir = central_repo::skills_dir().join("sweep-race-skill");
        write_skill(&skill_dir, "sweep-race-skill", "# project sweep race");
        let skill = make_library_record("s-sweep-race", "sweep-race-skill", &skill_dir);
        fx.store.insert_skill(&skill).unwrap();

        let proj_id = fx.project_id.clone();
        fx.store.set_setting("sync_mode", "copy").unwrap();

        let plan = plan_project_deploy(
            &fx.store,
            &proj_id,
            &[skill.id.clone()],
            &["claude_code".to_string()],
        )
        .unwrap();

        let db_path = fx._tmp.path().join("skills.db");
        let sweep_handle: std::sync::Arc<
            std::sync::Mutex<Option<std::thread::JoinHandle<baseline::DeploymentRefSweepReport>>>,
        > = std::sync::Arc::new(std::sync::Mutex::new(None));
        let sweep_handle_hook = std::sync::Arc::clone(&sweep_handle);

        {
            let _hook = crate::core::target_sync::safety::on_before_db_commit(move || {
                let db_for_thread = db_path.clone();
                let handle = std::thread::spawn(move || {
                    let second_store = SkillStore::new(&db_for_thread).unwrap();
                    baseline::sweep_deployment_refs_detailed(&second_store).unwrap()
                });
                // Give the sweep thread a head-start to hit `RepoLock` before SQLite writes.
                std::thread::sleep(std::time::Duration::from_millis(80));
                *sweep_handle_hook.lock().unwrap() = Some(handle);
                Ok(())
            });
            apply_project_deploy(&fx.store, &plan).unwrap();
        }

        let report = sweep_handle
            .lock()
            .unwrap()
            .take()
            .expect("hook should have spawned concurrent sweep thread")
            .join()
            .unwrap();
        assert_eq!(
            report.pruned, 0,
            "concurrent sweep must wait for apply_project_deploy's RepoLock and never prune its pin"
        );
        assert!(report.irrecoverable.is_empty());

        let deps = fx.store.list_deployments_for_skill(&skill.id).unwrap();
        assert_eq!(deps.len(), 1);
        let committed_oid = deps[0]
            .deployed_tree_oid
            .as_deref()
            .expect("project deployment must persist deployed_tree_oid");
        assert_eq!(
            baseline::pinned_deployment_tree_oid(&deps[0].id)
                .unwrap()
                .as_deref(),
            Some(committed_oid),
            "project deployment ref pin must survive concurrent sweep"
        );
    }

    #[test]
    fn remove_redundant_project_skill_enforces_live_same_skill_and_edit_guards() {
        let fx = fixture(&["claude_code"]);
        fx.store.set_setting("sync_mode", "copy").unwrap();

        let shared = library_skill(&fx, "s-shared", "shared-skill", "# Shared Skill\n");
        let distinct_global = library_skill(&fx, "s-global-dup", "collide-global", "# Global Body\n");
        let distinct_proj = library_skill(&fx, "s-proj-dup", "collide-proj", "# Project Body\n");
        // Make both distinct skills declare the exact same frontmatter `name: dup-name`.
        fs::write(
            Path::new(&distinct_global.central_path).join("SKILL.md"),
            "---\nname: dup-name\n---\n# Global Body\n",
        )
        .unwrap();
        fs::write(
            Path::new(&distinct_proj.central_path).join("SKILL.md"),
            "---\nname: dup-name\n---\n# Project Body\n",
        )
        .unwrap();

        // Register global active deployments for `shared` and `distinct_global` under `claude_code`.
        let claude_global_dir = fx._tmp.path().join("home/.claude/skills");
        fs::create_dir_all(&claude_global_dir).unwrap();
        let global_shared_path = claude_global_dir.join("shared-skill");
        fs::create_dir_all(&global_shared_path).unwrap();
        fs::copy(
            Path::new(&shared.central_path).join("SKILL.md"),
            global_shared_path.join("SKILL.md"),
        )
        .unwrap();
        let global_dup_path = claude_global_dir.join("collide-global");
        fs::create_dir_all(&global_dup_path).unwrap();
        fs::copy(
            Path::new(&distinct_global.central_path).join("SKILL.md"),
            global_dup_path.join("SKILL.md"),
        )
        .unwrap();

        let global_target = DeploymentTargetRecord {
            id: target_registry::global_target_id("claude_code"),
            kind: TargetKind::GlobalAgent,
            agent_key: "claude_code".to_string(),
            instance_key: None,
            project_id: None,
            display_name: "Claude Code".to_string(),
            skills_dir: claude_global_dir.to_string_lossy().to_string(),
            disabled_dir: None,
            recursive_scan: false,
            sync_mode_override: None,
            auto_link_identical: false,
            discovery_source: "adapter".to_string(),
            enabled: true,
            hidden: false,
            created_at: 1,
            updated_at: 1,
        };
        fx.store.upsert_deployment_target(&global_target).unwrap();
        for (dep_id, sid, rel, path) in [
            ("dep-g-shared", shared.id.as_str(), "shared-skill", &global_shared_path),
            ("dep-g-dup", distinct_global.id.as_str(), "collide-global", &global_dup_path),
        ] {
            fx.store
                .upsert_deployment(&DeploymentRecord {
                    id: dep_id.to_string(),
                    skill_id: sid.to_string(),
                    target_id: global_target.id.clone(),
                    relative_path: rel.to_string(),
                    target_path: path.to_string_lossy().to_string(),
                    mode: "copy".to_string(),
                    enabled: true,
                    status: "ok".to_string(),
                    synced_at: Some(1),
                    last_error: None,
                    source_hash: None,
                    deployed_tree_oid: None,
                })
                .unwrap();
        }

        // Deploy both `shared` (same_skill overlap) and `distinct_proj` (same_frontmatter_name only) into project.
        export_skill_to_project_internal(
            &fx.store,
            shared.id.clone(),
            fx.project_id.clone(),
            Some(vec!["claude_code".into()]),
        )
        .unwrap();
        export_skill_to_project_internal(
            &fx.store,
            distinct_proj.id.clone(),
            fx.project_id.clone(),
            Some(vec!["claude_code".into()]),
        )
        .unwrap();

        let proj_shared_dir = fx.repo.join(".claude/skills/shared-skill");
        let proj_dup_dir = fx.repo.join(".claude/skills/collide-proj");

        // 1. `same_frontmatter_name` distinct skill MUST be refused even when `allow_discard_edits == true`!
        let dup_err = remove_redundant_project_skill_internal(
            &fx.store,
            &fx.project_id,
            "collide-proj",
            "claude_code",
            true,
        )
        .expect_err("same_frontmatter_name distinct skill must be unconditionally refused");
        assert!(
            dup_err.message.contains("same_frontmatter_name"),
            "{}",
            dup_err.message
        );
        assert!(proj_dup_dir.is_dir(), "distinct project skill must survive");

        // 2. Target-only gitignored local file MUST be refused when `allow_discard_edits == false`!
        fs::write(Path::new(&shared.central_path).join(".gitignore"), "secret.local\n").unwrap();
        fs::write(proj_shared_dir.join(".gitignore"), "secret.local\n").unwrap();
        fs::write(proj_shared_dir.join("secret.local"), "unique local token\n").unwrap();
        let local_only_err = remove_redundant_project_skill_internal(
            &fx.store,
            &fx.project_id,
            "shared-skill",
            "claude_code",
            false,
        )
        .expect_err("target-only gitignored file must block unconfirmed redundant removal");
        assert_eq!(local_only_err.kind, crate::core::error::ErrorKind::TargetConflict);
        assert!(proj_shared_dir.join("secret.local").is_file());
        fs::remove_file(proj_shared_dir.join("secret.local")).unwrap();
        fs::remove_file(proj_shared_dir.join(".gitignore")).unwrap();
        fs::remove_file(Path::new(&shared.central_path).join(".gitignore")).unwrap();

        // 3. Edit-after-render (`target_edited`) MUST be refused when `allow_discard_edits == false`!
        //    First verify detail looks clean/in_sync, then edit on disk after render.
        let detail_before = get_project_detail_internal(&fx.store, &fx.project_id).unwrap();
        assert!(detail_before
            .overlaps
            .iter()
            .any(|ov| ov.match_reason == "same_skill" && ov.project_relative_path == "shared-skill"));
        fs::write(
            proj_shared_dir.join("SKILL.md"),
            "---\nname: shared-skill\n---\n# Edited after render\n",
        )
        .unwrap();
        let edited_err = remove_redundant_project_skill_internal(
            &fx.store,
            &fx.project_id,
            "shared-skill",
            "claude_code",
            false,
        )
        .expect_err("target_edited copy must be refused without allow_discard_edits");
        assert_eq!(edited_err.kind, crate::core::error::ErrorKind::TargetConflict);
        assert!(proj_shared_dir.is_dir());

        // 4. Confirmed discard (`allow_discard_edits == true`) removes the `same_skill` copy cleanly.
        remove_redundant_project_skill_internal(
            &fx.store,
            &fx.project_id,
            "shared-skill",
            "claude_code",
            true,
        )
        .unwrap();
        assert!(!proj_shared_dir.exists());
        assert!(global_shared_path.is_dir(), "global deployment must remain intact");

        // 5. Clean `in_sync` copy succeeds with `allow_discard_edits == false`.
        export_skill_to_project_internal(
            &fx.store,
            shared.id.clone(),
            fx.project_id.clone(),
            Some(vec!["claude_code".into()]),
        )
        .unwrap();
        assert!(proj_shared_dir.is_dir());
        remove_redundant_project_skill_internal(
            &fx.store,
            &fx.project_id,
            "shared-skill",
            "claude_code",
            false,
        )
        .unwrap();
        assert!(!proj_shared_dir.exists());

        // 6. Clean `linked_in_sync` symlink/junction succeeds with `allow_discard_edits == false`.
        fx.store.set_setting("sync_mode", "symlink").unwrap();
        export_skill_to_project_internal(
            &fx.store,
            shared.id.clone(),
            fx.project_id.clone(),
            Some(vec!["claude_code".into()]),
        )
        .unwrap();
        remove_redundant_project_skill_internal(
            &fx.store,
            &fx.project_id,
            "shared-skill",
            "claude_code",
            false,
        )
        .unwrap();
        assert!(fs::symlink_metadata(&proj_shared_dir).is_err());
        assert!(Path::new(&shared.central_path).is_dir(), "central library must never be deleted");
    }

    #[test]
    fn linked_workspace_exposes_linked_agent_key_and_export_returns_committed_metadata() {
        let fx = fixture(&["claude_code"]);
        fx.store.set_setting("sync_mode", "copy").unwrap();

        // Create two skills sharing frontmatter name "demo" with distinct central dir basenames `demo` and `demo-2`.
        let demo1 = library_skill(&fx, "s-demo-1", "demo", "# Demo 1\n");
        let demo2_dir = central_repo::skills_dir().join("demo-2");
        write_skill(&demo2_dir, "demo", "# Demo 2\n");
        let demo2_hash = crate::core::content_hash::hash_directory(&demo2_dir).unwrap();
        let demo2 = SkillRecord {
            id: "s-demo-2".to_string(),
            name: "demo".to_string(),
            description: None,
            source_type: "local".to_string(),
            source_ref: None,
            source_ref_resolved: None,
            source_subpath: None,
            source_branch: None,
            source_revision: None,
            remote_revision: None,
            central_path: demo2_dir.to_string_lossy().to_string(),
            content_hash: Some(demo2_hash),
            enabled: true,
            created_at: 1,
            updated_at: 1,
            status: "ok".to_string(),
            update_status: "local_only".to_string(),
            last_checked_at: None,
            last_check_error: None,
        };
        fx.store.insert_skill(&demo2).unwrap();

        // Exporting `demo2` must return committed `relative_path = "demo-2"` (NOT `skill.name = "demo"`!).
        let committed = export_skill_to_project_internal(
            &fx.store,
            demo2.id.clone(),
            fx.project_id.clone(),
            Some(vec!["claude_code".into()]),
        )
        .unwrap();
        assert_eq!(committed.len(), 1);
        assert_eq!(committed[0].skill_id, demo2.id);
        assert_eq!(committed[0].agent_key, "claude_code");
        assert_eq!(committed[0].relative_path, "demo-2");
        assert_eq!(committed[0].mode, "copy");
        assert!(!committed[0].deployment_id.is_empty());

        // Linked workspace exposes authoritative `linked_agent_key` on BOTH `ProjectDto` and `ProjectDetailDto`.
        let linked_root = fx._tmp.path().join("linked-ws");
        fs::create_dir_all(&linked_root).unwrap();
        let linked_rec = ProjectRecord {
            id: "p-linked-1".to_string(),
            name: "My Custom Agent".to_string(),
            path: linked_root.to_string_lossy().to_string(),
            workspace_type: "linked".to_string(),
            linked_agent_key: Some("my-custom-agent".to_string()),
            linked_agent_name: Some("My Custom Agent".to_string()),
            disabled_path: None,
            sort_order: 1,
            created_at: 1,
            updated_at: 1,
        };
        fx.store.insert_project(&linked_rec).unwrap();

        let projects = get_projects_internal(&fx.store).unwrap();
        let linked_dto = projects.iter().find(|p| p.id == "p-linked-1").unwrap();
        assert_eq!(linked_dto.linked_agent_key.as_deref(), Some("my-custom-agent"));
        let normal_dto = projects.iter().find(|p| p.id == fx.project_id).unwrap();
        assert!(normal_dto.linked_agent_key.is_none());

        let detail = get_project_detail_internal(&fx.store, "p-linked-1").unwrap();
        assert_eq!(detail.linked_agent_key.as_deref(), Some("my-custom-agent"));
        assert_eq!(detail.project.linked_agent_key.as_deref(), Some("my-custom-agent"));

        // Exporting into the linked workspace uses and returns `linked_agent_key` ("my-custom-agent").
        let linked_committed = export_skill_to_project_internal(
            &fx.store,
            demo1.id.clone(),
            "p-linked-1".to_string(),
            None,
        )
        .unwrap();
        assert_eq!(linked_committed.len(), 1);
        assert_eq!(linked_committed[0].agent_key, "my-custom-agent");
        assert_eq!(linked_committed[0].relative_path, "demo");
    }

    #[test]
    fn linked_workspace_under_aliased_parent_root_matches_reconciled_deployment_and_pins_base_tree() {
        // Simulates macOS `/var/folders/...` where `/var` is a symlink to
        // `/private/var`: registering a linked workspace through an aliased
        // parent directory must still match the reconciled deployment record
        // and pin its base tree during `export_skill_to_project_internal`
        // (GitHub Actions macOS run 50757926089 regression guard).
        let fx = fixture(&["claude_code"]);
        fx.store.set_setting("sync_mode", "copy").unwrap();

        let demo = library_skill(&fx, "s-alias-demo", "demo", "# Demo\n");

        let real_root = fx._tmp.path().join("private_var");
        let real_linked = real_root.join("temp").join("linked-ws");
        fs::create_dir_all(&real_linked).unwrap();

        let alias_var = fx._tmp.path().join("var_alias");
        #[cfg(windows)]
        junction::create(&real_root, &alias_var).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real_root, &alias_var).unwrap();

        let aliased_linked_path = alias_var.join("temp").join("linked-ws");
        let linked_rec = ProjectRecord {
            id: "p-linked-aliased".to_string(),
            name: "Aliased Workspace".to_string(),
            path: aliased_linked_path.to_string_lossy().to_string(),
            workspace_type: "linked".to_string(),
            linked_agent_key: Some("aliased-agent".to_string()),
            linked_agent_name: Some("Aliased Agent".to_string()),
            disabled_path: None,
            sort_order: 1,
            created_at: 1,
            updated_at: 1,
        };
        fx.store.insert_project(&linked_rec).unwrap();

        let committed = export_skill_to_project_internal(
            &fx.store,
            demo.id.clone(),
            "p-linked-aliased".to_string(),
            None,
        )
        .unwrap();
        assert_eq!(committed.len(), 1);
        assert_eq!(committed[0].agent_key, "aliased-agent");
        assert_eq!(committed[0].relative_path, "demo");
        assert_eq!(committed[0].mode, "copy");

        let dep = fx
            .store
            .get_deployment(&committed[0].deployment_id)
            .unwrap()
            .expect("committed deployment record exists");
        assert!(
            dep.deployed_tree_oid.is_some(),
            "aliased-parent linked workspace export must pin deployed_tree_oid"
        );
    }

    #[test]
    fn remove_redundant_project_skill_refuses_coincident_central_library_source_b1() {
        let fx = fixture(&["claude_code"]);
        fx.store.set_setting("sync_mode", "copy").unwrap();

        let shared = library_skill(&fx, "s-b1-shared", "shared-skill", "# Library Source\n");
        let lib_skill_dir = PathBuf::from(&shared.central_path);
        let extra_file = lib_skill_dir.join("notes.txt");
        fs::write(&extra_file, "precious library source data\n").unwrap();

        // Deploy a separate ordinary copy into the global `claude_code` target.
        let claude_global_dir = fx._tmp.path().join("home/.claude/skills");
        let global_shared_path = claude_global_dir.join("shared-skill");
        fs::create_dir_all(&global_shared_path).unwrap();
        fs::copy(lib_skill_dir.join("SKILL.md"), global_shared_path.join("SKILL.md")).unwrap();
        fs::copy(&extra_file, global_shared_path.join("notes.txt")).unwrap();

        let global_target = DeploymentTargetRecord {
            id: target_registry::global_target_id("claude_code"),
            kind: TargetKind::GlobalAgent,
            agent_key: "claude_code".to_string(),
            instance_key: None,
            project_id: None,
            display_name: "Claude Code".to_string(),
            skills_dir: claude_global_dir.to_string_lossy().to_string(),
            disabled_dir: None,
            recursive_scan: false,
            sync_mode_override: None,
            auto_link_identical: false,
            discovery_source: "adapter".to_string(),
            enabled: true,
            hidden: false,
            created_at: 1,
            updated_at: 1,
        };
        fx.store.upsert_deployment_target(&global_target).unwrap();
        fx.store
            .upsert_deployment(&DeploymentRecord {
                id: "dep-global-b1".to_string(),
                skill_id: shared.id.clone(),
                target_id: global_target.id.clone(),
                relative_path: "shared-skill".to_string(),
                target_path: global_shared_path.to_string_lossy().to_string(),
                mode: "copy".to_string(),
                enabled: true,
                status: "ok".to_string(),
                synced_at: Some(1),
                last_error: None,
                source_hash: None,
                deployed_tree_oid: None,
            })
            .unwrap();

        // Register a linked workspace pointing directly at `central_repo::skills_dir()`
        // with linked_agent_key = "claude_code" so it shares global readers.
        let linked_rec = ProjectRecord {
            id: "p-linked-central".to_string(),
            name: "Central Skills Dir".to_string(),
            path: central_repo::skills_dir().to_string_lossy().to_string(),
            workspace_type: "linked".to_string(),
            linked_agent_key: Some("claude_code".to_string()),
            linked_agent_name: Some("Claude Code".to_string()),
            disabled_path: None,
            sort_order: 2,
            created_at: 1,
            updated_at: 1,
        };
        fx.store.insert_project(&linked_rec).unwrap();

        // Diagnostics must NOT emit a removable `same_skill` overlap for central library storage.
        let detail = get_project_detail_internal(&fx.store, &linked_rec.id).unwrap();
        assert!(
            !detail
                .overlaps
                .iter()
                .any(|ov| ov.match_reason == "same_skill" && ov.project_relative_path == "shared-skill"),
            "coincident central library directory must not produce a removable same_skill overlap: {:?}",
            detail.overlaps
        );

        // Both allow_discard_edits = false and true MUST refuse and keep central files intact.
        for allow_discard in [false, true] {
            let err = remove_redundant_project_skill_internal(
                &fx.store,
                &linked_rec.id,
                "shared-skill",
                "claude_code",
                allow_discard,
            )
            .expect_err("must refuse removing central library source directory");
            assert!(
                err.message.to_lowercase().contains("central library"),
                "expected central library refusal for allow_discard={allow_discard}, got: {}",
                err.message
            );
            assert!(lib_skill_dir.is_dir(), "central skill directory must remain intact");
            assert_eq!(
                fs::read_to_string(&extra_file).unwrap(),
                "precious library source data\n",
                "central skill files must remain untouched"
            );
        }

        // Ordinary external project symlink/copy overlapping the global deployment still removes cleanly.
        fx.store.set_setting("sync_mode", "symlink").unwrap();
        export_skill_to_project_internal(
            &fx.store,
            shared.id.clone(),
            fx.project_id.clone(),
            Some(vec!["claude_code".into()]),
        )
        .unwrap();
        let external_link = fx.repo.join(".claude/skills/shared-skill");
        assert!(fs::symlink_metadata(&external_link).is_ok());
        remove_redundant_project_skill_internal(
            &fx.store,
            &fx.project_id,
            "shared-skill",
            "claude_code",
            false,
        )
        .unwrap();
        assert!(fs::symlink_metadata(&external_link).is_err());
        assert!(lib_skill_dir.is_dir(), "central library must survive external symlink removal");
        assert!(extra_file.is_file());
    }

    #[test]
    fn remove_redundant_project_skill_blocks_stopped_wsl_before_fs_access_m4() {
        let fx = fixture(&["claude_code"]);
        struct ResetWsl;
        impl Drop for ResetWsl {
            fn drop(&mut self) {
                target_registry::hermes_profiles::set_test_running_wsl_distros(None);
            }
        }
        target_registry::hermes_profiles::set_test_running_wsl_distros(Some(vec![]));
        let _wsl_guard = ResetWsl;

        let wsl_project = ProjectRecord {
            id: "p-wsl-stopped".to_string(),
            name: "Stopped WSL Workspace".to_string(),
            path: r"\\wsl.localhost\dormant-distro\home\dev\repo".to_string(),
            workspace_type: "linked".to_string(),
            linked_agent_key: Some("claude_code".to_string()),
            linked_agent_name: Some("Claude Code".to_string()),
            disabled_path: None,
            sort_order: 3,
            created_at: 1,
            updated_at: 1,
        };
        fx.store.insert_project(&wsl_project).unwrap();

        let err = remove_redundant_project_skill_internal(
            &fx.store,
            &wsl_project.id,
            "demo-skill",
            "claude_code",
            false,
        )
        .expect_err("stopped WSL workspace must fail lexically before any FS probe");
        assert!(
            err.message.contains("dormant-distro") && err.message.to_lowercase().contains("stopped"),
            "expected non-waking stopped-WSL error (not path-does-not-exist), got: {}",
            err.message
        );
    }

    #[test]
    fn m3_inbox_keeps_active_copy_with_disabled_sibling() {
        let fx = fixture(&["claude_code"]);
        fx.store.set_setting("sync_mode", "copy").unwrap();

        let active = library_skill(&fx, "s-m3-active", "active-copy", "# Active v1\n");
        let sibling = library_skill(&fx, "s-m3-sibling", "sibling-copy", "# Sibling v1\n");

        export_skill_to_project_internal(
            &fx.store,
            active.id.clone(),
            fx.project_id.clone(),
            Some(vec!["claude_code".into()]),
        )
        .unwrap();
        export_skill_to_project_internal(
            &fx.store,
            sibling.id.clone(),
            fx.project_id.clone(),
            Some(vec!["claude_code".into()]),
        )
        .unwrap();

        let targets = fx
            .store
            .list_deployment_targets()
            .unwrap()
            .into_iter()
            .filter(|t| {
                t.project_id.as_deref() == Some(fx.project_id.as_str())
                    && t.agent_key == "claude_code"
            })
            .collect::<Vec<_>>();
        assert_eq!(targets.len(), 1, "expected one Claude Code project target");
        let project_target = &targets[0];
        assert!(project_target.enabled);
        assert!(
            project_target.sync_mode_override.is_none(),
            "ordinary project target should use default null sync_mode_override"
        );

        let active_md = fx.repo.join(".claude/skills/active-copy/SKILL.md");
        fs::write(&active_md, "# Active edited on disk\n").unwrap();

        // Disable the sibling copy so reconciliation moves it to `.claude/skills-disabled/sibling-copy`
        // and records `enabled = false` with `target_path` under `skills-disabled`.
        toggle_project_skill_internal(
            &fx.store,
            &fx.project_id,
            "sibling-copy",
            "claude_code",
            false,
        )
        .unwrap();

        let recorded_deps = fx
            .store
            .list_deployments_for_target(&project_target.id)
            .unwrap();
        assert_eq!(recorded_deps.len(), 2);
        let active_dep = recorded_deps
            .iter()
            .find(|d| d.skill_id == active.id)
            .expect("active deployment row");
        let disabled_dep = recorded_deps
            .iter()
            .find(|d| d.skill_id == sibling.id)
            .expect("disabled sibling deployment row");
        assert!(active_dep.enabled);
        assert!(!disabled_dep.enabled);
        assert!(
            disabled_dep.target_path.contains("skills-disabled"),
            "expected disabled sibling path under skills-disabled, got: {}",
            disabled_dep.target_path
        );

        let direct_status = crate::commands::target_sync::classify_deployment_sync_internal(
            &fx.store,
            &active_dep.id,
        )
        .unwrap();
        assert_eq!(direct_status.state, target_sync::TargetSyncState::TargetEdited);

        let target_statuses = crate::commands::target_sync::classify_target_deployments_internal(
            &fx.store,
            &project_target.id,
        )
        .unwrap();
        assert_eq!(
            target_statuses.len(),
            1,
            "disabled sibling must be excluded without aborting active copy classification: {target_statuses:?}"
        );
        assert_eq!(target_statuses[0].deployment_id, active_dep.id);
        assert_eq!(target_statuses[0].skill_id, active.id);
        assert_eq!(
            target_statuses[0].state,
            target_sync::TargetSyncState::TargetEdited
        );
    }
}
