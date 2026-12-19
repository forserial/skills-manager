use anyhow::Result;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;

use super::central_repo;
use super::project_scanner::ProjectSkillInfo;
use super::scanner;
use super::skill_metadata;
use super::skill_store::{ProjectRecord, SkillRecord, SkillStore};
use super::sync_engine;
use super::target_registry::{
    self, DeploymentTargetRecord, SkillDeploymentProjection, TargetKind,
};
use super::tool_adapters::{self, ToolAdapter};
use super::tool_service;

/// Diagnostic warning when a skill deployed into a project directory is also
/// enabled globally for an agent that reads that project directory (F8).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DeploymentOverlapDto {
    pub agent_key: String,
    pub project_agent_group: String,
    pub project_relative_dir: String,
    pub project_relative_path: String,
    pub project_path: String,
    pub global_target_id: String,
    pub global_path: String,
    pub skill_id: Option<String>,
    pub frontmatter_name: String,
    /// `"same_skill"` when both sides point to the same managed library skill,
    /// or `"same_frontmatter_name"` when two distinct skills declare the same name.
    pub match_reason: String,
}

/// One participating skill entry in a same-name frontmatter collision (F8).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NameCollisionEntryDto {
    pub agent_group: String,
    pub relative_dir: String,
    pub relative_path: String,
    pub path: String,
    pub skill_id: Option<String>,
}

/// Diagnostic warning when two or more active skills in a project target (or
/// across project dirs read by the same agent) declare the same frontmatter `name:`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NameCollisionDto {
    pub frontmatter_name: String,
    /// `"within_target"` or `"across_agent_dirs"`.
    pub scope: String,
    pub affected_agents: Vec<String>,
    pub entries: Vec<NameCollisionEntryDto>,
}

/// Combined non-blocking diagnostics for a project workspace.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ProjectDiagnosticsDto {
    pub overlaps: Vec<DeploymentOverlapDto>,
    pub name_collisions: Vec<NameCollisionDto>,
}

struct GlobalSkillSurface {
    agent_key: String,
    target_id: String,
    target_path: String,
    skill_id: String,
    frontmatter_name: String,
    normalized_name: String,
}

struct ActiveProjectEntry {
    agent_group: String,
    relative_dir: String,
    relative_path: String,
    path: String,
    skill_id: Option<String>,
    frontmatter_name: String,
    normalized_name: String,
    readers: Vec<String>,
}

/// One proposed skill deployment inside a `plan_project_deploy` batch.
pub struct PlannedDeployCandidate<'a> {
    pub skill: &'a SkillRecord,
    pub agent_group: &'a str,
    pub relative_dir: &'a str,
    pub relative_path: &'a str,
    pub target_path: &'a str,
}

fn normalized_frontmatter_key(name: &str) -> String {
    name.trim().to_ascii_lowercase()
}

fn resolve_skill_frontmatter_name(dir: &Path, fallback: &str) -> String {
    skill_metadata::parse_skill_md(dir)
        .name
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| fallback.trim().to_string())
}

fn canonical_entry_identity(raw: &str) -> Option<(std::path::PathBuf, String)> {
    let path = Path::new(raw);
    let parent = path.parent()?;
    let leaf = path.file_name()?.to_string_lossy().to_string();
    let canon_parent = dunce::canonicalize(parent).ok()?;
    #[cfg(windows)]
    let leaf = leaf.to_lowercase();
    Some((canon_parent, leaf))
}

/// True when `a` and `b` name the same directory entry on disk (including parent-dir
/// aliases like macOS `/var` vs `/private/var` or Windows casing/separators),
/// WITHOUT following the leaf symlink — so two distinct symlinks in global and
/// project roots that both target the same central skill are still recognized as
/// distinct entries (a real global+project double-load overlap).
fn paths_refer_to_same_dir(a: &str, b: &str) -> bool {
    if target_registry::same_platform_path(a, b) {
        return true;
    }
    match (canonical_entry_identity(a), canonical_entry_identity(b)) {
        (Some(ia), Some(ib)) => ia == ib,
        _ => false,
    }
}

fn path_coincides_or_inside(path: &Path, root: &Path) -> bool {
    let p_str = path.to_string_lossy();
    let r_str = root.to_string_lossy();
    if target_registry::same_platform_path(&p_str, &r_str)
        || target_registry::strip_lexical_prefix(&p_str, &r_str).is_some()
    {
        return true;
    }
    if super::hermes_profiles::is_stopped_wsl_path(&p_str).is_some()
        || super::hermes_profiles::is_stopped_wsl_path(&r_str).is_some()
    {
        return false;
    }
    if let (Ok(cp), Ok(cr)) = (dunce::canonicalize(path), dunce::canonicalize(root)) {
        let cp_str = cp.to_string_lossy();
        let cr_str = cr.to_string_lossy();
        if target_registry::same_platform_path(&cp_str, &cr_str)
            || target_registry::strip_lexical_prefix(&cp_str, &cr_str).is_some()
        {
            return true;
        }
    }
    false
}

fn paths_overlap_storage(path: &Path, root: &Path) -> bool {
    path_coincides_or_inside(path, root) || path_coincides_or_inside(root, path)
}

fn is_symlink_or_junction(path: &Path) -> bool {
    let kind_is_link = matches!(
        sync_engine::entry_kind(path),
        Ok(sync_engine::EntryKind::Symlink | sync_engine::EntryKind::Junction)
    );
    let meta_is_link = std::fs::symlink_metadata(path)
        .map(|meta| meta.file_type().is_symlink())
        .unwrap_or(false);
    kind_is_link || meta_is_link
}

fn protected_central_roots(library_skill_dir: Option<&Path>) -> Vec<std::path::PathBuf> {
    let mut roots = vec![central_repo::base_dir(), central_repo::skills_dir()];
    if let Some(lib_dir) = library_skill_dir {
        roots.push(lib_dir.to_path_buf());
    }
    roots
}

/// True when `skill_dir` cannot safely be treated as a removable external
/// project entry because its parent resides inside or coincides with central
/// library storage (for any entry kind), or because it is a real directory that
/// coincides with, resides inside, or encompasses central library storage (`B1`).
///
/// External symlinks/junctions living outside central library storage whose link
/// target points into `central_repo::skills_dir()` return `false` because
/// unlinking the external link leaves the library untouched.
pub(crate) fn entry_targets_central_library_storage(
    skill_dir: &Path,
    library_skill_dir: Option<&Path>,
) -> bool {
    let protected = protected_central_roots(library_skill_dir);
    let Some(parent) = skill_dir.parent() else {
        return true;
    };

    if protected
        .iter()
        .any(|root| path_coincides_or_inside(parent, root))
    {
        return true;
    }

    let skill_str = skill_dir.to_string_lossy();
    if protected
        .iter()
        .any(|root| target_registry::same_platform_path(&skill_str, &root.to_string_lossy()))
    {
        return true;
    }

    if is_symlink_or_junction(skill_dir) {
        return false;
    }

    protected
        .iter()
        .any(|root| paths_overlap_storage(skill_dir, root))
}

/// Fail-closed pre-removal guard ensuring `skill_dir` can never remove or
/// unlink inside central library storage, regardless of discard confirmation (`B1`).
pub(crate) fn ensure_removal_preserves_central_library(
    skill_dir: &Path,
    library_skill_dir: Option<&Path>,
) -> Result<()> {
    let parent = skill_dir.parent().ok_or_else(|| {
        anyhow::anyhow!(
            "Refusing to remove '{}': path has no parent directory",
            skill_dir.display()
        )
    })?;

    let kind = sync_engine::entry_kind(skill_dir)?;
    let meta = std::fs::symlink_metadata(skill_dir)?;
    let is_link = matches!(
        kind,
        sync_engine::EntryKind::Symlink | sync_engine::EntryKind::Junction
    ) || meta.file_type().is_symlink();

    let canon_parent = dunce::canonicalize(parent)?;
    let canon_target = if is_link {
        None
    } else {
        Some(dunce::canonicalize(skill_dir)?)
    };

    if entry_targets_central_library_storage(skill_dir, library_skill_dir) {
        anyhow::bail!(
            "Refusing to remove '{}': destination coincides with, resides inside, or encompasses central library storage",
            skill_dir.display()
        );
    }

    let protected = protected_central_roots(library_skill_dir);
    for root in &protected {
        let Ok(canon_root) = dunce::canonicalize(root) else {
            continue;
        };
        let cr_str = canon_root.to_string_lossy();
        let cp_str = canon_parent.to_string_lossy();
        if target_registry::same_platform_path(&cp_str, &cr_str)
            || target_registry::strip_lexical_prefix(&cp_str, &cr_str).is_some()
        {
            anyhow::bail!(
                "Refusing to remove '{}': parent resolves inside central library storage ({})",
                skill_dir.display(),
                root.display()
            );
        }
        if let Some(ref ct) = canon_target {
            let ct_str = ct.to_string_lossy();
            if target_registry::same_platform_path(&ct_str, &cr_str)
                || target_registry::strip_lexical_prefix(&ct_str, &cr_str).is_some()
                || target_registry::strip_lexical_prefix(&cr_str, &ct_str).is_some()
            {
                anyhow::bail!(
                    "Refusing to remove '{}': real directory overlaps central library storage ({})",
                    skill_dir.display(),
                    root.display()
                );
            }
        }
    }

    Ok(())
}

fn nearest_existing_ancestor(path: &Path) -> Option<std::path::PathBuf> {
    let mut cursor = Some(path);
    while let Some(cur) = cursor {
        let cur_str = cur.to_string_lossy();
        if target_registry::is_wsl_unc_path(&cur_str)
            || super::hermes_profiles::is_stopped_wsl_path(&cur_str).is_some()
        {
            return None;
        }
        if std::fs::symlink_metadata(cur).is_ok() {
            return Some(cur.to_path_buf());
        }
        cursor = cur.parent();
    }
    None
}

/// Fail-closed pre-deploy guard ensuring neither `target_root`, `dest_path`, nor
/// `dest_path`'s nearest existing ancestor overlaps central library storage
/// (`central_repo::base_dir()`, `central_repo::skills_dir()`, or any sibling
/// library skill directory).
///
/// Works for absent destinations (including dry-run before directory creation)
/// while still allowing a normal external target whose leaf is an existing
/// symlink pointing back to the library (`LinkToSource`).
pub(crate) fn ensure_deploy_destination_outside_central_library(
    dest_path: &Path,
    target_root: &Path,
    library_skill_dir: Option<&Path>,
) -> Result<()> {
    let protected = protected_central_roots(library_skill_dir);
    let Some(parent) = dest_path.parent() else {
        anyhow::bail!(
            "Refusing to deploy to '{}': destination has no parent directory",
            dest_path.display()
        );
    };

    // 1. Check target root (lexical + nearest existing ancestor canonical).
    for root in &protected {
        if paths_overlap_storage(target_root, root) {
            anyhow::bail!(
                "Refusing to deploy to '{}': target root '{}' overlaps central library storage ({})",
                dest_path.display(),
                target_root.display(),
                root.display()
            );
        }
        if let Some(anc) = nearest_existing_ancestor(target_root) {
            if path_coincides_or_inside(&anc, root) {
                anyhow::bail!(
                    "Refusing to deploy to '{}': target root ancestor '{}' resolves inside central library storage ({})",
                    dest_path.display(),
                    anc.display(),
                    root.display()
                );
            }
        }
    }

    // 2. Check destination parent and nearest existing ancestor (catches absent
    //    category subdirs inside a sibling managed library skill or symlinked ancestors).
    for root in &protected {
        if path_coincides_or_inside(parent, root) {
            anyhow::bail!(
                "Refusing to deploy to '{}': destination parent resides inside central library storage ({})",
                dest_path.display(),
                root.display()
            );
        }
        if let Some(anc) = nearest_existing_ancestor(parent) {
            if path_coincides_or_inside(&anc, root) {
                anyhow::bail!(
                    "Refusing to deploy to '{}': nearest existing ancestor '{}' resolves inside central library storage ({})",
                    dest_path.display(),
                    anc.display(),
                    root.display()
                );
            }
        }
    }

    // 3. Check destination leaf itself.
    let dest_str = dest_path.to_string_lossy();
    for root in &protected {
        if target_registry::same_platform_path(&dest_str, &root.to_string_lossy()) {
            anyhow::bail!(
                "Refusing to deploy to '{}': destination coincides with central library storage ({})",
                dest_path.display(),
                root.display()
            );
        }
    }

    if super::hermes_profiles::is_stopped_wsl_path(&dest_str).is_none()
        && std::fs::symlink_metadata(dest_path).is_ok()
    {
        if is_symlink_or_junction(dest_path) {
            // An existing symlink/junction living outside central storage (parent
            // already verified above) is safe even when it points at `central_dir`.
            return Ok(());
        }
        for root in &protected {
            if paths_overlap_storage(dest_path, root) {
                anyhow::bail!(
                    "Refusing to deploy to '{}': destination overlaps central library storage ({})",
                    dest_path.display(),
                    root.display()
                );
            }
        }
    } else {
        for root in &protected {
            if target_registry::strip_lexical_prefix(&root.to_string_lossy(), &dest_str).is_some()
                || target_registry::strip_lexical_prefix(&dest_str, &root.to_string_lossy())
                    .is_some()
            {
                anyhow::bail!(
                    "Refusing to deploy to '{}': destination overlaps central library storage ({})",
                    dest_path.display(),
                    root.display()
                );
            }
        }
    }

    Ok(())
}

/// Pre-loaded global diagnostic context shared across batched project reads (M7, M10).
pub struct GlobalDiagnosticsContext {
    pub adapters: Vec<ToolAdapter>,
    pub all_deployments: Vec<SkillDeploymentProjection>,
    pub global_targets: Vec<DeploymentTargetRecord>,
    pub disabled_tools: HashSet<String>,
}

impl GlobalDiagnosticsContext {
    pub fn load(store: &SkillStore) -> Result<Self> {
        Ok(Self {
            adapters: tool_adapters::all_tool_adapters(store),
            all_deployments: store.list_all_skill_deployment_projections()?,
            global_targets: store.list_deployment_targets_by_kind(TargetKind::GlobalAgent)?,
            disabled_tools: tool_service::disabled_tools_set(store),
        })
    }
}

fn build_global_surfaces(
    global_deployments: &[SkillDeploymentProjection],
    skills_by_id: &HashMap<&str, &SkillRecord>,
    adapters: &[ToolAdapter],
    global_targets: &[DeploymentTargetRecord],
    disabled_tools: &HashSet<String>,
) -> HashMap<String, Vec<GlobalSkillSurface>> {
    // Index registered `global_agent` targets first so disabled targets (M7) and
    // explicitly relocated roots take precedence over adapter defaults.
    let mut registered_agents: HashSet<&str> = HashSet::new();
    let mut disabled_target_agents: HashSet<&str> = HashSet::new();
    let mut readers_by_norm_dir: HashMap<String, Vec<(String, String)>> = HashMap::new();

    for target in global_targets {
        if target.kind != TargetKind::GlobalAgent {
            continue;
        }
        registered_agents.insert(target.agent_key.as_str());
        if !target.enabled {
            disabled_target_agents.insert(target.agent_key.as_str());
            continue;
        }
        if disabled_tools.contains(&target.agent_key) {
            continue;
        }
        let norm_dir = target_registry::normalize_platform_dir_key(&target.skills_dir);
        if norm_dir.is_empty() {
            continue;
        }
        let entry = readers_by_norm_dir.entry(norm_dir).or_default();
        if !entry.iter().any(|(agent, _)| agent == &target.agent_key) {
            entry.push((target.agent_key.clone(), target.id.clone()));
        }
    }

    // Also record disabled parent targets observed on deployment projections so
    // callers that pass projections without `global_targets` still honor M7.
    for dep in global_deployments {
        if dep.target_kind == TargetKind::GlobalAgent && !dep.target_enabled {
            disabled_target_agents.insert(dep.agent_key.as_str());
        }
    }

    // Also include enabled adapters pointing at the same physical global directory
    // even if they do not yet have a `deployment_targets` row of their own (M10).
    for adapter in adapters {
        if registered_agents.contains(adapter.key.as_str())
            || disabled_target_agents.contains(adapter.key.as_str())
            || disabled_tools.contains(&adapter.key)
        {
            continue;
        }
        let dir_str = adapter
            .override_skills_dir
            .clone()
            .unwrap_or_else(|| adapter.skills_dir().to_string_lossy().to_string());
        let norm_dir = target_registry::normalize_platform_dir_key(&dir_str);
        if norm_dir.is_empty() {
            continue;
        }
        let entry = readers_by_norm_dir.entry(norm_dir).or_default();
        if !entry.iter().any(|(agent, _)| agent == &adapter.key) {
            entry.push((
                adapter.key.clone(),
                target_registry::global_target_id(&adapter.key),
            ));
        }
    }

    let mut by_agent: HashMap<String, Vec<GlobalSkillSurface>> = HashMap::new();
    let mut emitted: HashSet<(String, String)> = HashSet::new();

    for dep in global_deployments {
        // Gate on the physical deployment's own active status (`dep.enabled` + `status == "ok"`),
        // NOT `dep.target_enabled`, so disabling only the tracked owning reader still preserves
        // the live on-disk physical copy as evidence for other enabled readers sharing the root (M10).
        if dep.target_kind != TargetKind::GlobalAgent || !dep.enabled || dep.status != "ok" {
            continue;
        }
        let Some(skill) = skills_by_id.get(dep.skill_id.as_str()) else {
            continue;
        };
        let target_dir = Path::new(&dep.target_path);
        // Only active global deployments present on disk with a valid skill marker
        // can actually be loaded by the agent (`CODEX-19`).
        if !target_dir.is_dir() || !scanner::has_safe_skill_marker(target_dir) {
            continue;
        }
        // Read the live deployed `SKILL.md` frontmatter `name:` so an independently
        // renamed global copy is detected accurately, falling back to the library
        // name only when frontmatter `name:` is absent or unreadable.
        let frontmatter_name = resolve_skill_frontmatter_name(target_dir, &skill.name);
        let normalized_name = normalized_frontmatter_key(&frontmatter_name);
        let norm_target_path = target_registry::normalize_platform_dir_key(&dep.target_path);

        let mut push_surface = |agent_key: String, target_id: String| {
            if !emitted.insert((agent_key.clone(), norm_target_path.clone())) {
                return;
            }
            by_agent
                .entry(agent_key.clone())
                .or_default()
                .push(GlobalSkillSurface {
                    agent_key,
                    target_id,
                    target_path: dep.target_path.clone(),
                    skill_id: dep.skill_id.clone(),
                    frontmatter_name: frontmatter_name.clone(),
                    normalized_name: normalized_name.clone(),
                });
        };

        // Emit the owning reader only if that reader itself is enabled (M7).
        if dep.target_enabled && !disabled_tools.contains(&dep.agent_key) {
            push_surface(dep.agent_key.clone(), dep.target_id.clone());
        }

        // Expand across all enabled global readers sharing this physical global root (M10).
        let physical_root = if !dep.target_skills_dir.trim().is_empty() {
            dep.target_skills_dir.clone()
        } else {
            Path::new(&dep.target_path)
                .parent()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_default()
        };
        let norm_root = target_registry::normalize_platform_dir_key(&physical_root);
        if let Some(shared_readers) = readers_by_norm_dir.get(&norm_root) {
            for (reader_agent, reader_target_id) in shared_readers {
                push_surface(reader_agent.clone(), reader_target_id.clone());
            }
        }
    }
    by_agent
}

fn resolve_project_relative_dir(
    project: &ProjectRecord,
    agent_group: &str,
    adapters: &[ToolAdapter],
) -> String {
    if project.workspace_type == "linked" {
        return project.path.clone();
    }
    adapters
        .iter()
        .find(|adapter| adapter.key == agent_group)
        .map(|adapter| adapter.project_relative_skills_dir().to_string())
        .filter(|dir| !dir.is_empty())
        .unwrap_or_else(|| agent_group.to_string())
}

fn resolve_reading_agents(
    project: &ProjectRecord,
    agent_group: &str,
    relative_dir: &str,
    adapters: &[ToolAdapter],
) -> Vec<String> {
    if project.workspace_type == "linked" {
        return vec![project
            .linked_agent_key
            .clone()
            .unwrap_or_else(|| agent_group.to_string())];
    }
    let readers = tool_adapters::agents_reading_project_dir(adapters, relative_dir);
    if readers.is_empty() {
        vec![agent_group.to_string()]
    } else {
        readers
    }
}

/// Compute global+project overlap and same-frontmatter-name collision diagnostics
/// for all active (enabled) skills in `project`.
pub fn diagnose_project_skills(
    store: &SkillStore,
    project: &ProjectRecord,
    skills: &[ProjectSkillInfo],
    all_managed: &[SkillRecord],
) -> Result<ProjectDiagnosticsDto> {
    let ctx = GlobalDiagnosticsContext::load(store)?;
    Ok(diagnose_project_skills_with_full_context(
        project,
        skills,
        all_managed,
        &ctx,
    ))
}

/// Pure diagnostic computation using a pre-loaded [`GlobalDiagnosticsContext`]
/// so batched project scans avoid redundant SQLite queries while respecting
/// `deployment_targets.enabled` and shared global root memberships (M7, M10).
pub fn diagnose_project_skills_with_full_context(
    project: &ProjectRecord,
    skills: &[ProjectSkillInfo],
    all_managed: &[SkillRecord],
    ctx: &GlobalDiagnosticsContext,
) -> ProjectDiagnosticsDto {
    diagnose_project_skills_inner(
        project,
        skills,
        all_managed,
        &ctx.adapters,
        &ctx.all_deployments,
        &ctx.global_targets,
        &ctx.disabled_tools,
    )
}

/// Pure diagnostic computation taking pre-loaded adapters and deployment projections
/// so batched project scans avoid redundant SQLite queries.
pub fn diagnose_project_skills_with_context(
    project: &ProjectRecord,
    skills: &[ProjectSkillInfo],
    all_managed: &[SkillRecord],
    adapters: &[ToolAdapter],
    all_deployments: &[SkillDeploymentProjection],
) -> ProjectDiagnosticsDto {
    let empty_disabled = HashSet::new();
    diagnose_project_skills_inner(
        project,
        skills,
        all_managed,
        adapters,
        all_deployments,
        &[],
        &empty_disabled,
    )
}

fn diagnose_project_skills_inner(
    project: &ProjectRecord,
    skills: &[ProjectSkillInfo],
    all_managed: &[SkillRecord],
    adapters: &[ToolAdapter],
    all_deployments: &[SkillDeploymentProjection],
    global_targets: &[DeploymentTargetRecord],
    disabled_tools: &HashSet<String>,
) -> ProjectDiagnosticsDto {
    let skills_by_id: HashMap<&str, &SkillRecord> = all_managed
        .iter()
        .map(|skill| (skill.id.as_str(), skill))
        .collect();
    let global_by_agent = build_global_surfaces(
        all_deployments,
        &skills_by_id,
        adapters,
        global_targets,
        disabled_tools,
    );

    let active_entries: Vec<ActiveProjectEntry> = skills
        .iter()
        .filter(|skill| skill.enabled)
        .map(|skill| {
            let relative_dir = resolve_project_relative_dir(project, &skill.agent, adapters);
            let readers = resolve_reading_agents(project, &skill.agent, &relative_dir, adapters);
            let frontmatter_name =
                resolve_skill_frontmatter_name(Path::new(&skill.path), &skill.name);
            let normalized_name = normalized_frontmatter_key(&frontmatter_name);
            ActiveProjectEntry {
                agent_group: skill.agent.clone(),
                relative_dir,
                relative_path: skill.relative_path.clone(),
                path: skill.path.clone(),
                skill_id: skill.center_skill_id.clone(),
                frontmatter_name,
                normalized_name,
                readers,
            }
        })
        .collect();

    let overlaps = compute_overlaps(&active_entries, &global_by_agent, &skills_by_id);
    let name_collisions = compute_name_collisions(&active_entries);

    ProjectDiagnosticsDto {
        overlaps,
        name_collisions,
    }
}

/// Non-blocking overlap and frontmatter name-collision warnings evaluated over
/// the effective combined read set using a pre-loaded [`GlobalDiagnosticsContext`]
/// (`CODEX-19`, `AGY-4`, `M7`, `M10`).
pub fn diagnose_planned_deploy_batch_with_full_context(
    project: &ProjectRecord,
    existing_skills: &[ProjectSkillInfo],
    all_managed: &[SkillRecord],
    ctx: &GlobalDiagnosticsContext,
    candidates: &[PlannedDeployCandidate<'_>],
) -> Vec<Vec<String>> {
    diagnose_planned_deploy_batch_inner(
        project,
        existing_skills,
        all_managed,
        &ctx.adapters,
        &ctx.all_deployments,
        &ctx.global_targets,
        &ctx.disabled_tools,
        candidates,
    )
}

/// Non-blocking overlap and frontmatter name-collision warnings evaluated over
/// the effective combined read set (existing active project skills + all proposed
/// deployments in the current plan batch) (`CODEX-19`, `AGY-4`).
pub fn diagnose_planned_deploy_batch(
    project: &ProjectRecord,
    existing_skills: &[ProjectSkillInfo],
    all_managed: &[SkillRecord],
    adapters: &[ToolAdapter],
    all_deployments: &[SkillDeploymentProjection],
    candidates: &[PlannedDeployCandidate<'_>],
) -> Vec<Vec<String>> {
    let empty_disabled = HashSet::new();
    diagnose_planned_deploy_batch_inner(
        project,
        existing_skills,
        all_managed,
        adapters,
        all_deployments,
        &[],
        &empty_disabled,
        candidates,
    )
}

#[allow(clippy::too_many_arguments)]
fn diagnose_planned_deploy_batch_inner(
    project: &ProjectRecord,
    existing_skills: &[ProjectSkillInfo],
    all_managed: &[SkillRecord],
    adapters: &[ToolAdapter],
    all_deployments: &[SkillDeploymentProjection],
    global_targets: &[DeploymentTargetRecord],
    disabled_tools: &HashSet<String>,
    candidates: &[PlannedDeployCandidate<'_>],
) -> Vec<Vec<String>> {
    let skills_by_id: HashMap<&str, &SkillRecord> = all_managed
        .iter()
        .map(|skill| (skill.id.as_str(), skill))
        .collect();
    let global_by_agent = build_global_surfaces(
        all_deployments,
        &skills_by_id,
        adapters,
        global_targets,
        disabled_tools,
    );

    // Build effective active project entries: existing active skills + all proposed batch entries.
    let mut effective_entries: Vec<ActiveProjectEntry> = existing_skills
        .iter()
        .filter(|skill| skill.enabled)
        .map(|skill| {
            let relative_dir = resolve_project_relative_dir(project, &skill.agent, adapters);
            let readers = resolve_reading_agents(project, &skill.agent, &relative_dir, adapters);
            let frontmatter_name =
                resolve_skill_frontmatter_name(Path::new(&skill.path), &skill.name);
            let normalized_name = normalized_frontmatter_key(&frontmatter_name);
            ActiveProjectEntry {
                agent_group: skill.agent.clone(),
                relative_dir,
                relative_path: skill.relative_path.clone(),
                path: skill.path.clone(),
                skill_id: skill.center_skill_id.clone(),
                frontmatter_name,
                normalized_name,
                readers,
            }
        })
        .collect();

    let mut candidate_meta: Vec<(String, String, Vec<String>)> =
        Vec::with_capacity(candidates.len());
    for candidate in candidates {
        let candidate_name = resolve_skill_frontmatter_name(
            Path::new(&candidate.skill.central_path),
            &candidate.skill.name,
        );
        let candidate_norm = normalized_frontmatter_key(&candidate_name);
        let readers = resolve_reading_agents(
            project,
            candidate.agent_group,
            candidate.relative_dir,
            adapters,
        );
        let already_in_effective = effective_entries
            .iter()
            .any(|e| paths_refer_to_same_dir(&e.path, candidate.target_path));
        if !already_in_effective {
            effective_entries.push(ActiveProjectEntry {
                agent_group: candidate.agent_group.to_string(),
                relative_dir: candidate.relative_dir.to_string(),
                relative_path: candidate.relative_path.to_string(),
                path: candidate.target_path.to_string(),
                skill_id: Some(candidate.skill.id.clone()),
                frontmatter_name: candidate_name.clone(),
                normalized_name: candidate_norm.clone(),
                readers: readers.clone(),
            });
        }
        candidate_meta.push((candidate_name, candidate_norm, readers));
    }

    candidates
        .iter()
        .zip(candidate_meta)
        .map(|(candidate, (candidate_name, candidate_norm, readers))| {
            let mut warnings = Vec::new();
            let mut same_skill_agents: Vec<String> = Vec::new();
            let mut cross_name_agents: Vec<String> = Vec::new();

            for agent_key in &readers {
                let Some(globals) = global_by_agent.get(agent_key) else {
                    continue;
                };
                for global in globals {
                    if paths_refer_to_same_dir(candidate.target_path, &global.target_path) {
                        continue;
                    }
                    if global.skill_id == candidate.skill.id {
                        if !same_skill_agents.contains(agent_key) {
                            same_skill_agents.push(agent_key.clone());
                        }
                    } else if !candidate_norm.is_empty()
                        && global.normalized_name == candidate_norm
                        && !cross_name_agents.contains(agent_key)
                    {
                        cross_name_agents.push(agent_key.clone());
                    }
                }
            }

            if !same_skill_agents.is_empty() {
                warnings.push(format!(
                    "Global + project overlap: \"{}\" is already deployed globally for {}",
                    candidate_name,
                    same_skill_agents.join(", ")
                ));
            }
            if !cross_name_agents.is_empty() {
                warnings.push(format!(
                    "Cross-scope frontmatter name collision: \"{}\" matches a different global skill for {}",
                    candidate_name,
                    cross_name_agents.join(", ")
                ));
            }

            if !candidate_norm.is_empty() {
                let reader_set: BTreeSet<&str> = readers.iter().map(String::as_str).collect();
                let mut colliding_paths: Vec<String> = Vec::new();
                for other in &effective_entries {
                    if paths_refer_to_same_dir(&other.path, candidate.target_path) {
                        continue;
                    }
                    if other.normalized_name != candidate_norm {
                        continue;
                    }
                    let shares_agent = other.relative_dir == candidate.relative_dir
                        || other
                            .readers
                            .iter()
                            .any(|agent| reader_set.contains(agent.as_str()));
                    if shares_agent && !colliding_paths.contains(&other.relative_path) {
                        colliding_paths.push(other.relative_path.clone());
                    }
                }
                if !colliding_paths.is_empty() {
                    colliding_paths.sort();
                    warnings.push(format!(
                        "Frontmatter name collision: \"{}\" matches active/planned project skill(s): {}",
                        candidate_name,
                        colliding_paths.join(", ")
                    ));
                }
            }

            warnings
        })
        .collect()
}

/// Non-blocking overlap and frontmatter name-collision warnings for a single
/// candidate skill deployment during `plan_project_deploy`.
#[allow(clippy::too_many_arguments)]
pub fn diagnose_planned_deploy_warnings(
    project: &ProjectRecord,
    existing_skills: &[ProjectSkillInfo],
    all_managed: &[SkillRecord],
    adapters: &[ToolAdapter],
    all_deployments: &[SkillDeploymentProjection],
    candidate_skill: &SkillRecord,
    candidate_agent_group: &str,
    candidate_relative_dir: &str,
    candidate_target_path: &str,
) -> Vec<String> {
    let rel_path = Path::new(candidate_target_path)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| candidate_skill.name.clone());
    let candidate = PlannedDeployCandidate {
        skill: candidate_skill,
        agent_group: candidate_agent_group,
        relative_dir: candidate_relative_dir,
        relative_path: &rel_path,
        target_path: candidate_target_path,
    };
    diagnose_planned_deploy_batch(
        project,
        existing_skills,
        all_managed,
        adapters,
        all_deployments,
        &[candidate],
    )
    .into_iter()
    .next()
    .unwrap_or_default()
}

fn compute_overlaps(
    active_entries: &[ActiveProjectEntry],
    global_by_agent: &HashMap<String, Vec<GlobalSkillSurface>>,
    skills_by_id: &HashMap<&str, &SkillRecord>,
) -> Vec<DeploymentOverlapDto> {
    let mut overlaps = Vec::new();
    let mut seen: BTreeSet<(String, String, String)> = BTreeSet::new();

    for entry in active_entries {
        let library_skill_dir = entry
            .skill_id
            .as_deref()
            .and_then(|id| skills_by_id.get(id))
            .map(|skill| Path::new(&skill.central_path));
        for agent_key in &entry.readers {
            let Some(globals) = global_by_agent.get(agent_key) else {
                continue;
            };
            for global in globals {
                // Never report a linked workspace or project pointing at a global
                // root as overlapping with itself (`AGY-4`).
                if paths_refer_to_same_dir(&entry.path, &global.target_path) {
                    continue;
                }
                let same_skill = entry.skill_id.as_deref() == Some(global.skill_id.as_str());
                // Never emit a removable `same_skill` overlap when the project or
                // linked-workspace entry itself lives inside or encompasses central
                // library storage (`B1`).
                if same_skill
                    && entry_targets_central_library_storage(
                        Path::new(&entry.path),
                        library_skill_dir,
                    )
                {
                    continue;
                }
                let same_name = !entry.normalized_name.is_empty()
                    && entry.normalized_name == global.normalized_name;
                if !same_skill && !same_name {
                    continue;
                }
                let dedup_key = (
                    agent_key.clone(),
                    target_registry::normalize_platform_dir_key(&entry.path),
                    target_registry::normalize_platform_dir_key(&global.target_path),
                );
                if !seen.insert(dedup_key) {
                    continue;
                }
                overlaps.push(DeploymentOverlapDto {
                    agent_key: global.agent_key.clone(),
                    project_agent_group: entry.agent_group.clone(),
                    project_relative_dir: entry.relative_dir.clone(),
                    project_relative_path: entry.relative_path.clone(),
                    project_path: entry.path.clone(),
                    global_target_id: global.target_id.clone(),
                    global_path: global.target_path.clone(),
                    skill_id: entry
                        .skill_id
                        .clone()
                        .or_else(|| Some(global.skill_id.clone())),
                    frontmatter_name: if entry.frontmatter_name.is_empty() {
                        global.frontmatter_name.clone()
                    } else {
                        entry.frontmatter_name.clone()
                    },
                    match_reason: if same_skill {
                        "same_skill".to_string()
                    } else {
                        "same_frontmatter_name".to_string()
                    },
                });
            }
        }
    }

    overlaps.sort_by(|a, b| {
        a.agent_key
            .cmp(&b.agent_key)
            .then_with(|| a.project_relative_dir.cmp(&b.project_relative_dir))
            .then_with(|| a.project_relative_path.cmp(&b.project_relative_path))
            .then_with(|| a.global_path.cmp(&b.global_path))
    });
    overlaps
}

fn compute_name_collisions(active_entries: &[ActiveProjectEntry]) -> Vec<NameCollisionDto> {
    let mut by_name: BTreeMap<String, Vec<&ActiveProjectEntry>> = BTreeMap::new();
    for entry in active_entries {
        if entry.normalized_name.is_empty() {
            continue;
        }
        by_name
            .entry(entry.normalized_name.clone())
            .or_default()
            .push(entry);
    }

    let mut collisions = Vec::new();
    for group in by_name.values() {
        if group.len() < 2 {
            continue;
        }

        // 1. Within-target collisions: multiple distinct entries inside the same project dir.
        let mut by_dir: BTreeMap<&str, Vec<&ActiveProjectEntry>> = BTreeMap::new();
        for entry in group {
            by_dir
                .entry(entry.relative_dir.as_str())
                .or_default()
                .push(entry);
        }
        for dir_entries in by_dir.values() {
            if dir_entries.len() < 2 {
                continue;
            }
            let display_name = dir_entries[0].frontmatter_name.clone();
            let affected_agents: Vec<String> = dir_entries
                .iter()
                .flat_map(|e| e.readers.iter().cloned())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            let mut entries: Vec<NameCollisionEntryDto> = dir_entries
                .iter()
                .map(|e| NameCollisionEntryDto {
                    agent_group: e.agent_group.clone(),
                    relative_dir: e.relative_dir.clone(),
                    relative_path: e.relative_path.clone(),
                    path: e.path.clone(),
                    skill_id: e.skill_id.clone(),
                })
                .collect();
            entries.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
            collisions.push(NameCollisionDto {
                frontmatter_name: display_name,
                scope: "within_target".to_string(),
                affected_agents,
                entries,
            });
        }

        // 2. Across-agent-dir collisions: distinct project dirs read by the same agent
        //    (e.g. `.codex/skills/handoff` + `.agents/skills/handoff-2` both read by `codex`).
        if by_dir.len() >= 2 {
            let mut by_agent: BTreeMap<&str, Vec<&ActiveProjectEntry>> = BTreeMap::new();
            for entry in group {
                for reader in &entry.readers {
                    by_agent.entry(reader.as_str()).or_default().push(entry);
                }
            }

            let mut shared_agents: BTreeSet<String> = BTreeSet::new();
            let mut cross_entries_map: BTreeMap<String, NameCollisionEntryDto> = BTreeMap::new();
            for (agent, agent_entries) in by_agent {
                let distinct_dirs: BTreeSet<&str> = agent_entries
                    .iter()
                    .map(|e| e.relative_dir.as_str())
                    .collect();
                if distinct_dirs.len() < 2 {
                    continue;
                }
                shared_agents.insert(agent.to_string());
                for e in agent_entries {
                    cross_entries_map
                        .entry(e.path.clone())
                        .or_insert_with(|| NameCollisionEntryDto {
                            agent_group: e.agent_group.clone(),
                            relative_dir: e.relative_dir.clone(),
                            relative_path: e.relative_path.clone(),
                            path: e.path.clone(),
                            skill_id: e.skill_id.clone(),
                        });
                }
            }

            if !shared_agents.is_empty() && cross_entries_map.len() >= 2 {
                let mut entries: Vec<NameCollisionEntryDto> =
                    cross_entries_map.into_values().collect();
                entries.sort_by(|a, b| {
                    a.relative_dir
                        .cmp(&b.relative_dir)
                        .then_with(|| a.relative_path.cmp(&b.relative_path))
                });
                collisions.push(NameCollisionDto {
                    frontmatter_name: group[0].frontmatter_name.clone(),
                    scope: "across_agent_dirs".to_string(),
                    affected_agents: shared_agents.into_iter().collect(),
                    entries,
                });
            }
        }
    }

    collisions.sort_by(|a, b| {
        a.frontmatter_name
            .to_ascii_lowercase()
            .cmp(&b.frontmatter_name.to_ascii_lowercase())
            .then_with(|| a.scope.cmp(&b.scope))
    });
    collisions
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::central_repo::Scratch;
    use crate::core::skill_store::SkillTargetRecord;
    use crate::core::tool_adapters::{CustomToolDef, ToolCategory};
    use std::fs;

    fn write_skill(dir: &Path, frontmatter_name: &str, body: &str) {
        fs::create_dir_all(dir).unwrap();
        fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {frontmatter_name}\ndescription: test\n---\n{body}\n"),
        )
        .unwrap();
    }

    fn make_skill_record(id: &str, name: &str, central_path: &Path) -> SkillRecord {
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
            content_hash: Some(format!("hash-{id}")),
            enabled: true,
            created_at: 1,
            updated_at: 1,
            status: "ok".to_string(),
            update_status: "local_only".to_string(),
            last_checked_at: None,
            last_check_error: None,
        }
    }

    fn make_project_skill(
        path: &Path,
        dir_name: &str,
        frontmatter_name: &str,
        agent: &str,
        center_skill_id: Option<&str>,
        enabled: bool,
    ) -> ProjectSkillInfo {
        ProjectSkillInfo {
            name: frontmatter_name.to_string(),
            dir_name: dir_name.to_string(),
            relative_path: dir_name.to_string(),
            description: None,
            path: path.to_string_lossy().to_string(),
            files: vec!["SKILL.md".to_string()],
            enabled,
            agent: agent.to_string(),
            agent_display_name: agent.to_string(),
            tags: vec![],
            in_center: center_skill_id.is_some(),
            sync_status: if center_skill_id.is_some() {
                "in_sync".to_string()
            } else {
                "project_only".to_string()
            },
            center_skill_id: center_skill_id.map(str::to_string),
            deployment_id: None,
            exact_sync_state: None,
            can_convert_to_symlink: false,
            cannot_convert_reason: None,
            last_modified_at: Some(100),
            content_hash: None,
        }
    }

    #[test]
    fn detects_global_plus_project_overlap_for_shared_and_private_dirs() {
        let scratch = Scratch::new();
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();

        // Register custom `freehand` tool alongside built-in agents.
        let freehand_global = scratch.path().join("global/freehand/skills");
        let custom_tools = vec![CustomToolDef {
            key: "freehand".to_string(),
            display_name: "Freehand".to_string(),
            skills_dir: freehand_global.to_string_lossy().to_string(),
            project_relative_skills_dir: Some(".freehand/skills".to_string()),
            category: ToolCategory::Coding,
            icon: None,
        }];
        store
            .set_setting("custom_tools", &serde_json::to_string(&custom_tools).unwrap())
            .unwrap();

        let ux_center = scratch.path().join("center/ux-skill");
        let fh_center = scratch.path().join("center/fh-skill");
        write_skill(&ux_center, "ux-skill", "# ux");
        write_skill(&fh_center, "fh-skill", "# fh");

        let ux_skill = make_skill_record("s-ux", "ux-skill", &ux_center);
        let fh_skill = make_skill_record("s-fh", "fh-skill", &fh_center);
        store.insert_skill(&ux_skill).unwrap();
        store.insert_skill(&fh_skill).unwrap();

        // Global deployments: ux-skill in antigravity + codex, fh-skill in freehand.
        let global_ag = scratch.path().join("global/antigravity/skills/ux-skill");
        let global_codex = scratch.path().join("global/codex/skills/ux-skill");
        let global_fh = freehand_global.join("fh-skill");
        write_skill(&global_ag, "ux-skill", "# ux");
        write_skill(&global_codex, "ux-skill", "# ux");
        write_skill(&global_fh, "fh-skill", "# fh");

        store
            .insert_target(&SkillTargetRecord {
                id: "t-ag".to_string(),
                skill_id: "s-ux".to_string(),
                tool: "antigravity".to_string(),
                target_path: global_ag.to_string_lossy().to_string(),
                mode: "symlink".to_string(),
                status: "ok".to_string(),
                synced_at: Some(10),
                last_error: None,
                source_hash: None,
            })
            .unwrap();
        store
            .insert_target(&SkillTargetRecord {
                id: "t-codex".to_string(),
                skill_id: "s-ux".to_string(),
                tool: "codex".to_string(),
                target_path: global_codex.to_string_lossy().to_string(),
                mode: "symlink".to_string(),
                status: "ok".to_string(),
                synced_at: Some(10),
                last_error: None,
                source_hash: None,
            })
            .unwrap();
        store
            .insert_target(&SkillTargetRecord {
                id: "t-fh".to_string(),
                skill_id: "s-fh".to_string(),
                tool: "freehand".to_string(),
                target_path: global_fh.to_string_lossy().to_string(),
                mode: "copy".to_string(),
                status: "ok".to_string(),
                synced_at: Some(10),
                last_error: None,
                source_hash: None,
            })
            .unwrap();

        let repo = scratch.path().join("repo");
        let proj_ux = repo.join(".agents/skills/ux-skill");
        let proj_fh = repo.join(".freehand/skills/fh-skill");
        write_skill(&proj_ux, "ux-skill", "# ux");
        write_skill(&proj_fh, "fh-skill", "# fh");

        let project = ProjectRecord {
            id: "p-1".to_string(),
            name: "repo".to_string(),
            path: repo.to_string_lossy().to_string(),
            workspace_type: "project".to_string(),
            linked_agent_key: None,
            linked_agent_name: None,
            disabled_path: None,
            sort_order: 0,
            created_at: 1,
            updated_at: 1,
        };
        let project_skills = vec![
            make_project_skill(&proj_ux, "ux-skill", "ux-skill", "antigravity", Some("s-ux"), true),
            make_project_skill(&proj_fh, "fh-skill", "fh-skill", "freehand", Some("s-fh"), true),
        ];

        let diag = diagnose_project_skills(&store, &project, &project_skills, &[ux_skill, fh_skill])
            .unwrap();
        assert!(diag.name_collisions.is_empty());

        let overlapping_agents: Vec<&str> =
            diag.overlaps.iter().map(|o| o.agent_key.as_str()).collect();
        assert!(overlapping_agents.contains(&"antigravity"));
        assert!(overlapping_agents.contains(&"codex"));
        assert!(overlapping_agents.contains(&"freehand"));
        assert_eq!(diag.overlaps.len(), 3);
        assert!(diag.overlaps.iter().all(|o| o.match_reason == "same_skill"));
    }

    #[test]
    fn detects_same_frontmatter_name_collision_like_handoff_and_handoff_2() {
        let scratch = Scratch::new();
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();

        let repo = scratch.path().join("repo");
        let handoff_1 = repo.join(".claude/skills/handoff");
        let handoff_2 = repo.join(".claude/skills/handoff-2");
        let disabled_3 = repo.join(".claude/skills-disabled/handoff-3");
        write_skill(&handoff_1, "handoff", "# one");
        write_skill(&handoff_2, "handoff", "# two");
        write_skill(&disabled_3, "handoff", "# disabled");

        let project = ProjectRecord {
            id: "p-1".to_string(),
            name: "repo".to_string(),
            path: repo.to_string_lossy().to_string(),
            workspace_type: "project".to_string(),
            linked_agent_key: None,
            linked_agent_name: None,
            disabled_path: None,
            sort_order: 0,
            created_at: 1,
            updated_at: 1,
        };
        let project_skills = vec![
            make_project_skill(&handoff_1, "handoff", "handoff", "claude_code", None, true),
            make_project_skill(&handoff_2, "handoff-2", "handoff", "claude_code", None, true),
            make_project_skill(&disabled_3, "handoff-3", "handoff", "claude_code", None, false),
        ];

        let diag = diagnose_project_skills(&store, &project, &project_skills, &[]).unwrap();
        assert!(diag.overlaps.is_empty());
        assert_eq!(diag.name_collisions.len(), 1);
        let collision = &diag.name_collisions[0];
        assert_eq!(collision.frontmatter_name, "handoff");
        assert_eq!(collision.scope, "within_target");
        assert_eq!(collision.affected_agents, vec!["claude_code".to_string()]);
        let rels: Vec<&str> = collision
            .entries
            .iter()
            .map(|e| e.relative_path.as_str())
            .collect();
        assert_eq!(rels, vec!["handoff", "handoff-2"]);
    }

    #[test]
    fn r1_agy4_shared_global_roots_report_both_readers_and_skip_self_overlap() {
        let scratch = Scratch::new();
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();

        let shared_center = scratch.path().join("center/shared-skill");
        write_skill(&shared_center, "shared-skill", "# shared");
        let shared_skill = make_skill_record("s-shared", "shared-skill", &shared_center);
        store.insert_skill(&shared_skill).unwrap();

        // Deploy globally to BOTH `cline` and `warp` at the exact same `~/.agents/skills/shared-skill`.
        let shared_global_root = scratch.path().join("home/.agents/skills");
        let shared_global_skill = shared_global_root.join("shared-skill");
        write_skill(&shared_global_skill, "shared-skill", "# shared");
        for (id, tool) in [("t-cline", "cline"), ("t-warp", "warp")] {
            store
                .insert_target(&SkillTargetRecord {
                    id: id.to_string(),
                    skill_id: "s-shared".to_string(),
                    tool: tool.to_string(),
                    target_path: shared_global_skill.to_string_lossy().to_string(),
                    mode: "symlink".to_string(),
                    status: "ok".to_string(),
                    synced_at: Some(10),
                    last_error: None,
                    source_hash: None,
                })
                .unwrap();
        }

        // Project copy in `.agents/skills/shared-skill` must report BOTH `cline` AND `warp`.
        let repo = scratch.path().join("repo");
        let proj_skill = repo.join(".agents/skills/shared-skill");
        write_skill(&proj_skill, "shared-skill", "# shared");
        let project = ProjectRecord {
            id: "p-shared".to_string(),
            name: "repo".to_string(),
            path: repo.to_string_lossy().to_string(),
            workspace_type: "project".to_string(),
            linked_agent_key: None,
            linked_agent_name: None,
            disabled_path: None,
            sort_order: 0,
            created_at: 1,
            updated_at: 1,
        };
        let diag = diagnose_project_skills(
            &store,
            &project,
            &[make_project_skill(
                &proj_skill,
                "shared-skill",
                "shared-skill",
                "antigravity",
                Some("s-shared"),
                true,
            )],
            std::slice::from_ref(&shared_skill),
        )
        .unwrap();
        let agents: Vec<&str> = diag.overlaps.iter().map(|o| o.agent_key.as_str()).collect();
        assert!(agents.contains(&"cline"), "expected cline overlap, got {agents:?}");
        assert!(agents.contains(&"warp"), "expected warp overlap, got {agents:?}");

        // Linked workspace pointing directly at `shared_global_root` must NOT report self-overlaps.
        let linked = ProjectRecord {
            id: "p-linked".to_string(),
            name: "Cline Global".to_string(),
            path: shared_global_root.to_string_lossy().to_string(),
            workspace_type: "linked".to_string(),
            linked_agent_key: Some("cline".to_string()),
            linked_agent_name: Some("Cline Global".to_string()),
            disabled_path: None,
            sort_order: 1,
            created_at: 2,
            updated_at: 2,
        };
        let linked_diag = diagnose_project_skills(
            &store,
            &linked,
            &[make_project_skill(
                &shared_global_skill,
                "shared-skill",
                "shared-skill",
                "cline",
                Some("s-shared"),
                true,
            )],
            &[shared_skill],
        )
        .unwrap();
        assert!(
            linked_diag.overlaps.is_empty(),
            "linked workspace pointing at global root must not self-overlap: {:?}",
            linked_diag.overlaps
        );
    }

    #[test]
    fn r1_codex19_excludes_inactive_global_reads_live_frontmatter_and_catches_batch_collisions() {
        let scratch = Scratch::new();
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();

        let center_a = scratch.path().join("center/handoff");
        let center_b = scratch.path().join("center/handoff-2");
        let center_g = scratch.path().join("center/global-orig");
        write_skill(&center_a, "handoff", "# A");
        write_skill(&center_b, "handoff", "# B");
        write_skill(&center_g, "global-orig", "# G");

        let skill_a = make_skill_record("s-a", "handoff", &center_a);
        let skill_b = make_skill_record("s-b", "handoff-2", &center_b);
        let skill_g = make_skill_record("s-g", "global-orig", &center_g);
        store.insert_skill(&skill_a).unwrap();
        store.insert_skill(&skill_b).unwrap();
        store.insert_skill(&skill_g).unwrap();

        // 1. Inactive global deployment (missing on disk) must NOT trigger overlap warnings.
        let missing_global = scratch.path().join("global/claude/skills/handoff");
        store
            .insert_target(&SkillTargetRecord {
                id: "t-missing".to_string(),
                skill_id: "s-a".to_string(),
                tool: "claude_code".to_string(),
                target_path: missing_global.to_string_lossy().to_string(),
                mode: "copy".to_string(),
                status: "ok".to_string(),
                synced_at: Some(10),
                last_error: None,
                source_hash: None,
            })
            .unwrap();

        // 2. Active global copy independently renamed on disk to `name: handoff` (while central is `global-orig`).
        let live_renamed_global = scratch.path().join("global/cursor/skills/global-orig");
        write_skill(&live_renamed_global, "handoff", "# Renamed live on disk");
        store
            .insert_target(&SkillTargetRecord {
                id: "t-live-renamed".to_string(),
                skill_id: "s-g".to_string(),
                tool: "cursor".to_string(),
                target_path: live_renamed_global.to_string_lossy().to_string(),
                mode: "copy".to_string(),
                status: "ok".to_string(),
                synced_at: Some(10),
                last_error: None,
                source_hash: None,
            })
            .unwrap();

        let repo = scratch.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        let project = ProjectRecord {
            id: "p-1".to_string(),
            name: "repo".to_string(),
            path: repo.to_string_lossy().to_string(),
            workspace_type: "project".to_string(),
            linked_agent_key: None,
            linked_agent_name: None,
            disabled_path: None,
            sort_order: 0,
            created_at: 1,
            updated_at: 1,
        };
        let adapters = tool_adapters::all_tool_adapters(&store);
        let all_deployments = store.list_all_skill_deployment_projections().unwrap();
        let all_managed = vec![skill_a.clone(), skill_b.clone(), skill_g.clone()];

        // 3. Batch plan deploying `handoff` + `handoff-2` together to `.claude/skills`:
        //    - NO global overlap (claude global is missing on disk).
        //    - BOTH entries get frontmatter name collision warnings against each other!
        let target_a = repo.join(".claude/skills/handoff").to_string_lossy().to_string();
        let target_b = repo.join(".claude/skills/handoff-2").to_string_lossy().to_string();
        let batch_warnings = diagnose_planned_deploy_batch(
            &project,
            &[],
            &all_managed,
            &adapters,
            &all_deployments,
            &[
                PlannedDeployCandidate {
                    skill: &skill_a,
                    agent_group: "claude_code",
                    relative_dir: ".claude/skills",
                    relative_path: "handoff",
                    target_path: &target_a,
                },
                PlannedDeployCandidate {
                    skill: &skill_b,
                    agent_group: "claude_code",
                    relative_dir: ".claude/skills",
                    relative_path: "handoff-2",
                    target_path: &target_b,
                },
            ],
        );
        assert_eq!(batch_warnings.len(), 2);
        assert!(
            !batch_warnings[0].iter().any(|w| w.contains("Global + project overlap")),
            "missing global path must not trigger overlap: {:?}",
            batch_warnings[0]
        );
        assert!(
            batch_warnings[0]
                .iter()
                .any(|w| w.contains("Frontmatter name collision") && w.contains("handoff-2")),
            "first batch item must warn about second: {:?}",
            batch_warnings[0]
        );
        assert!(
            batch_warnings[1]
                .iter()
                .any(|w| w.contains("Frontmatter name collision") && w.contains("handoff")),
            "second batch item must warn about first: {:?}",
            batch_warnings[1]
        );

        // 4. Planning `skill_a` (`name: handoff`) for `cursor` detects the cross-scope
        //    frontmatter collision with `skill_g`'s live-renamed global copy!
        let cursor_target = repo.join(".cursor/skills/handoff").to_string_lossy().to_string();
        let cursor_warnings = diagnose_planned_deploy_batch(
            &project,
            &[],
            &all_managed,
            &adapters,
            &all_deployments,
            &[PlannedDeployCandidate {
                skill: &skill_a,
                agent_group: "cursor",
                relative_dir: ".cursor/skills",
                relative_path: "handoff",
                target_path: &cursor_target,
            }],
        );
        assert!(
            cursor_warnings[0]
                .iter()
                .any(|w| w.contains("Cross-scope frontmatter name collision") && w.contains("cursor")),
            "expected cross-scope collision from live-renamed global copy: {:?}",
            cursor_warnings[0]
        );
    }

    #[test]
    fn r2_m7_disabled_global_targets_do_not_produce_overlap_warnings() {
        let scratch = Scratch::new();
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();

        let center = scratch.path().join("center/shared-skill");
        write_skill(&center, "shared-skill", "# Shared");
        let skill = make_skill_record("s-shared", "shared-skill", &center);
        store.insert_skill(&skill).unwrap();

        let shared_global_root = scratch.path().join("home/.agents/skills");
        let shared_global_skill = shared_global_root.join("shared-skill");
        write_skill(&shared_global_skill, "shared-skill", "# Shared");
        for (id, tool) in [("t-cline", "cline"), ("t-warp", "warp")] {
            store
                .insert_target(&SkillTargetRecord {
                    id: id.to_string(),
                    skill_id: "s-shared".to_string(),
                    tool: tool.to_string(),
                    target_path: shared_global_skill.to_string_lossy().to_string(),
                    mode: "copy".to_string(),
                    status: "ok".to_string(),
                    synced_at: Some(10),
                    last_error: None,
                    source_hash: None,
                })
                .unwrap();
        }

        // Disable both parent `deployment_targets` while leaving child `deployments.enabled = 1`.
        for target_id in ["global:cline", "global:warp"] {
            let mut target = store.get_deployment_target(target_id).unwrap().unwrap();
            target.enabled = false;
            store.upsert_deployment_target(&target).unwrap();
        }

        let repo = scratch.path().join("repo");
        let proj_skill = repo.join(".agents/skills/shared-skill");
        write_skill(&proj_skill, "shared-skill", "# Shared");
        let project = ProjectRecord {
            id: "p-m7".to_string(),
            name: "repo".to_string(),
            path: repo.to_string_lossy().to_string(),
            workspace_type: "project".to_string(),
            linked_agent_key: None,
            linked_agent_name: None,
            disabled_path: None,
            sort_order: 0,
            created_at: 1,
            updated_at: 1,
        };

        let diag = diagnose_project_skills(
            &store,
            &project,
            &[make_project_skill(
                &proj_skill,
                "shared-skill",
                "shared-skill",
                "antigravity",
                Some("s-shared"),
                true,
            )],
            std::slice::from_ref(&skill),
        )
        .unwrap();
        assert!(
            diag.overlaps.is_empty(),
            "disabled global targets must not produce active overlap warnings: {:?}",
            diag.overlaps
        );
    }

    #[test]
    fn r2_m10_shared_global_root_single_physical_install_warns_all_enabled_readers() {
        let scratch = Scratch::new();
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();

        let center = scratch.path().join("center/shared-skill");
        write_skill(&center, "shared-skill", "# Shared");
        let skill = make_skill_record("s-shared", "shared-skill", &center);
        store.insert_skill(&skill).unwrap();

        // Configure BOTH `cline` and `warp` on the same physical global directory,
        // but place ONLY ONE tracked `cline` deployment row there (no `warp` row).
        let shared_global_root = scratch.path().join("home/.agents/skills");
        let shared_global_skill = shared_global_root.join("shared-skill");
        write_skill(&shared_global_skill, "shared-skill", "# Shared");
        store
            .set_setting(
                "custom_tool_paths",
                &serde_json::json!({
                    "cline": shared_global_root,
                    "warp": shared_global_root,
                })
                .to_string(),
            )
            .unwrap();
        store
            .insert_target(&SkillTargetRecord {
                id: "t-cline-only".to_string(),
                skill_id: "s-shared".to_string(),
                tool: "cline".to_string(),
                target_path: shared_global_skill.to_string_lossy().to_string(),
                mode: "copy".to_string(),
                status: "ok".to_string(),
                synced_at: Some(10),
                last_error: None,
                source_hash: None,
            })
            .unwrap();

        let repo = scratch.path().join("repo");
        let proj_skill = repo.join(".agents/skills/shared-skill");
        write_skill(&proj_skill, "shared-skill", "# Shared");
        let project = ProjectRecord {
            id: "p-m10".to_string(),
            name: "repo".to_string(),
            path: repo.to_string_lossy().to_string(),
            workspace_type: "project".to_string(),
            linked_agent_key: None,
            linked_agent_name: None,
            disabled_path: None,
            sort_order: 0,
            created_at: 1,
            updated_at: 1,
        };

        let diag = diagnose_project_skills(
            &store,
            &project,
            &[make_project_skill(
                &proj_skill,
                "shared-skill",
                "shared-skill",
                "antigravity",
                Some("s-shared"),
                true,
            )],
            std::slice::from_ref(&skill),
        )
        .unwrap();
        let agents: Vec<&str> = diag.overlaps.iter().map(|o| o.agent_key.as_str()).collect();
        assert!(
            agents.contains(&"cline"),
            "expected owning reader cline in overlaps, got {agents:?}"
        );
        assert!(
            agents.contains(&"warp"),
            "expected shared-root enabled reader warp in overlaps, got {agents:?}"
        );

        // Self-overlap suppression still holds when a linked workspace points directly at `shared_global_root`.
        let linked = ProjectRecord {
            id: "p-m10-linked".to_string(),
            name: "Shared Global".to_string(),
            path: shared_global_root.to_string_lossy().to_string(),
            workspace_type: "linked".to_string(),
            linked_agent_key: Some("warp".to_string()),
            linked_agent_name: Some("Shared Global".to_string()),
            disabled_path: None,
            sort_order: 1,
            created_at: 2,
            updated_at: 2,
        };
        let linked_diag = diagnose_project_skills(
            &store,
            &linked,
            &[make_project_skill(
                &shared_global_skill,
                "shared-skill",
                "shared-skill",
                "warp",
                Some("s-shared"),
                true,
            )],
            std::slice::from_ref(&skill),
        )
        .unwrap();
        assert!(
            linked_diag.overlaps.is_empty(),
            "linked workspace at shared global root must not self-overlap: {:?}",
            linked_diag.overlaps
        );

        // Disabling `warp`'s global target removes `warp` from overlap warnings while keeping `cline`.
        store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: "global:warp".to_string(),
                kind: TargetKind::GlobalAgent,
                agent_key: "warp".to_string(),
                instance_key: None,
                project_id: None,
                display_name: "Warp".to_string(),
                skills_dir: shared_global_root.to_string_lossy().to_string(),
                disabled_dir: None,
                recursive_scan: false,
                sync_mode_override: None,
                auto_link_identical: false,
                discovery_source: "builtin".to_string(),
                enabled: false,
                hidden: false,
                created_at: 1,
                updated_at: 2,
            })
            .unwrap();
        let after_disable = diagnose_project_skills(
            &store,
            &project,
            &[make_project_skill(
                &proj_skill,
                "shared-skill",
                "shared-skill",
                "antigravity",
                Some("s-shared"),
                true,
            )],
            &[skill],
        )
        .unwrap();
        let after_agents: Vec<&str> = after_disable
            .overlaps
            .iter()
            .map(|o| o.agent_key.as_str())
            .collect();
        assert!(after_agents.contains(&"cline"));
        assert!(
            !after_agents.contains(&"warp"),
            "disabled shared-root reader must not receive overlap warnings: {after_agents:?}"
        );
    }

    #[test]
    fn r2_signoff_m10_disabling_tracked_owner_still_warns_enabled_shared_reader() {
        let scratch = Scratch::new();
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();

        let center = scratch.path().join("center/shared-skill");
        write_skill(&center, "shared-skill", "# Shared");
        let skill = make_skill_record("s-shared", "shared-skill", &center);
        store.insert_skill(&skill).unwrap();

        // Both `cline` and `warp` share the same global root, with ONLY ONE tracked
        // `cline` deployment row and a valid skill on disk.
        let shared_global_root = scratch.path().join("home/.agents/skills");
        let shared_global_skill = shared_global_root.join("shared-skill");
        write_skill(&shared_global_skill, "shared-skill", "# Shared");
        store
            .set_setting(
                "custom_tool_paths",
                &serde_json::json!({
                    "cline": shared_global_root,
                    "warp": shared_global_root,
                })
                .to_string(),
            )
            .unwrap();
        store
            .insert_target(&SkillTargetRecord {
                id: "t-cline-owner".to_string(),
                skill_id: "s-shared".to_string(),
                tool: "cline".to_string(),
                target_path: shared_global_skill.to_string_lossy().to_string(),
                mode: "copy".to_string(),
                status: "ok".to_string(),
                synced_at: Some(10),
                last_error: None,
                source_hash: None,
            })
            .unwrap();

        // Disable ONLY the owning `global:cline` parent target while leaving `warp` enabled.
        let mut cline_target = store.get_deployment_target("global:cline").unwrap().unwrap();
        cline_target.enabled = false;
        store.upsert_deployment_target(&cline_target).unwrap();

        let repo = scratch.path().join("repo");
        let proj_skill = repo.join(".agents/skills/shared-skill");
        write_skill(&proj_skill, "shared-skill", "# Shared");
        let project = ProjectRecord {
            id: "p-m10-owner-disabled".to_string(),
            name: "repo".to_string(),
            path: repo.to_string_lossy().to_string(),
            workspace_type: "project".to_string(),
            linked_agent_key: None,
            linked_agent_name: None,
            disabled_path: None,
            sort_order: 0,
            created_at: 1,
            updated_at: 1,
        };

        let diag = diagnose_project_skills(
            &store,
            &project,
            &[make_project_skill(
                &proj_skill,
                "shared-skill",
                "shared-skill",
                "antigravity",
                Some("s-shared"),
                true,
            )],
            std::slice::from_ref(&skill),
        )
        .unwrap();
        let agents: Vec<&str> = diag.overlaps.iter().map(|o| o.agent_key.as_str()).collect();
        assert!(
            !agents.contains(&"cline"),
            "disabled owning reader cline must be omitted, got {agents:?}"
        );
        assert!(
            agents.contains(&"warp"),
            "enabled shared reader warp must still receive overlap warning, got {agents:?}"
        );

        // Disabling `warp` as well removes ALL overlap warnings (M7).
        store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: "global:warp".to_string(),
                kind: TargetKind::GlobalAgent,
                agent_key: "warp".to_string(),
                instance_key: None,
                project_id: None,
                display_name: "Warp".to_string(),
                skills_dir: shared_global_root.to_string_lossy().to_string(),
                disabled_dir: None,
                recursive_scan: false,
                sync_mode_override: None,
                auto_link_identical: false,
                discovery_source: "builtin".to_string(),
                enabled: false,
                hidden: false,
                created_at: 1,
                updated_at: 2,
            })
            .unwrap();
        let both_disabled = diagnose_project_skills(
            &store,
            &project,
            &[make_project_skill(
                &proj_skill,
                "shared-skill",
                "shared-skill",
                "antigravity",
                Some("s-shared"),
                true,
            )],
            &[skill],
        )
        .unwrap();
        assert!(
            both_disabled.overlaps.is_empty(),
            "both readers disabled must produce zero overlap warnings: {:?}",
            both_disabled.overlaps
        );
    }
}
