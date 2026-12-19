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

use crate::core::error::AppError;
use crate::core::scanner;
use crate::core::skill_metadata;
use crate::core::skill_store::{SkillRecord, SkillStore};
use crate::core::target_registry::hermes_profiles;
use crate::core::target_registry::{self, DeploymentTargetRecord};

const NON_DOT_SKIP_DIRS: &[&str] = &["node_modules", "__pycache__", "venv"];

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

/// Canonical case-folded Unicode NFC comparison key for frontmatter `name:` matching.
pub fn normalize_identity_key(name: &str) -> String {
    let nfc: String = name.trim().nfc().collect();
    nfc.to_lowercase()
}

/// Extract the folder basename from a path string purely lexically, falling back
/// to `fallback` when the path has no leaf segment.
pub fn folder_slug_from_path(path: &str, fallback: &str) -> String {
    let (_, leaf) = target_registry::lexical_parent_and_leaf(path);
    let trimmed = leaf.trim();
    if trimmed.is_empty() || trimmed == "unknown" {
        fallback.trim().to_string()
    } else {
        trimmed.to_string()
    }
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
/// following symlink cycles or crossing embedded bundle `skills/` containers.
fn collect_live_target_skill_dirs(root: &Path, recursive: bool) -> Vec<(String, PathBuf)> {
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
    results: &mut Vec<(String, PathBuf)>,
) {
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
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        let is_dir_or_link = meta.file_type().is_dir() || meta.file_type().is_symlink();
        if !is_dir_or_link || !path.is_dir() {
            continue;
        }

        if scanner::has_safe_skill_marker(&path) {
            if let Ok(rel_os) = path.strip_prefix(root) {
                let rel = target_registry::normalize_relative_path(&rel_os.to_string_lossy());
                if !rel.is_empty() {
                    results.push((rel, path));
                }
            }
            continue;
        }

        if !recursive {
            continue;
        }
        // Skip embedded bundle containers (e.g. `<bundle>/skills/<nested>`).
        if path != root && path.join("skills").is_dir() {
            continue;
        }
        walk_live_target_dirs(root, &path, true, visited, results);
    }
}

/// Check whether deploying `skill_id` to `(target_id, dest_rel_path)` would
/// collide by normalized frontmatter `name:` with another active deployment or
/// unmanaged live skill already on `target_id`.
///
/// Strictly non-waking: never probes `\\wsl.localhost\...` or `\\wsl$\...`
/// roots whose WSL distribution is not currently running.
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
    check_target_deploy_collisions_for_target(store, &skill, &target, dest_rel_path)
}

/// Target-record variant of [`check_target_deploy_collisions`] that works on an
/// in-memory preview target (such as dry-run against unseeded `shared:user_agents`)
/// without requiring a persisted `deployment_targets` row.
pub(crate) fn check_target_deploy_collisions_for_target(
    store: &SkillStore,
    skill: &SkillRecord,
    target: &DeploymentTargetRecord,
    dest_rel_path: &str,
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
    let case_insensitive = target_registry::dir_uses_case_insensitive_fs(&target.skills_dir);
    let candidate_slot = target_registry::fold_relative_path_for_fs(&candidate_rel, case_insensitive);

    // Lexical non-waking check BEFORE touching `target.skills_dir` on disk.
    let target_root_stopped_wsl = hermes_profiles::is_stopped_wsl_path(&target.skills_dir).is_some();

    let deployments = store
        .list_deployments_for_target(&target.id)
        .map_err(AppError::db)?;

    let mut warnings = Vec::new();
    let mut seen_slots: HashSet<String> = HashSet::new();

    for dep in deployments {
        if !dep.enabled {
            continue;
        }
        let dep_rel = target_registry::normalize_relative_path(&dep.relative_path);
        let dep_slot = target_registry::fold_relative_path_for_fs(&dep_rel, case_insensitive);
        seen_slots.insert(dep_slot.clone());

        // Re-deploying the same skill into its own slot is not a collision.
        if dep.skill_id == skill.id && dep_slot == candidate_slot {
            continue;
        }

        let dep_frontmatter_name =
            resolve_deployment_frontmatter_name(store, &dep, &dep_rel, target_root_stopped_wsl)?;
        if normalize_identity_key(&dep_frontmatter_name) != candidate_key {
            continue;
        }

        warnings.push(IdentityCollisionWarningDto {
            frontmatter_name: dep_frontmatter_name.clone(),
            normalized_key: candidate_key.clone(),
            target_id: target.id.clone(),
            candidate_skill_id: skill.id.clone(),
            candidate_relative_path: candidate_rel.clone(),
            colliding_relative_path: dep_rel.clone(),
            colliding_path: dep.target_path.clone(),
            colliding_skill_id: Some(dep.skill_id.clone()),
            colliding_source: "tracked_deployment".to_string(),
            message: format!(
                "Frontmatter name '{}' collides with active deployment '{}' at '{}'",
                candidate_fm_name, dep.skill_id, dep_rel
            ),
        });
    }

    if !target_root_stopped_wsl {
        scan_unmanaged_target_collisions(
            target,
            skill,
            &candidate_fm_name,
            &candidate_key,
            &candidate_rel,
            &candidate_slot,
            case_insensitive,
            &mut seen_slots,
            &mut warnings,
        );
    }

    warnings.sort_by(|a, b| {
        a.colliding_relative_path
            .cmp(&b.colliding_relative_path)
            .then_with(|| a.colliding_skill_id.cmp(&b.colliding_skill_id))
            .then_with(|| a.colliding_source.cmp(&b.colliding_source))
    });

    Ok(warnings)
}

fn resolve_deployment_frontmatter_name(
    store: &SkillStore,
    dep: &target_registry::DeploymentRecord,
    dep_rel: &str,
    target_root_stopped_wsl: bool,
) -> Result<String, AppError> {
    let leaf_fallback = dep_rel.rsplit('/').next().unwrap_or(dep_rel);
    let dep_stopped_wsl =
        target_root_stopped_wsl || hermes_profiles::is_stopped_wsl_path(&dep.target_path).is_some();

    if !dep_stopped_wsl {
        let live_path = Path::new(&dep.target_path);
        if live_path.is_dir() {
            let (name, from_fm) = resolve_dir_frontmatter_name(live_path, leaf_fallback);
            if from_fm {
                return Ok(name);
            }
        }
    }

    if let Some(other_skill) = store.get_skill_by_id(&dep.skill_id).map_err(AppError::db)? {
        let slug = folder_slug_from_path(&other_skill.central_path, &other_skill.name);
        let fallback = if slug.is_empty() {
            other_skill.name.as_str()
        } else {
            slug.as_str()
        };
        let (name, _) = resolve_dir_frontmatter_name(Path::new(&other_skill.central_path), fallback);
        return Ok(name);
    }

    Ok(leaf_fallback.to_string())
}

#[allow(clippy::too_many_arguments)]
fn scan_unmanaged_target_collisions(
    target: &DeploymentTargetRecord,
    candidate_skill: &SkillRecord,
    candidate_fm_name: &str,
    candidate_key: &str,
    candidate_rel: &str,
    candidate_slot: &str,
    case_insensitive: bool,
    seen_slots: &mut HashSet<String>,
    warnings: &mut Vec<IdentityCollisionWarningDto>,
) {
    let root = Path::new(&target.skills_dir);
    if !root.is_dir() {
        return;
    }

    for (rel, dir_path) in collect_live_target_skill_dirs(root, target.recursive_scan) {
        let slot = target_registry::fold_relative_path_for_fs(&rel, case_insensitive);
        if slot == candidate_slot || !seen_slots.insert(slot) {
            continue;
        }

        let leaf_fallback = rel.rsplit('/').next().unwrap_or(&rel);
        let (live_name, _) = resolve_dir_frontmatter_name(&dir_path, leaf_fallback);
        if normalize_identity_key(&live_name) != candidate_key {
            continue;
        }

        warnings.push(IdentityCollisionWarningDto {
            frontmatter_name: live_name,
            normalized_key: candidate_key.to_string(),
            target_id: target.id.clone(),
            candidate_skill_id: candidate_skill.id.clone(),
            candidate_relative_path: candidate_rel.to_string(),
            colliding_relative_path: rel.clone(),
            colliding_path: dir_path.to_string_lossy().to_string(),
            colliding_skill_id: None,
            colliding_source: "unmanaged_live_entry".to_string(),
            message: format!(
                "Frontmatter name '{}' collides with unmanaged skill at '{}'",
                candidate_fm_name, rel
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
}
