//! Skill identity & frontmatter `name:` collision auditor (`B-11` / `F21`).
//!
//! Compares `SKILL.md` frontmatter `name:` against folder slug across the
//! managed library and deployment targets so `-2` duplicate pairs (`handoff` /
//! `handoff-2`, `pr` / `pr-2`, `research` / `research-2`) and silent target
//! name collisions surface as structured, non-blocking warnings before deploy.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use unicode_normalization::UnicodeNormalization;

use crate::core::agent_surfaces::{self, SurfaceRootKind};
use crate::core::error::AppError;
use crate::core::scanner;
use crate::core::skill_metadata;
use crate::core::skill_store::{SkillRecord, SkillStore};
use crate::core::sync_engine;
use crate::core::target_registry::hermes_profiles;
use crate::core::target_registry::{self, DeploymentRecord, DeploymentTargetRecord};
use crate::core::target_sync::safety;
use crate::core::tool_service;

const NON_DOT_SKIP_DIRS: &[&str] = &["node_modules", "__pycache__", "venv"];
const MAX_LINK_HOPS: usize = 16;

/// One managed skill participating in a library-wide frontmatter `name:` collision group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrontmatterCollisionMemberDto {
    pub skill_id: String,
    pub name: String,
    pub folder_slug: String,
    pub frontmatter_name: String,
    pub central_path: String,
    pub active_deployment_count: usize,
}

/// Group of two or more managed skills sharing the same normalized frontmatter `name:`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrontmatterCollisionGroupDto {
    pub frontmatter_name: String,
    pub normalized_key: String,
    pub members: Vec<FrontmatterCollisionMemberDto>,
}

/// Managed skill whose `SKILL.md` frontmatter `name:` differs from its library folder slug.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlugNameMismatchDto {
    pub skill_id: String,
    pub name: String,
    pub folder_slug: String,
    pub frontmatter_name: String,
    pub central_path: String,
    pub collides_with_skill_ids: Vec<String>,
}

/// Library-wide skill identity audit report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryIdentityReportDto {
    pub total_skills_scanned: usize,
    pub duplicate_frontmatter_groups: Vec<FrontmatterCollisionGroupDto>,
    pub slug_name_mismatches: Vec<SlugNameMismatchDto>,
}

/// Non-blocking pre-deploy warning when another active skill on the target shares
/// the candidate skill's normalized frontmatter `name:` at a different slot or skill ID.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdentityCollisionWarningDto {
    pub frontmatter_name: String,
    pub normalized_key: String,
    pub target_id: String,
    pub candidate_skill_id: String,
    pub candidate_relative_path: String,
    pub colliding_relative_path: String,
    pub colliding_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub colliding_skill_id: Option<String>,
    /// `"tracked_deployment"` or `"unmanaged_live_entry"`.
    pub colliding_source: String,
    pub message: String,
}

struct ResolvedSkillIdentity {
    skill_id: String,
    record_name: String,
    folder_slug: String,
    frontmatter_name: String,
    from_frontmatter: bool,
    normalized_key: String,
    central_path: String,
    active_deployment_count: usize,
}

/// Projected successful addition inside an in-progress `batch_deploy_to_target`
/// dry-run so later batch members see earlier members' slot occupancy and
/// frontmatter `name:` collisions identically to live execution (`CODEX-W8-W1-13`).
#[derive(Debug, Clone)]
pub(crate) struct ProjectedBatchEntry {
    pub skill_id: String,
    pub frontmatter_name: String,
    pub normalized_key: String,
    pub relative_path: String,
    pub target_path: String,
}

/// Canonical case-folded Unicode NFC comparison key for frontmatter `name:` matching.
pub fn normalize_identity_key(name: &str) -> String {
    let nfc: String = name.trim().nfc().collect();
    caseless::default_case_fold_str(&nfc)
}

/// Extract the folder basename from a path string purely lexically, falling back
/// to `fallback` only when the path has no leaf segment (`AGY-W8-W1-11`).
pub fn folder_slug_from_path(path: &str, fallback: &str) -> String {
    let trimmed_path = path.trim();
    if let Some(leaf) = trimmed_path
        .rsplit(['/', '\\'])
        .map(str::trim)
        .find(|seg| !seg.is_empty())
    {
        let bytes = leaf.as_bytes();
        let is_bare_drive = bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
        if !is_bare_drive {
            return leaf.to_string();
        }
    }
    fallback.trim().to_string()
}

/// Non-waking directory-entry inspection result for guarded traversal (`AGY-W8-W1-4`,
/// `CODEX-W8-W1-10`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SafeEntryResolution {
    /// Real directory on disk (not a symlink or Windows junction).
    RealDir,
    /// Symlink or junction whose entire link chain (<= `MAX_LINK_HOPS`) was
    /// verified free of stopped WSL distros and resolved to an existing directory.
    SafeLinkToDir { resolved: PathBuf },
    /// Non-directory, absent, dangling link, cycle, or points into a stopped WSL distro.
    Skip,
}

fn is_link_entry(path: &Path) -> Option<bool> {
    match sync_engine::entry_kind(path) {
        Ok(sync_engine::EntryKind::Absent) => None,
        Ok(sync_engine::EntryKind::Symlink | sync_engine::EntryKind::Junction) => Some(true),
        Ok(sync_engine::EntryKind::Other) => std::fs::symlink_metadata(path)
            .ok()
            .map(|m| m.file_type().is_symlink()),
        Err(_) => None,
    }
}

/// Follow up to `MAX_LINK_HOPS` link hops starting at `link_path`.
/// Returns `Err(())` if any hop points into a stopped WSL distro, or
/// `Ok(Some(resolved))` if the chain resolves to a non-link path, or
/// `Ok(None)` if broken/cyclic/exceeds hops.
fn follow_link_hops_non_waking(link_path: &Path, depth: usize) -> Result<Option<PathBuf>, ()> {
    if depth >= MAX_LINK_HOPS {
        return Ok(None);
    }
    let mut current = link_path.to_path_buf();
    let mut visited: HashSet<PathBuf> = HashSet::new();
    for _ in 0..MAX_LINK_HOPS {
        if !visited.insert(current.clone()) {
            return Ok(None);
        }
        let Ok(raw_target) = std::fs::read_link(&current) else {
            return Ok(None);
        };
        if hermes_profiles::is_stopped_wsl_path(&raw_target.to_string_lossy()).is_some() {
            return Err(());
        }
        let next = if raw_target.is_absolute() {
            raw_target
        } else {
            current
                .parent()
                .unwrap_or_else(|| Path::new(""))
                .join(raw_target)
        };
        if hermes_profiles::is_stopped_wsl_path(&next.to_string_lossy()).is_some() {
            return Err(());
        }
        // Walk ancestors of `next` (excluding `next` itself) if they might traverse a link to stopped WSL.
        if let Some(parent) = next.parent() {
            if parent != current.parent().unwrap_or_else(|| Path::new(""))
                && path_ancestors_hit_stopped_wsl(parent, depth + 1)
            {
                return Err(());
            }
        }
        match is_link_entry(&next) {
            Some(true) => {
                current = next;
            }
            Some(false) => return Ok(Some(next)),
            None => return Ok(None),
        }
    }
    Ok(None)
}

fn path_ancestors_hit_stopped_wsl(path: &Path, depth: usize) -> bool {
    if depth >= MAX_LINK_HOPS {
        return false;
    }
    if hermes_profiles::is_stopped_wsl_path(&path.to_string_lossy()).is_some() {
        return true;
    }
    let mut cursor = PathBuf::new();
    for comp in path.components() {
        match comp {
            std::path::Component::Prefix(p) => cursor.push(p.as_os_str()),
            std::path::Component::RootDir => cursor.push(comp.as_os_str()),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                cursor.pop();
            }
            std::path::Component::Normal(seg) => {
                cursor.push(seg);
                if hermes_profiles::is_stopped_wsl_path(&cursor.to_string_lossy()).is_some() {
                    return true;
                }
                match is_link_entry(&cursor) {
                    Some(true) => match follow_link_hops_non_waking(&cursor, depth + 1) {
                        Err(()) => return true,
                        Ok(Some(resolved)) => cursor = resolved,
                        Ok(None) => return false,
                    },
                    Some(false) => {}
                    None => return false,
                }
            }
        }
    }
    false
}

/// Returns `true` when `path` itself or any ancestor/symlink/junction hop
/// reachable from `path` (up to `MAX_LINK_HOPS`) points into a stopped WSL
/// distribution. Performs zero `metadata()` / `canonicalize()` calls on stopped
/// WSL paths.
pub(crate) fn path_points_into_stopped_wsl(path: &Path) -> bool {
    path_ancestors_hit_stopped_wsl(path, 0)
}

/// Inspect a directory entry hop-by-hop without calling `metadata()` / `is_dir()`
/// on any stopped WSL path (`AGY-W8-W1-4`, `CODEX-W8-W1-10`).
pub(crate) fn inspect_dir_entry_non_waking(path: &Path) -> SafeEntryResolution {
    if hermes_profiles::is_stopped_wsl_path(&path.to_string_lossy()).is_some() {
        return SafeEntryResolution::Skip;
    }

    match is_link_entry(path) {
        None => SafeEntryResolution::Skip,
        Some(false) => {
            let is_dir = std::fs::symlink_metadata(path)
                .map(|m| m.file_type().is_dir())
                .unwrap_or(false);
            if is_dir {
                SafeEntryResolution::RealDir
            } else {
                SafeEntryResolution::Skip
            }
        }
        Some(true) => match follow_link_hops_non_waking(path, 0) {
            Ok(Some(resolved)) => {
                let is_dir = std::fs::symlink_metadata(&resolved)
                    .map(|m| m.file_type().is_dir())
                    .unwrap_or(false);
                if is_dir {
                    SafeEntryResolution::SafeLinkToDir { resolved }
                } else {
                    SafeEntryResolution::Skip
                }
            }
            Ok(None) | Err(()) => SafeEntryResolution::Skip,
        },
    }
}

/// Normalize a directory path for physical root comparisons without waking
/// stopped WSL distros (`//wsl$/` and `//wsl.localhost/` map to one key, and
/// WSL distro names fold ASCII-lowercase while preserving Linux subpath case).
pub(crate) fn canonical_wsl_or_local_dir_key(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if target_registry::is_wsl_unc_path(trimmed) {
        return canonical_wsl_lexical_key(trimmed);
    }
    let path = Path::new(trimmed);
    if !path_points_into_stopped_wsl(path) {
        if let Ok(canon) = dunce::canonicalize(path) {
            return target_registry::normalize_platform_dir_key(&canon.to_string_lossy());
        }
    }
    target_registry::normalize_platform_dir_key(trimmed)
}

pub(crate) fn canonical_wsl_lexical_key(raw: &str) -> String {
    let norm = target_registry::normalize_platform_dir_key(raw);
    let rest = norm
        .strip_prefix("//wsl.localhost/")
        .or_else(|| norm.strip_prefix("//wsl$/"));
    let Some(rest) = rest else {
        return norm;
    };
    let mut parts = rest.splitn(2, '/');
    let distro = parts.next().unwrap_or("").to_ascii_lowercase();
    match parts.next() {
        Some(tail) if !tail.is_empty() => format!("//wsl.localhost/{distro}/{tail}"),
        _ => format!("//wsl.localhost/{distro}"),
    }
}

/// Physical directory-entry key (`(canonical_or_lexical_parent, folded_leaf)`)
/// that never follows the leaf symlink and never touches stopped WSL paths.
pub(crate) fn physical_entry_key(path: &Path, parent_memo: &mut HashMap<PathBuf, String>) -> String {
    let raw = path.to_string_lossy();
    if target_registry::is_wsl_unc_path(&raw) {
        return canonical_wsl_lexical_key(&raw);
    }
    let (Some(parent), Some(leaf_os)) = (path.parent(), path.file_name()) else {
        return canonical_wsl_or_local_dir_key(&raw);
    };
    let parent_key = match parent_memo.get(parent) {
        Some(cached) => cached.clone(),
        None => {
            let key = canonical_wsl_or_local_dir_key(&parent.to_string_lossy());
            parent_memo.insert(parent.to_path_buf(), key.clone());
            key
        }
    };
    let leaf = leaf_os.to_string_lossy();
    let ci = target_registry::dir_uses_case_insensitive_fs(&parent.to_string_lossy());
    let folded_leaf = target_registry::fold_relative_path_for_fs(&leaf, ci);
    format!("{parent_key}/{folded_leaf}")
}

/// Resolve a skill directory's trimmed frontmatter `name:` if present, falling
/// back to `fallback` when `SKILL.md` is absent, unreadable, or lacks `name:`.
///
/// Returns `(resolved_name, came_from_frontmatter)`.
pub fn resolve_dir_frontmatter_name(dir: &Path, fallback: &str) -> (String, bool) {
    if let Some(raw_name) = skill_metadata::parse_skill_md(dir).name {
        let trimmed = raw_name.trim();
        if !trimmed.is_empty() {
            return (trimmed.to_string(), true);
        }
    }
    (fallback.trim().to_string(), false)
}

fn resolve_managed_skill_identity(
    skill: &SkillRecord,
    active_deployment_count: usize,
) -> ResolvedSkillIdentity {
    let folder_slug = folder_slug_from_path(&skill.central_path, &skill.name);
    let fallback = if folder_slug.is_empty() {
        skill.name.as_str()
    } else {
        folder_slug.as_str()
    };
    let (frontmatter_name, from_frontmatter) =
        resolve_dir_frontmatter_name(Path::new(&skill.central_path), fallback);
    let normalized_key = normalize_identity_key(&frontmatter_name);

    ResolvedSkillIdentity {
        skill_id: skill.id.clone(),
        record_name: skill.name.clone(),
        folder_slug,
        frontmatter_name,
        from_frontmatter,
        normalized_key,
        central_path: skill.central_path.clone(),
        active_deployment_count,
    }
}

/// Audit all managed skills in `store` for same-frontmatter-name collision groups
/// and folder-slug vs frontmatter `name:` mismatches.
pub fn audit_library_identity(store: &SkillStore) -> Result<LibraryIdentityReportDto, AppError> {
    let skills = store.get_all_skills().map_err(AppError::db)?;
    let projections = store
        .list_all_skill_deployment_projections()
        .map_err(AppError::db)?;

    let mut active_counts: HashMap<String, usize> = HashMap::new();
    for proj in projections {
        if proj.is_effectively_enabled() {
            *active_counts.entry(proj.skill_id).or_default() += 1;
        }
    }

    let mut resolved: Vec<ResolvedSkillIdentity> = skills
        .iter()
        .map(|skill| {
            let count = active_counts.get(&skill.id).copied().unwrap_or(0);
            resolve_managed_skill_identity(skill, count)
        })
        .collect();
    resolved.sort_by(|a, b| {
        a.folder_slug
            .cmp(&b.folder_slug)
            .then_with(|| a.skill_id.cmp(&b.skill_id))
    });

    let mut by_key: BTreeMap<String, Vec<&ResolvedSkillIdentity>> = BTreeMap::new();
    for item in &resolved {
        if item.normalized_key.is_empty() {
            continue;
        }
        by_key
            .entry(item.normalized_key.clone())
            .or_default()
            .push(item);
    }

    let mut duplicate_frontmatter_groups = Vec::new();
    for (normalized_key, group) in &by_key {
        if group.len() < 2 {
            continue;
        }
        let canonical_name = group[0].frontmatter_name.clone();
        let members = group
            .iter()
            .map(|item| FrontmatterCollisionMemberDto {
                skill_id: item.skill_id.clone(),
                name: item.record_name.clone(),
                folder_slug: item.folder_slug.clone(),
                frontmatter_name: item.frontmatter_name.clone(),
                central_path: item.central_path.clone(),
                active_deployment_count: item.active_deployment_count,
            })
            .collect();
        duplicate_frontmatter_groups.push(FrontmatterCollisionGroupDto {
            frontmatter_name: canonical_name,
            normalized_key: normalized_key.clone(),
            members,
        });
    }

    let mut slug_name_mismatches = Vec::new();
    for item in &resolved {
        if !item.from_frontmatter || item.folder_slug == item.frontmatter_name {
            continue;
        }
        let collides_with_skill_ids = by_key
            .get(&item.normalized_key)
            .map(|group| {
                group
                    .iter()
                    .filter(|other| other.skill_id != item.skill_id)
                    .map(|other| other.skill_id.clone())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        slug_name_mismatches.push(SlugNameMismatchDto {
            skill_id: item.skill_id.clone(),
            name: item.record_name.clone(),
            folder_slug: item.folder_slug.clone(),
            frontmatter_name: item.frontmatter_name.clone(),
            central_path: item.central_path.clone(),
            collides_with_skill_ids,
        });
    }

    Ok(LibraryIdentityReportDto {
        total_skills_scanned: resolved.len(),
        duplicate_frontmatter_groups,
        slug_name_mismatches,
    })
}

fn should_skip_dir_name(name: &str) -> bool {
    name.starts_with('.') || NON_DOT_SKIP_DIRS.contains(&name)
}

/// Enumerate live skill directories under `root` (flat or recursive) without
/// waking stopped WSL distros, following symlink cycles, descending into
/// external symlinked container directories, or crossing embedded bundle
/// `skills/` containers (`AGY-W8-W1-4`, `CODEX-W8-W1-10`).
///
/// Returns `(relative_path, entry_path, read_dir_path)` where `read_dir_path`
/// is the validated real directory for reading `SKILL.md`.
fn collect_live_target_skill_dirs(root: &Path, recursive: bool) -> Vec<(String, PathBuf, PathBuf)> {
    if hermes_profiles::is_stopped_wsl_path(&root.to_string_lossy()).is_some() {
        return Vec::new();
    }
    let mut results = Vec::new();
    let mut visited = HashSet::new();
    walk_live_target_dirs(root, root, recursive, &mut visited, &mut results);
    results
}

fn walk_live_target_dirs(
    root: &Path,
    dir: &Path,
    recursive: bool,
    visited: &mut HashSet<PathBuf>,
    results: &mut Vec<(String, PathBuf, PathBuf)>,
) {
    if hermes_profiles::is_stopped_wsl_path(&dir.to_string_lossy()).is_some() {
        return;
    }
    let canonical = dunce::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    if !visited.insert(canonical) {
        return;
    }

    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };

    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if should_skip_dir_name(&name) {
            continue;
        }

        let path = entry.path();
        match inspect_dir_entry_non_waking(&path) {
            SafeEntryResolution::Skip => continue,
            SafeEntryResolution::SafeLinkToDir { resolved } => {
                // Allow a validated leaf skill symlink/junction to supply its
                // `SKILL.md` marker, but NEVER recursively descend through a
                // symlinked container directory (`CODEX-W8-W1-10`).
                if scanner::has_safe_skill_marker(&resolved) {
                    if let Ok(rel_os) = path.strip_prefix(root) {
                        let rel = target_registry::normalize_relative_path(&rel_os.to_string_lossy());
                        if !rel.is_empty() {
                            results.push((rel, path, resolved));
                        }
                    }
                }
            }
            SafeEntryResolution::RealDir => {
                if scanner::has_safe_skill_marker(&path) {
                    if let Ok(rel_os) = path.strip_prefix(root) {
                        let rel = target_registry::normalize_relative_path(&rel_os.to_string_lossy());
                        if !rel.is_empty() {
                            results.push((rel, path.clone(), path));
                        }
                    }
                    continue;
                }

                if !recursive {
                    continue;
                }
                // Skip embedded bundle containers (e.g. `<bundle>/skills/<nested>`).
                let nested_skills = path.join("skills");
                if path != root
                    && !matches!(
                        inspect_dir_entry_non_waking(&nested_skills),
                        SafeEntryResolution::Skip
                    )
                {
                    continue;
                }
                walk_live_target_dirs(root, &path, true, visited, results);
            }
        }
    }
}

struct CollisionScanRoot {
    origin_target_id: String,
    origin_label: String,
    skills_dir: String,
    root_key: String,
    recursive: bool,
    is_deploy_target: bool,
    surface_id: Option<String>,
}

fn collect_surface_collision_roots(
    store: &SkillStore,
    target: &DeploymentTargetRecord,
) -> Result<Vec<CollisionScanRoot>, AppError> {
    let target_root_key = canonical_wsl_or_local_dir_key(&target.skills_dir);
    let mut roots: Vec<CollisionScanRoot> = vec![CollisionScanRoot {
        origin_target_id: target.id.clone(),
        origin_label: target.display_name.clone(),
        skills_dir: target.skills_dir.clone(),
        root_key: target_root_key.clone(),
        recursive: target.recursive_scan,
        is_deploy_target: true,
        surface_id: None,
    }];
    let mut index_by_key: HashMap<String, usize> = HashMap::new();
    if !target_root_key.is_empty() {
        index_by_key.insert(target_root_key.clone(), 0);
    }

    let all_targets = store.list_deployment_targets().map_err(AppError::db)?;
    let target_by_id: HashMap<&str, &DeploymentTargetRecord> = all_targets
        .iter()
        .map(|t| (t.id.as_str(), t))
        .collect();
    let disabled_tools = tool_service::disabled_tools_set(store);

    let surfaces = agent_surfaces::list_agent_surfaces(store, false).unwrap_or_default();
    for surface in surfaces {
        let surface_reads_target = surface.read_roots.iter().any(|r| {
            r.target_id.as_deref() == Some(target.id.as_str())
                || r.resolved_path.as_deref().is_some_and(|p| {
                    let key = canonical_wsl_or_local_dir_key(p);
                    !key.is_empty() && key == target_root_key
                })
        });
        if !surface_reads_target {
            continue;
        }

        for read_root in &surface.read_roots {
            let is_dir_root = matches!(
                read_root.root,
                SurfaceRootKind::SharedUserDir
                    | SurfaceRootKind::GlobalAgentDir { .. }
                    | SurfaceRootKind::InstanceTargetDir { .. }
                    | SurfaceRootKind::CustomPath { .. }
                    | SurfaceRootKind::VendorSystemDir { .. }
                    | SurfaceRootKind::VendorSyncedDir { .. }
            );
            if !is_dir_root {
                continue;
            }
            let Some(ref resolved_path) = read_root.resolved_path else {
                continue;
            };
            if resolved_path.trim().is_empty() {
                continue;
            }

            // Skip explicitly disabled global/registered targets (except the deploy target itself).
            if let Some(ref tid) = read_root.target_id {
                if tid != &target.id
                    && target_by_id
                        .get(tid.as_str())
                        .is_some_and(|rec| !rec.enabled)
                {
                    continue;
                }
            }
            if let SurfaceRootKind::GlobalAgentDir { ref agent_key, .. } = read_root.root {
                if read_root.target_id.as_deref() != Some(target.id.as_str())
                    && disabled_tools.contains(agent_key)
                {
                    continue;
                }
            }

            let root_key = canonical_wsl_or_local_dir_key(resolved_path);
            if root_key.is_empty() {
                continue;
            }
            let recursive = read_root.root.is_recursive()
                || read_root
                    .target_id
                    .as_deref()
                    .and_then(|tid| target_by_id.get(tid))
                    .is_some_and(|rec| rec.recursive_scan);

            if let Some(&existing_idx) = index_by_key.get(&root_key) {
                roots[existing_idx].recursive |= recursive;
                continue;
            }

            let origin_target_id = read_root
                .target_id
                .clone()
                .unwrap_or_else(|| format!("surface:{}:{}", surface.surface_id, read_root.label));
            index_by_key.insert(root_key.clone(), roots.len());
            roots.push(CollisionScanRoot {
                origin_target_id,
                origin_label: read_root.label.clone(),
                skills_dir: resolved_path.clone(),
                root_key,
                recursive,
                is_deploy_target: false,
                surface_id: Some(surface.surface_id.clone()),
            });
        }
    }

    Ok(roots)
}

/// Check whether deploying `skill_id` to `(target_id, dest_rel_path)` would
/// collide by normalized frontmatter `name:` with another active deployment or
/// unmanaged live skill already on `target_id` or any enabled agent surface
/// reading `target_id` (`CODEX-W8-W1-12`).
///
/// Strictly non-waking: never probes `\\wsl.localhost\...` or `\\wsl$\...`
/// roots or symlink targets whose WSL distribution is not currently running.
pub fn check_target_deploy_collisions(
    store: &SkillStore,
    skill_id: &str,
    target_id: &str,
    dest_rel_path: &str,
) -> Result<Vec<IdentityCollisionWarningDto>, AppError> {
    let skill = store
        .get_skill_by_id(skill_id)
        .map_err(AppError::db)?
        .ok_or_else(|| AppError::not_found(format!("Skill not found: {skill_id}")))?;
    let target = match store.get_deployment_target(target_id).map_err(AppError::db)? {
        Some(existing) => existing,
        None if target_id == target_registry::SHARED_USER_AGENTS_TARGET_ID => {
            target_registry::preview_shared_user_agents_target()
                .map_err(|e| AppError::io(format!("{e:#}")))?
        }
        None => {
            return Err(AppError::not_found(format!(
                "Deployment target not found: {target_id}"
            )));
        }
    };
    check_target_deploy_collisions_with_projected(store, &skill, &target, dest_rel_path, &[])
}

/// Target-record variant of [`check_target_deploy_collisions`] that works on an
/// in-memory preview target (such as dry-run against unseeded `shared:user_agents`)
/// without requiring a persisted `deployment_targets` row.
#[allow(dead_code)]
pub(crate) fn check_target_deploy_collisions_for_target(
    store: &SkillStore,
    skill: &SkillRecord,
    target: &DeploymentTargetRecord,
    dest_rel_path: &str,
) -> Result<Vec<IdentityCollisionWarningDto>, AppError> {
    check_target_deploy_collisions_with_projected(store, skill, target, dest_rel_path, &[])
}

/// Load all unified `deployments` rows across all registered targets without
/// modifying `target_registry.rs` (owned by Lane 1A).
pub(crate) fn list_all_deployments_from_store(
    store: &SkillStore,
) -> Result<Vec<DeploymentRecord>, AppError> {
    let targets = store.list_deployment_targets().map_err(AppError::db)?;
    let mut all = Vec::new();
    for t in targets {
        let mut deps = store
            .list_deployments_for_target(&t.id)
            .map_err(AppError::db)?;
        all.append(&mut deps);
    }
    Ok(all)
}

/// Surface-wide and batch-aware variant of [`check_target_deploy_collisions_for_target`]
/// (`CODEX-W8-W1-12`, `CODEX-W8-W1-13`).
pub(crate) fn check_target_deploy_collisions_with_projected(
    store: &SkillStore,
    skill: &SkillRecord,
    target: &DeploymentTargetRecord,
    dest_rel_path: &str,
    projected_additions: &[ProjectedBatchEntry],
) -> Result<Vec<IdentityCollisionWarningDto>, AppError> {
    let candidate_slug = folder_slug_from_path(&skill.central_path, &skill.name);
    let candidate_fallback = if candidate_slug.is_empty() {
        skill.name.as_str()
    } else {
        candidate_slug.as_str()
    };
    let (candidate_fm_name, _) =
        resolve_dir_frontmatter_name(Path::new(&skill.central_path), candidate_fallback);
    let candidate_key = normalize_identity_key(&candidate_fm_name);
    if candidate_key.is_empty() {
        return Ok(Vec::new());
    }

    let candidate_rel = target_registry::normalize_relative_path(dest_rel_path);
    let candidate_dest = safety::join_rel_segments(Path::new(&target.skills_dir), &candidate_rel);
    let mut parent_memo: HashMap<PathBuf, String> = HashMap::new();
    let candidate_physical_key = physical_entry_key(&candidate_dest, &mut parent_memo);

    let scan_roots = collect_surface_collision_roots(store, target)?;
    let all_targets = store.list_deployment_targets().map_err(AppError::db)?;
    let all_deployments = list_all_deployments_from_store(store)?;

    // Group active deployments by their target's physical root key so shared physical
    // roots (`shared:user_agents` + `global:cline`) attribute tracked deployments accurately.
    let target_root_key_by_id: HashMap<&str, String> = all_targets
        .iter()
        .map(|t| (t.id.as_str(), canonical_wsl_or_local_dir_key(&t.skills_dir)))
        .collect();
    let mut deps_by_root_key: HashMap<String, Vec<&DeploymentRecord>> = HashMap::new();
    for dep in &all_deployments {
        if !dep.enabled {
            continue;
        }
        let Some(root_key) = target_root_key_by_id.get(dep.target_id.as_str()) else {
            continue;
        };
        if !root_key.is_empty() {
            deps_by_root_key
                .entry(root_key.clone())
                .or_default()
                .push(dep);
        }
    }

    let mut warnings = Vec::new();
    let mut seen_physical_entries: HashSet<String> = HashSet::new();

    for root in &scan_roots {
        let root_stopped_wsl = hermes_profiles::is_stopped_wsl_path(&root.skills_dir).is_some();

        // 1. Tracked deployments residing under this scan root.
        if let Some(root_deps) = deps_by_root_key.get(&root.root_key) {
            // Prefer deployments belonging to the deploy target itself when multiple
            // targets share one physical root (`shared:user_agents` vs `global:cline`).
            let mut ordered: Vec<&DeploymentRecord> = root_deps.clone();
            ordered.sort_by(|a, b| {
                let a_primary = a.target_id == root.origin_target_id;
                let b_primary = b.target_id == root.origin_target_id;
                b_primary
                    .cmp(&a_primary)
                    .then_with(|| a.relative_path.cmp(&b.relative_path))
                    .then_with(|| a.id.cmp(&b.id))
            });

            for dep in ordered {
                let dep_rel = target_registry::normalize_relative_path(&dep.relative_path);
                let dep_phys_key = physical_entry_key(Path::new(&dep.target_path), &mut parent_memo);

                // Re-deploying the same skill into its own physical slot (even when
                // exposed through another root) is not a collision against itself.
                if dep_phys_key == candidate_physical_key {
                    seen_physical_entries.insert(dep_phys_key);
                    if dep.skill_id == skill.id {
                        continue;
                    }
                } else if !seen_physical_entries.insert(dep_phys_key) {
                    continue;
                }

                let Some(dep_frontmatter_name) = resolve_active_deployment_frontmatter_name(
                    store,
                    dep,
                    &dep_rel,
                    root_stopped_wsl,
                )?
                else {
                    // Missing/stale on an accessible root: never emit a phantom collision.
                    continue;
                };

                if normalize_identity_key(&dep_frontmatter_name) != candidate_key {
                    continue;
                }

                let location_note = if root.is_deploy_target {
                    format!("at '{dep_rel}'")
                } else if let Some(ref surface_id) = root.surface_id {
                    format!(
                        "in {} at '{dep_rel}' (surface '{surface_id}')",
                        root.origin_label
                    )
                } else {
                    format!("in {} at '{dep_rel}'", root.origin_label)
                };

                warnings.push(IdentityCollisionWarningDto {
                    frontmatter_name: dep_frontmatter_name,
                    normalized_key: candidate_key.clone(),
                    target_id: dep.target_id.clone(),
                    candidate_skill_id: skill.id.clone(),
                    candidate_relative_path: candidate_rel.clone(),
                    colliding_relative_path: dep_rel,
                    colliding_path: dep.target_path.clone(),
                    colliding_skill_id: Some(dep.skill_id.clone()),
                    colliding_source: "tracked_deployment".to_string(),
                    message: format!(
                        "Frontmatter name '{}' collides with active deployment '{}' {}",
                        candidate_fm_name, dep.skill_id, location_note
                    ),
                });
            }
        }

        // 2. Live unmanaged (or unindexed cross-surface) skill directories on disk.
        if !root_stopped_wsl {
            scan_live_root_collisions(
                root,
                skill,
                &candidate_fm_name,
                &candidate_key,
                &candidate_rel,
                &candidate_physical_key,
                &mut parent_memo,
                &mut seen_physical_entries,
                &mut warnings,
            );
        }
    }

    // 3. Projected earlier additions in the same dry-run batch (`CODEX-W8-W1-13`).
    for proj in projected_additions {
        if proj.normalized_key != candidate_key {
            continue;
        }
        let proj_phys_key = physical_entry_key(Path::new(&proj.target_path), &mut parent_memo);
        if proj_phys_key == candidate_physical_key && proj.skill_id == skill.id {
            continue;
        }
        if !seen_physical_entries.insert(proj_phys_key) {
            continue;
        }
        warnings.push(IdentityCollisionWarningDto {
            frontmatter_name: proj.frontmatter_name.clone(),
            normalized_key: candidate_key.clone(),
            target_id: target.id.clone(),
            candidate_skill_id: skill.id.clone(),
            candidate_relative_path: candidate_rel.clone(),
            colliding_relative_path: proj.relative_path.clone(),
            colliding_path: proj.target_path.clone(),
            colliding_skill_id: Some(proj.skill_id.clone()),
            colliding_source: "tracked_deployment".to_string(),
            message: format!(
                "Frontmatter name '{}' collides with active deployment '{}' at '{}'",
                candidate_fm_name, proj.skill_id, proj.relative_path
            ),
        });
    }

    warnings.sort_by(|a, b| {
        a.target_id
            .cmp(&b.target_id)
            .then_with(|| a.colliding_relative_path.cmp(&b.colliding_relative_path))
            .then_with(|| a.colliding_skill_id.cmp(&b.colliding_skill_id))
            .then_with(|| a.colliding_source.cmp(&b.colliding_source))
    });

    Ok(warnings)
}

/// Resolve the frontmatter name of a tracked deployment.
///
/// - On a stopped WSL root (unavailable), falls back to `central_path` without
///   probing disk.
/// - On an accessible root, inspects disk without waking stopped WSL symlinks;
///   if the directory is missing or has no skill marker on disk, returns
///   `Ok(None)` so stale DB rows never produce phantom collisions (`CODEX-W8-W1-12`).
fn resolve_active_deployment_frontmatter_name(
    store: &SkillStore,
    dep: &DeploymentRecord,
    dep_rel: &str,
    root_stopped_wsl: bool,
) -> Result<Option<String>, AppError> {
    let leaf_fallback = dep_rel.rsplit('/').next().unwrap_or(dep_rel);
    let dep_stopped_wsl =
        root_stopped_wsl || hermes_profiles::is_stopped_wsl_path(&dep.target_path).is_some();

    if dep_stopped_wsl {
        if let Some(other_skill) = store.get_skill_by_id(&dep.skill_id).map_err(AppError::db)? {
            let slug = folder_slug_from_path(&other_skill.central_path, &other_skill.name);
            let fallback = if slug.is_empty() {
                other_skill.name.as_str()
            } else {
                slug.as_str()
            };
            let (name, _) =
                resolve_dir_frontmatter_name(Path::new(&other_skill.central_path), fallback);
            return Ok(Some(name));
        }
        return Ok(Some(leaf_fallback.to_string()));
    }

    let live_path = Path::new(&dep.target_path);
    let read_dir = match inspect_dir_entry_non_waking(live_path) {
        SafeEntryResolution::RealDir => live_path.to_path_buf(),
        SafeEntryResolution::SafeLinkToDir { resolved } => resolved,
        SafeEntryResolution::Skip => return Ok(None),
    };
    if !scanner::has_safe_skill_marker(&read_dir) {
        return Ok(None);
    }

    let (name, from_fm) = resolve_dir_frontmatter_name(&read_dir, leaf_fallback);
    if from_fm {
        return Ok(Some(name));
    }

    if let Some(other_skill) = store.get_skill_by_id(&dep.skill_id).map_err(AppError::db)? {
        let slug = folder_slug_from_path(&other_skill.central_path, &other_skill.name);
        let fallback = if slug.is_empty() {
            other_skill.name.as_str()
        } else {
            slug.as_str()
        };
        let (central_name, _) =
            resolve_dir_frontmatter_name(Path::new(&other_skill.central_path), fallback);
        return Ok(Some(central_name));
    }

    Ok(Some(leaf_fallback.to_string()))
}

#[allow(clippy::too_many_arguments)]
fn scan_live_root_collisions(
    root: &CollisionScanRoot,
    candidate_skill: &SkillRecord,
    candidate_fm_name: &str,
    candidate_key: &str,
    candidate_rel: &str,
    candidate_physical_key: &str,
    parent_memo: &mut HashMap<PathBuf, String>,
    seen_physical_entries: &mut HashSet<String>,
    warnings: &mut Vec<IdentityCollisionWarningDto>,
) {
    let root_path = Path::new(&root.skills_dir);
    if matches!(
        inspect_dir_entry_non_waking(root_path),
        SafeEntryResolution::Skip
    ) {
        return;
    }

    for (rel, entry_path, read_dir) in collect_live_target_skill_dirs(root_path, root.recursive) {
        let phys_key = physical_entry_key(&entry_path, parent_memo);
        if phys_key == candidate_physical_key || !seen_physical_entries.insert(phys_key) {
            continue;
        }

        let leaf_fallback = rel.rsplit('/').next().unwrap_or(&rel);
        let (live_name, _) = resolve_dir_frontmatter_name(&read_dir, leaf_fallback);
        if normalize_identity_key(&live_name) != candidate_key {
            continue;
        }

        let location_note = if root.is_deploy_target {
            format!("at '{rel}'")
        } else if let Some(ref surface_id) = root.surface_id {
            format!("in {} at '{rel}' (surface '{surface_id}')", root.origin_label)
        } else {
            format!("in {} at '{rel}'", root.origin_label)
        };

        warnings.push(IdentityCollisionWarningDto {
            frontmatter_name: live_name,
            normalized_key: candidate_key.to_string(),
            target_id: root.origin_target_id.clone(),
            candidate_skill_id: candidate_skill.id.clone(),
            candidate_relative_path: candidate_rel.to_string(),
            colliding_relative_path: rel,
            colliding_path: entry_path.to_string_lossy().to_string(),
            colliding_skill_id: None,
            colliding_source: "unmanaged_live_entry".to_string(),
            message: format!(
                "Frontmatter name '{}' collides with unmanaged skill {}",
                candidate_fm_name, location_note
            ),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::central_repo;
    use crate::core::target_registry::{DeploymentRecord, TargetKind};
    use std::fs;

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
            content_hash: None,
            enabled: true,
            created_at: 1,
            updated_at: 1,
            status: "ok".to_string(),
            update_status: "local_only".to_string(),
            last_checked_at: None,
            last_check_error: None,
        }
    }

    fn create_library_skill(
        store: &SkillStore,
        id: &str,
        folder_slug: &str,
        frontmatter_name: Option<&str>,
    ) -> SkillRecord {
        let dir = central_repo::skills_dir().join(folder_slug);
        fs::create_dir_all(&dir).unwrap();
        let body = match frontmatter_name {
            Some(fm) => format!("---\nname: {fm}\ndescription: test\n---\n# {fm}\n"),
            None => "# No frontmatter\n".to_string(),
        };
        fs::write(dir.join("SKILL.md"), body).unwrap();
        let rec = make_skill_record(id, folder_slug, &dir);
        store.insert_skill(&rec).unwrap();
        rec
    }

    fn make_target(id: &str, skills_dir: &str, recursive: bool) -> DeploymentTargetRecord {
        DeploymentTargetRecord {
            id: id.to_string(),
            kind: TargetKind::AgentInstance,
            agent_key: "hermes".to_string(),
            instance_key: Some("profile:test".to_string()),
            project_id: None,
            display_name: "Hermes (test)".to_string(),
            skills_dir: skills_dir.to_string(),
            disabled_dir: None,
            recursive_scan: recursive,
            sync_mode_override: Some("copy".to_string()),
            auto_link_identical: false,
            discovery_source: "hermes_profile".to_string(),
            enabled: true,
            hidden: false,
            created_at: 1,
            updated_at: 1,
        }
    }

    #[test]
    fn audit_library_identity_detects_duplicate_pairs_mismatches_and_clean_skills() {
        let scratch = central_repo::Scratch::new();
        let store = SkillStore::new(&scratch.path().join("db.sqlite")).unwrap();

        // Duplicate pair: handoff + handoff-2 both declare `name: handoff` (case-folded match too).
        let _h1 = create_library_skill(&store, "sk-handoff-1", "handoff", Some("handoff"));
        let _h2 = create_library_skill(&store, "sk-handoff-2", "handoff-2", Some("Handoff"));

        // Slug mismatch WITHOUT collision.
        let _solo = create_library_skill(&store, "sk-solo", "my-folder-slug", Some("friendly-name"));

        // Clean skill whose slug == frontmatter name.
        let _clean = create_library_skill(&store, "sk-clean", "clean-skill", Some("clean-skill"));

        // Skill with missing central_path gracefully falls back to folder slug.
        let missing_dir = central_repo::skills_dir().join("missing-on-disk");
        let missing_rec = make_skill_record("sk-missing", "missing-on-disk", &missing_dir);
        store.insert_skill(&missing_rec).unwrap();

        let report = audit_library_identity(&store).unwrap();
        assert_eq!(report.total_skills_scanned, 5);

        assert_eq!(report.duplicate_frontmatter_groups.len(), 1);
        let group = &report.duplicate_frontmatter_groups[0];
        assert_eq!(group.normalized_key, "handoff");
        assert_eq!(group.members.len(), 2);
        let slugs: Vec<&str> = group.members.iter().map(|m| m.folder_slug.as_str()).collect();
        assert_eq!(slugs, vec!["handoff", "handoff-2"]);

        assert_eq!(report.slug_name_mismatches.len(), 2);
        let h2_mismatch = report
            .slug_name_mismatches
            .iter()
            .find(|m| m.skill_id == "sk-handoff-2")
            .unwrap();
        assert_eq!(h2_mismatch.folder_slug, "handoff-2");
        assert_eq!(h2_mismatch.frontmatter_name, "Handoff");
        assert_eq!(h2_mismatch.collides_with_skill_ids, vec!["sk-handoff-1"]);

        let solo_mismatch = report
            .slug_name_mismatches
            .iter()
            .find(|m| m.skill_id == "sk-solo")
            .unwrap();
        assert_eq!(solo_mismatch.folder_slug, "my-folder-slug");
        assert_eq!(solo_mismatch.frontmatter_name, "friendly-name");
        assert!(solo_mismatch.collides_with_skill_ids.is_empty());
    }

    #[test]
    fn check_target_deploy_collisions_catches_active_tracked_and_unmanaged_skips_disabled() {
        let scratch = central_repo::Scratch::new();
        let store = SkillStore::new(&scratch.path().join("db.sqlite")).unwrap();

        let target_dir = scratch.path().join("hermes-profile-skills");
        fs::create_dir_all(&target_dir).unwrap();
        let target = make_target(
            "instance:hermes:profile:test",
            &target_dir.to_string_lossy(),
            true,
        );
        store.upsert_deployment_target(&target).unwrap();

        let _h1 = create_library_skill(&store, "sk-handoff-1", "handoff", Some("handoff"));
        let _h2 = create_library_skill(&store, "sk-handoff-2", "handoff-2", Some("handoff"));
        let _h3 = create_library_skill(&store, "sk-handoff-3", "handoff-3", Some("handoff"));

        // Active deployment of handoff at `handoff`.
        let deployed_h1 = target_dir.join("handoff");
        fs::create_dir_all(&deployed_h1).unwrap();
        fs::write(deployed_h1.join("SKILL.md"), "---\nname: handoff\n---\n").unwrap();
        store
            .upsert_deployment(&DeploymentRecord {
                id: "dep-h1".to_string(),
                skill_id: "sk-handoff-1".to_string(),
                target_id: target.id.clone(),
                relative_path: "handoff".to_string(),
                target_path: deployed_h1.to_string_lossy().to_string(),
                mode: "copy".to_string(),
                enabled: true,
                status: "ok".to_string(),
                synced_at: Some(1),
                last_error: None,
                source_hash: None,
                deployed_tree_oid: None,
            })
            .unwrap();

        // Disabled deployment of handoff-3 at `disabled-cat/handoff-3` must be ignored.
        let deployed_h3 = target_dir.join("disabled-cat").join("handoff-3");
        store
            .upsert_deployment(&DeploymentRecord {
                id: "dep-h3".to_string(),
                skill_id: "sk-handoff-3".to_string(),
                target_id: target.id.clone(),
                relative_path: "disabled-cat/handoff-3".to_string(),
                target_path: deployed_h3.to_string_lossy().to_string(),
                mode: "copy".to_string(),
                enabled: false,
                status: "ok".to_string(),
                synced_at: Some(1),
                last_error: None,
                source_hash: None,
                deployed_tree_oid: None,
            })
            .unwrap();

        // Unmanaged live skill in nested category also declaring `name: handoff`.
        let unmanaged = target_dir.join("custom").join("local-handoff");
        fs::create_dir_all(&unmanaged).unwrap();
        fs::write(unmanaged.join("SKILL.md"), "---\nname: HANDOFF\n---\n").unwrap();

        // Dot-dir `.archive/old-handoff` must be ignored.
        let archived = target_dir.join(".archive").join("old-handoff");
        fs::create_dir_all(&archived).unwrap();
        fs::write(archived.join("SKILL.md"), "---\nname: handoff\n---\n").unwrap();

        let warnings =
            check_target_deploy_collisions(&store, "sk-handoff-2", &target.id, "handoff-2")
                .unwrap();
        assert_eq!(warnings.len(), 2);

        let unmanaged_warn = warnings
            .iter()
            .find(|w| w.colliding_source == "unmanaged_live_entry")
            .unwrap();
        assert_eq!(unmanaged_warn.colliding_relative_path, "custom/local-handoff");
        assert!(unmanaged_warn.colliding_skill_id.is_none());

        let tracked_warn = warnings
            .iter()
            .find(|w| w.colliding_source == "tracked_deployment")
            .unwrap();
        assert_eq!(tracked_warn.colliding_relative_path, "handoff");
        assert_eq!(
            tracked_warn.colliding_skill_id.as_deref(),
            Some("sk-handoff-1")
        );

        // Re-deploying sk-handoff-1 into its own slot only warns about the unmanaged sibling.
        let self_warnings =
            check_target_deploy_collisions(&store, "sk-handoff-1", &target.id, "handoff").unwrap();
        assert_eq!(self_warnings.len(), 1);
        assert_eq!(self_warnings[0].colliding_source, "unmanaged_live_entry");
    }

    #[test]
    fn check_target_deploy_collisions_never_touches_stopped_wsl_root() {
        struct WslDistrosGuard;
        impl Drop for WslDistrosGuard {
            fn drop(&mut self) {
                hermes_profiles::set_test_running_wsl_distros(None);
            }
        }

        let scratch = central_repo::Scratch::new();
        let store = SkillStore::new(&scratch.path().join("db.sqlite")).unwrap();
        hermes_profiles::set_test_running_wsl_distros(Some(vec!["openclaw".to_string()]));
        let _wsl = WslDistrosGuard;

        let stopped_root = r"\\wsl.localhost\dormant-distro\home\alice\.hermes\skills";
        let target = make_target("instance:hermes:wsl:dormant", stopped_root, true);
        store.upsert_deployment_target(&target).unwrap();

        let _h1 = create_library_skill(&store, "sk-pr-1", "pr", Some("pr"));
        let _h2 = create_library_skill(&store, "sk-pr-2", "pr-2", Some("pr"));

        // Even with a stopped WSL root, tracked DB collision is detected via central_path
        // without issuing any filesystem syscall against the stopped UNC share.
        store
            .upsert_deployment(&DeploymentRecord {
                id: "dep-pr-1".to_string(),
                skill_id: "sk-pr-1".to_string(),
                target_id: target.id.clone(),
                relative_path: "pr".to_string(),
                target_path: format!(r"{stopped_root}\pr"),
                mode: "copy".to_string(),
                enabled: true,
                status: "ok".to_string(),
                synced_at: Some(1),
                last_error: None,
                source_hash: None,
                deployed_tree_oid: None,
            })
            .unwrap();

        let warnings =
            check_target_deploy_collisions(&store, "sk-pr-2", &target.id, "pr-2").unwrap();

        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].colliding_skill_id.as_deref(), Some("sk-pr-1"));
        assert_eq!(warnings[0].colliding_source, "tracked_deployment");
    }

    fn create_test_dir_link(src: &Path, dst: &Path) -> bool {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(src, dst).is_ok()
        }
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_dir(src, dst).is_ok() {
                true
            } else {
                junction::create(src, dst).is_ok()
            }
        }
    }

    #[test]
    fn agy_w8_w1_11_folder_slug_preserves_unknown_and_identity_key_case_folds_unicode() {
        assert_eq!(folder_slug_from_path("/skills/unknown", "fallback"), "unknown");
        assert_eq!(
            folder_slug_from_path(r"C:\skills\unknown\", "fallback"),
            "unknown"
        );
        assert_eq!(folder_slug_from_path("", "fallback"), "fallback");
        assert_eq!(folder_slug_from_path("/", "fallback"), "fallback");
        assert_eq!(folder_slug_from_path("C:\\", "fallback"), "fallback");

        assert_eq!(
            normalize_identity_key("Straße"),
            normalize_identity_key("STRASSE")
        );
        assert_eq!(normalize_identity_key("Straße"), "strasse");
    }

    #[test]
    fn agy_w8_w1_4_and_codex_w8_w1_10_non_waking_links_and_no_external_container_recursion() {
        struct WslDistrosGuard;
        impl Drop for WslDistrosGuard {
            fn drop(&mut self) {
                hermes_profiles::set_test_running_wsl_distros(None);
            }
        }

        let scratch = central_repo::Scratch::new();
        let store = SkillStore::new(&scratch.path().join("db.sqlite")).unwrap();
        hermes_profiles::set_test_running_wsl_distros(Some(vec!["openclaw".to_string()]));
        let _wsl = WslDistrosGuard;

        let target_dir = scratch.path().join("local-hermes");
        fs::create_dir_all(&target_dir).unwrap();
        let target = make_target(
            "instance:hermes:profile:safe-links",
            &target_dir.to_string_lossy(),
            true,
        );
        store.upsert_deployment_target(&target).unwrap();

        let _cand = create_library_skill(&store, "sk-cand", "handoff-cand", Some("handoff"));

        // 1. Direct stopped-WSL symlink AND 2-hop local->stopped-WSL symlink must be skipped safely.
        let stopped_wsl = PathBuf::from(r"\\wsl.localhost\dormant-distro\home\alice\.hermes\skills\bad");
        #[cfg(unix)]
        let hop2_ok = std::os::unix::fs::symlink(&stopped_wsl, scratch.path().join("hop2-wsl")).is_ok();
        #[cfg(windows)]
        let hop2_ok = std::os::windows::fs::symlink_dir(&stopped_wsl, scratch.path().join("hop2-wsl")).is_ok();
        if hop2_ok {
            let _ = create_test_dir_link(&stopped_wsl, &target_dir.join("direct-wsl"));
            let _ = create_test_dir_link(&scratch.path().join("hop2-wsl"), &target_dir.join("two-hop-wsl"));
            assert!(path_points_into_stopped_wsl(&target_dir.join("direct-wsl")));
            assert!(path_points_into_stopped_wsl(&target_dir.join("two-hop-wsl")));
            assert_eq!(
                inspect_dir_entry_non_waking(&target_dir.join("two-hop-wsl")),
                SafeEntryResolution::Skip
            );
        }

        // Verify scenario_service::ownership_key does not probe stopped WSL paths.
        let mut memo = HashMap::new();
        let wsl_key = crate::core::scenario_service::ownership_key(&stopped_wsl, &mut memo);
        assert_eq!(wsl_key, stopped_wsl);

        // 2. External symlinked container directory MUST NOT be recursively walked.
        let ext_container = scratch.path().join("external-container");
        let ext_nested = ext_container.join("nested-handoff");
        fs::create_dir_all(&ext_nested).unwrap();
        fs::write(ext_nested.join("SKILL.md"), "---\nname: handoff\n---\n").unwrap();
        assert!(create_test_dir_link(
            &ext_container,
            &target_dir.join("linked-container")
        ));

        // 3. External leaf skill symlink SHOULD still supply its `SKILL.md` marker.
        let ext_leaf = scratch.path().join("external-leaf-skill");
        fs::create_dir_all(&ext_leaf).unwrap();
        fs::write(ext_leaf.join("SKILL.md"), "---\nname: handoff\n---\n").unwrap();
        assert!(create_test_dir_link(&ext_leaf, &target_dir.join("linked-leaf")));

        let warnings =
            check_target_deploy_collisions(&store, "sk-cand", &target.id, "handoff-cand").unwrap();
        assert_eq!(
            warnings.len(),
            1,
            "expected only the leaf symlink collision, not external container recursion: {warnings:?}"
        );
        assert_eq!(warnings[0].colliding_relative_path, "linked-leaf");
    }

    #[test]
    fn codex_w8_w1_12_surface_wide_shared_to_codex_dedup_dual_roots_and_skip_missing_stale_row() {
        let scratch = central_repo::Scratch::new();
        let store = SkillStore::new(&scratch.path().join("db.sqlite")).unwrap();

        let home = scratch.path().join("home");
        let codex_skills = home.join(".codex").join("skills");
        let agents_skills = home.join(".agents").join("skills");
        fs::create_dir_all(&codex_skills).unwrap();
        fs::create_dir_all(&agents_skills).unwrap();

        // 1. Existing skill in `~/.codex/skills` must warn when deploying same-name skill to `shared:user_agents`.
        let codex_existing = codex_skills.join("codex-alpha");
        fs::create_dir_all(&codex_existing).unwrap();
        fs::write(
            codex_existing.join("SKILL.md"),
            "---\nname: shared-collide\n---\n",
        )
        .unwrap();

        let _cand = create_library_skill(
            &store,
            "sk-shared-cand",
            "shared-alpha",
            Some("shared-collide"),
        );

        let warnings = check_target_deploy_collisions(
            &store,
            "sk-shared-cand",
            target_registry::SHARED_USER_AGENTS_TARGET_ID,
            "shared-alpha",
        )
        .unwrap();
        assert_eq!(warnings.len(), 1, "expected Codex surface collision: {warnings:?}");
        assert_eq!(warnings[0].target_id, "global:codex");
        assert_eq!(warnings[0].colliding_relative_path, "codex-alpha");

        // 2. One physical skill exposed through BOTH `shared:user_agents` and `global:cline`
        //    must produce 1 warning for another skill and 0 warnings against itself!
        let shared_target = target_registry::ensure_shared_user_agents_target(&store).unwrap();
        let cline_target = store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: "global:cline".to_string(),
                kind: TargetKind::GlobalAgent,
                agent_key: "cline".to_string(),
                instance_key: None,
                project_id: None,
                display_name: "Cline".to_string(),
                skills_dir: agents_skills.to_string_lossy().to_string(),
                disabled_dir: None,
                recursive_scan: false,
                sync_mode_override: None,
                auto_link_identical: false,
                discovery_source: "builtin".to_string(),
                enabled: true,
                hidden: false,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();

        let _solo = create_library_skill(&store, "sk-solo-dual", "solo-dual", Some("dual-root"));
        let _other = create_library_skill(&store, "sk-other-dual", "other-dual", Some("dual-root"));
        let solo_path = agents_skills.join("solo-dual");
        fs::create_dir_all(&solo_path).unwrap();
        fs::write(solo_path.join("SKILL.md"), "---\nname: dual-root\n---\n").unwrap();

        for (dep_id, tid) in [("dep-solo-shared", &shared_target.id), ("dep-solo-cline", &cline_target.id)] {
            store
                .upsert_deployment(&DeploymentRecord {
                    id: dep_id.to_string(),
                    skill_id: "sk-solo-dual".to_string(),
                    target_id: tid.clone(),
                    relative_path: "solo-dual".to_string(),
                    target_path: solo_path.to_string_lossy().to_string(),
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

        let dual_warnings = check_target_deploy_collisions(
            &store,
            "sk-other-dual",
            &shared_target.id,
            "other-dual",
        )
        .unwrap();
        assert_eq!(
            dual_warnings.len(),
            1,
            "single physical entry exposed via two roots must not warn twice: {dual_warnings:?}"
        );

        let self_warnings = check_target_deploy_collisions(
            &store,
            "sk-solo-dual",
            &cline_target.id,
            "solo-dual",
        )
        .unwrap();
        assert!(
            self_warnings.is_empty(),
            "single physical entry exposed via two roots must not warn against itself: {self_warnings:?}"
        );

        // 3. Stale enabled DB row whose on-disk directory was deleted must NOT produce a phantom warning.
        let _stale = create_library_skill(&store, "sk-stale", "stale-ghost", Some("ghost-name"));
        let _ghost_cand =
            create_library_skill(&store, "sk-ghost-cand", "ghost-cand", Some("ghost-name"));
        store
            .upsert_deployment(&DeploymentRecord {
                id: "dep-stale-missing".to_string(),
                skill_id: "sk-stale".to_string(),
                target_id: shared_target.id.clone(),
                relative_path: "stale-ghost".to_string(),
                target_path: agents_skills.join("stale-ghost").to_string_lossy().to_string(),
                mode: "copy".to_string(),
                enabled: true,
                status: "ok".to_string(),
                synced_at: Some(1),
                last_error: None,
                source_hash: None,
                deployed_tree_oid: None,
            })
            .unwrap();

        let ghost_warnings = check_target_deploy_collisions(
            &store,
            "sk-ghost-cand",
            &shared_target.id,
            "ghost-cand",
        )
        .unwrap();
        assert!(
            ghost_warnings.is_empty(),
            "missing stale deployment on an accessible local root must not produce phantom collisions: {ghost_warnings:?}"
        );
    }
}
