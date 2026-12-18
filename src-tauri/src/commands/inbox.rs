//! Unified Target Discovery, Read-Only Target Scanning, Inbox Review Queue,
//! and Nested-Path Adopt-and-Link (Stage 2 Track 3 · sm-w5y.5).
//!
//! All target scans are strictly read-only on disk (Owner Decision #2), honor
//! the WSL non-wake invariant (`wsl.exe -l --running`), and serialize DB
//! persistence per `target_id` inside one write transaction so user
//! dispositions (`ignored`, `external_owned`) and tracked deployments survive
//! rescans and offline roots (`CODEX-11`, `CODEX-12`, `CODEX-13`, `M4`).

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use serde::{Deserialize, Serialize};
use tauri::State;

use crate::core::target_registry::hermes_profiles::{
    self, BundledManifest, HubLockIndex, ProvenanceHintDto, TargetRootAccessibility,
};
use crate::core::target_registry::{
    self, DeploymentRecord, DeploymentTargetRecord, OwnershipClass, TargetEntryRecord, TargetKind,
    UserDisposition,
};
use crate::core::{
    baseline, central_repo, content_hash, error::AppError, file_watcher, path_guard, scanner,
    skill_metadata, skill_placement,
    skill_store::{SkillRecord, SkillStore},
    sync_engine::{self, EntryKind, ReplacePolicy, SyncMode},
    sync_metadata, tool_adapters,
};

/// Non-dot runtime/dependency directories skipped while scanning any target root.
const NON_DOT_SCAN_SKIP_DIRS: &[&str] = &["node_modules", "__pycache__", "venv"];

/// Process-wide per-target mutex map serializing `scan -> reconcile` so
/// concurrent scans of the same target cannot interleave stale observations (M4).
static TARGET_SCAN_LOCKS: OnceLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> = OnceLock::new();

fn target_scan_lock(target_id: &str) -> Arc<Mutex<()>> {
    let map = TARGET_SCAN_LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .entry(target_id.to_string())
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

// ── Public DTOs ──

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetScanSummaryDto {
    pub target_id: String,
    pub display_name: String,
    pub kind: TargetKind,
    pub agent_key: String,
    pub complete: bool,
    pub skipped_offline: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skip_reason: Option<String>,
    pub tracked_deployments: usize,
    pub reconciled_symlinks: usize,
    pub agent_authored_count: usize,
    pub vendor_bundled_count: usize,
    pub vendor_bundled_edited_count: usize,
    pub library_match_count: usize,
    pub library_diverged_count: usize,
    pub third_party_count: usize,
    pub pruned_entries: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxItemDto {
    pub id: String,
    pub target_id: String,
    pub target_kind: TargetKind,
    pub target_display_name: String,
    pub agent_key: String,
    pub instance_key: Option<String>,
    pub relative_path: String,
    pub found_path: String,
    pub frontmatter_name: Option<String>,
    pub fingerprint: Option<String>,
    pub ownership_class: OwnershipClass,
    pub matched_skill_id: Option<String>,
    pub matched_skill_name: Option<String>,
    pub user_disposition: UserDisposition,
    pub first_seen_at: i64,
    pub last_seen_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provenance: Option<ProvenanceHintDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxTargetSummaryDto {
    pub target_id: String,
    pub display_name: String,
    pub kind: TargetKind,
    pub agent_key: String,
    pub instance_key: Option<String>,
    pub inbox_count: usize,
    pub agent_authored_count: usize,
    pub vendor_bundled_edited_count: usize,
    pub library_diverged_count: usize,
    pub library_match_count: usize,
    pub vendor_bundled_count: usize,
    pub third_party_count: usize,
    pub ignored_count: usize,
    pub external_owned_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxListDto {
    pub items: Vec<InboxItemDto>,
    pub total_items: usize,
    pub library_match_count: usize,
    pub vendor_bundled_count: usize,
    pub third_party_count: usize,
    pub ignored_count: usize,
    pub external_owned_count: usize,
    pub targets: Vec<InboxTargetSummaryDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdoptResultDto {
    pub skill_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployment_id: Option<String>,
    pub skill_slug: String,
    pub skill_name: String,
    pub central_path: String,
    pub target_id: String,
    pub target_path: String,
    pub relative_path: String,
    pub binding_mode: String,
    pub ownership_class: OwnershipClass,
    pub dry_run: bool,
}

// ── Target discovery & listing ──

pub fn discover_hermes_profiles_internal(
    store: &SkillStore,
) -> Result<Vec<DeploymentTargetRecord>, AppError> {
    hermes_profiles::discover_and_register_hermes_profiles(store).map_err(AppError::io)
}

pub fn register_agent_instance_target_internal(
    store: &SkillStore,
    agent_key: &str,
    instance_key: &str,
    display_name: &str,
    skills_dir: &str,
    recursive_scan: bool,
    sync_mode_override: Option<String>,
) -> Result<DeploymentTargetRecord, AppError> {
    hermes_profiles::register_agent_instance_target(
        store,
        agent_key,
        instance_key,
        display_name,
        skills_dir,
        recursive_scan,
        sync_mode_override,
    )
    .map_err(|err| AppError::invalid_input(err.to_string()))
}

pub fn list_deployment_targets_internal(
    store: &SkillStore,
    kind: Option<TargetKind>,
    include_hidden: bool,
) -> Result<Vec<DeploymentTargetRecord>, AppError> {
    let targets = match kind {
        Some(k) => store
            .list_deployment_targets_by_kind(k)
            .map_err(AppError::db)?,
        None => store.list_deployment_targets().map_err(AppError::db)?,
    };

    Ok(targets
        .into_iter()
        .filter(|target| include_hidden || !target.hidden)
        .collect())
}

pub fn set_target_auto_link_identical_internal(
    store: &SkillStore,
    target_id: &str,
    enabled: bool,
) -> Result<DeploymentTargetRecord, AppError> {
    let updated = store
        .set_target_auto_link_identical(target_id, enabled)
        .map_err(AppError::db)?;
    if !updated {
        return Err(AppError::not_found(format!(
            "Deployment target not found: {target_id}"
        )));
    }
    store
        .get_deployment_target(target_id)
        .map_err(AppError::db)?
        .ok_or_else(|| AppError::not_found(format!("Deployment target not found: {target_id}")))
}

pub fn set_deployment_target_enabled_internal(
    store: &SkillStore,
    target_id: &str,
    enabled: bool,
) -> Result<DeploymentTargetRecord, AppError> {
    let updated = store
        .set_deployment_target_enabled(target_id, enabled)
        .map_err(AppError::db)?;
    if !updated {
        return Err(AppError::not_found(format!(
            "Deployment target not found: {target_id}"
        )));
    }
    store
        .get_deployment_target(target_id)
        .map_err(AppError::db)?
        .ok_or_else(|| AppError::not_found(format!("Deployment target not found: {target_id}")))
}

// ── Read-only target scanner & classifier ──

struct ObservedSkill {
    relative_path: String,
    found_path: String,
    leaf_name: String,
    is_link: bool,
    mode: &'static str,
    frontmatter_name: Option<String>,
    raw_hash: Option<String>,
    eol_hash: Option<String>,
}

struct ObservedDangling {
    relative_path: String,
    found_path: String,
}

struct ObservedRedirectedLink {
    relative_path: String,
    found_path: String,
    mode: &'static str,
}

struct WalkOutcome {
    skills: Vec<ObservedSkill>,
    dangling: Vec<ObservedDangling>,
    redirected_links: Vec<ObservedRedirectedLink>,
    had_io_errors: bool,
}

fn should_skip_scan_name(name: &str) -> bool {
    name.starts_with('.') || NON_DOT_SCAN_SKIP_DIRS.contains(&name)
}

fn is_embedded_bundle_container(root: &Path, dir: &Path) -> bool {
    dir != root && dir.join("skills").is_dir()
}

fn detect_entry_mode(path: &Path) -> &'static str {
    match sync_engine::entry_kind(path) {
        Ok(EntryKind::Junction) => "junction",
        Ok(EntryKind::Symlink) => "symlink",
        _ => "copy",
    }
}

fn is_link_kind(kind: EntryKind) -> bool {
    matches!(kind, EntryKind::Symlink | EntryKind::Junction)
}

fn rel_key(rel: &str, case_insensitive: bool) -> String {
    let normalized = target_registry::normalize_relative_path(rel);
    if case_insensitive {
        normalized.to_lowercase()
    } else {
        normalized
    }
}

fn walk_target_root_readonly(skills_root: &Path, recursive: bool) -> WalkOutcome {
    let mut outcome = WalkOutcome {
        skills: Vec::new(),
        dangling: Vec::new(),
        redirected_links: Vec::new(),
        had_io_errors: false,
    };
    let canon_root = dunce::canonicalize(skills_root).ok();
    let mut visited = HashSet::new();

    walk_target_dir_recursive(
        skills_root,
        canon_root.as_deref(),
        skills_root,
        recursive,
        &mut visited,
        &mut outcome,
    );

    outcome
        .skills
        .sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
    outcome
}

fn walk_target_dir_recursive(
    root: &Path,
    canon_root: Option<&Path>,
    dir: &Path,
    recursive: bool,
    visited: &mut HashSet<PathBuf>,
    out: &mut WalkOutcome,
) {
    let canon_dir = dunce::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    if !visited.insert(canon_dir) {
        return;
    }

    let entries = match std::fs::read_dir(dir) {
        Ok(iter) => iter,
        Err(err) => {
            if err.kind() != std::io::ErrorKind::NotFound {
                out.had_io_errors = true;
            }
            return;
        }
    };

    for entry_res in entries {
        let entry = match entry_res {
            Ok(e) => e,
            Err(_) => {
                out.had_io_errors = true;
                continue;
            }
        };

        let name = entry.file_name().to_string_lossy().to_string();
        if should_skip_scan_name(&name) {
            continue;
        }

        let path = entry.path();
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(_) => {
                out.had_io_errors = true;
                continue;
            }
        };

        let entry_kind = match sync_engine::entry_kind(&path) {
            Ok(k) => k,
            Err(_) => {
                out.had_io_errors = true;
                continue;
            }
        };

        let rel_path = path
            .strip_prefix(root)
            .ok()
            .map(|rel| target_registry::normalize_relative_path(&rel.to_string_lossy()))
            .unwrap_or_default();
        if rel_path.is_empty() {
            continue;
        }

        if is_link_kind(entry_kind) || meta.file_type().is_symlink() {
            let mode = match entry_kind {
                EntryKind::Junction => "junction",
                _ => "symlink",
            };
            match std::fs::metadata(&path) {
                Err(_) => {
                    out.dangling.push(ObservedDangling {
                        relative_path: rel_path,
                        found_path: path.to_string_lossy().to_string(),
                    });
                }
                Ok(target_meta) if target_meta.is_dir() => {
                    if scanner::has_safe_skill_marker(&path)
                        && skill_metadata::is_valid_skill_dir(&path)
                    {
                        let parsed = skill_metadata::parse_skill_md(&path);
                        let raw_hash = content_hash::hash_directory(&path).ok();
                        let eol_hash = content_hash::hash_directory_eol_insensitive(&path).ok();
                        out.skills.push(ObservedSkill {
                            relative_path: rel_path,
                            found_path: path.to_string_lossy().to_string(),
                            leaf_name: name,
                            is_link: true,
                            mode,
                            frontmatter_name: parsed.name,
                            raw_hash,
                            eol_hash,
                        });
                    } else if recursive {
                        // Only recurse through an in-tree category symlink strictly inside `root`.
                        // Never traverse symlinks pointing outside the target root.
                        let stays_in_root = canon_root.is_some_and(|cr| {
                            dunce::canonicalize(&path)
                                .ok()
                                .is_some_and(|ct| ct.starts_with(cr) && ct != cr)
                        });
                        if stays_in_root && !is_embedded_bundle_container(root, &path) {
                            walk_target_dir_recursive(
                                root, canon_root, &path, true, visited, out,
                            );
                        } else {
                            out.redirected_links.push(ObservedRedirectedLink {
                                relative_path: rel_path,
                                found_path: path.to_string_lossy().to_string(),
                                mode,
                            });
                        }
                    } else {
                        out.redirected_links.push(ObservedRedirectedLink {
                            relative_path: rel_path,
                            found_path: path.to_string_lossy().to_string(),
                            mode,
                        });
                    }
                }
                Ok(_) => {
                    out.redirected_links.push(ObservedRedirectedLink {
                        relative_path: rel_path,
                        found_path: path.to_string_lossy().to_string(),
                        mode,
                    });
                }
            }
            continue;
        }

        if !meta.file_type().is_dir() {
            continue;
        }

        if scanner::has_safe_skill_marker(&path) && skill_metadata::is_valid_skill_dir(&path) {
            let parsed = skill_metadata::parse_skill_md(&path);
            let raw_hash = content_hash::hash_directory(&path).ok();
            let eol_hash = content_hash::hash_directory_eol_insensitive(&path).ok();
            out.skills.push(ObservedSkill {
                relative_path: rel_path,
                found_path: path.to_string_lossy().to_string(),
                leaf_name: name,
                is_link: false,
                mode: "copy",
                frontmatter_name: parsed.name,
                raw_hash,
                eol_hash,
            });
            continue;
        }

        if recursive && !is_embedded_bundle_container(root, &path) {
            walk_target_dir_recursive(root, canon_root, &path, true, visited, out);
        }
    }
}

/// Precomputed central library index for O(1) symlink containment checks and
/// real-directory hash/slug classification during target scans.
struct LibraryIndex<'a> {
    central_root_canon: Option<PathBuf>,
    canonical_by_id: HashMap<&'a str, PathBuf>,
    by_canonical_central: HashMap<PathBuf, &'a SkillRecord>,
    by_raw_hash: HashMap<&'a str, Vec<&'a SkillRecord>>,
    by_slug_lower: HashMap<String, Vec<&'a SkillRecord>>,
    all_managed: &'a [SkillRecord],
    eol_hashes: HashMap<&'a str, Option<String>>,
    eol_index_populated: bool,
    by_eol_hash: HashMap<String, Vec<&'a SkillRecord>>,
}

impl<'a> LibraryIndex<'a> {
    fn new(all_managed: &'a [SkillRecord]) -> Self {
        let central_root_canon = dunce::canonicalize(central_repo::skills_dir()).ok();
        let mut canonical_by_id = HashMap::with_capacity(all_managed.len());
        let mut by_canonical_central = HashMap::with_capacity(all_managed.len());
        let mut by_raw_hash: HashMap<&'a str, Vec<&'a SkillRecord>> = HashMap::new();
        let mut by_slug_lower: HashMap<String, Vec<&'a SkillRecord>> = HashMap::new();

        for skill in all_managed {
            if let Ok(canon) = dunce::canonicalize(&skill.central_path) {
                canonical_by_id.insert(skill.id.as_str(), canon.clone());
                by_canonical_central.entry(canon).or_insert(skill);
            }

            if let Some(hash) = skill.content_hash.as_deref() {
                by_raw_hash.entry(hash).or_default().push(skill);
            }

            if let Some(dir_name) = Path::new(&skill.central_path)
                .file_name()
                .map(|n| n.to_string_lossy().to_ascii_lowercase())
            {
                by_slug_lower.entry(dir_name).or_default().push(skill);
            }

            let name_lower = skill.name.trim().to_ascii_lowercase();
            if !name_lower.is_empty() {
                let list = by_slug_lower.entry(name_lower).or_default();
                if !list.iter().any(|s| s.id == skill.id) {
                    list.push(skill);
                }
            }

            if let Some(sanitized) = skill_metadata::sanitize_skill_name(&skill.name) {
                let sanitized_lower = sanitized.to_ascii_lowercase();
                let list = by_slug_lower.entry(sanitized_lower).or_default();
                if !list.iter().any(|s| s.id == skill.id) {
                    list.push(skill);
                }
            }
        }

        Self {
            central_root_canon,
            canonical_by_id,
            by_canonical_central,
            by_raw_hash,
            by_slug_lower,
            all_managed,
            eol_hashes: HashMap::new(),
            eol_index_populated: false,
            by_eol_hash: HashMap::new(),
        }
    }

    /// Match a symlink/junction strictly when its canonical destination lies
    /// inside `central_repo::skills_dir()` and equals a known managed skill.
    fn match_central_symlink(&self, link_path: &Path) -> Option<&'a SkillRecord> {
        let central_root = self.central_root_canon.as_ref()?;
        let resolved = dunce::canonicalize(link_path).ok()?;
        if !resolved.starts_with(central_root) || resolved == *central_root {
            return None;
        }
        self.by_canonical_central.get(&resolved).copied()
    }

    fn symlink_matches_skill(&self, link_path: &Path, skill_id: &str) -> bool {
        let Some(expected) = self.canonical_by_id.get(skill_id) else {
            return false;
        };
        dunce::canonicalize(link_path)
            .ok()
            .is_some_and(|resolved| &resolved == expected)
    }

    fn eol_hash_for_skill(&mut self, skill: &'a SkillRecord) -> Option<String> {
        if let Some(cached) = self.eol_hashes.get(skill.id.as_str()) {
            return cached.clone();
        }
        let computed = content_hash::hash_directory_eol_insensitive(Path::new(&skill.central_path))
            .ok();
        self.eol_hashes.insert(skill.id.as_str(), computed.clone());
        computed
    }

    fn ensure_eol_hash_index(&mut self) {
        if self.eol_index_populated {
            return;
        }
        self.eol_index_populated = true;
        for skill in self.all_managed {
            if let Some(hash) = self.eol_hash_for_skill(skill) {
                self.by_eol_hash.entry(hash).or_default().push(skill);
            }
        }
    }

    fn pick_preferred<'b>(
        candidates: &[&'b SkillRecord],
        leaf_name: &str,
        frontmatter_name: Option<&str>,
    ) -> Option<&'b SkillRecord> {
        if candidates.is_empty() {
            return None;
        }
        if candidates.len() == 1 {
            return Some(candidates[0]);
        }
        let leaf_lower = leaf_name.to_ascii_lowercase();
        let fm_lower = frontmatter_name.map(|n| n.trim().to_ascii_lowercase());
        candidates
            .iter()
            .copied()
            .find(|s| {
                let dir_matches = Path::new(&s.central_path)
                    .file_name()
                    .is_some_and(|n| n.to_string_lossy().to_ascii_lowercase() == leaf_lower);
                let fm_matches = fm_lower
                    .as_deref()
                    .is_some_and(|fm| s.name.trim().to_ascii_lowercase() == fm);
                dir_matches || fm_matches
            })
            .or_else(|| Some(candidates[0]))
    }

    /// Classify an unmanaged real directory against the central library:
    /// - Exact raw or CRLF-folded hash match -> `(OwnershipClass::LibraryMatch, Some(skill_id))`
    /// - Same slug or frontmatter `name:` with different content -> `(OwnershipClass::LibraryDiverged, Some(skill_id))`
    /// - No match -> `(OwnershipClass::AgentAuthored, None)`
    fn classify_real_dir(&mut self, obs: &ObservedSkill) -> (OwnershipClass, Option<String>) {
        // 1. Exact raw byte-hash match.
        if let Some(raw_hash) = obs.raw_hash.as_deref() {
            if let Some(candidates) = self.by_raw_hash.get(raw_hash) {
                if let Some(best) =
                    Self::pick_preferred(candidates, &obs.leaf_name, obs.frontmatter_name.as_deref())
                {
                    return (OwnershipClass::LibraryMatch, Some(best.id.clone()));
                }
            }
        }

        // 2. Gather slug/frontmatter-name candidates and check folded EOL hash on them first.
        let mut slug_candidates: Vec<&'a SkillRecord> = Vec::new();
        let mut push_unique = |list: &[&'a SkillRecord]| {
            for &skill in list {
                if !slug_candidates.iter().any(|s| s.id == skill.id) {
                    slug_candidates.push(skill);
                }
            }
        };

        let leaf_lower = obs.leaf_name.to_ascii_lowercase();
        if let Some(list) = self.by_slug_lower.get(&leaf_lower) {
            push_unique(list);
        }
        if let Some(fm) = obs.frontmatter_name.as_deref() {
            let fm_lower = fm.trim().to_ascii_lowercase();
            if let Some(list) = self.by_slug_lower.get(&fm_lower) {
                push_unique(list);
            }
            if let Some(sanitized) = skill_metadata::sanitize_skill_name(fm) {
                let s_lower = sanitized.to_ascii_lowercase();
                if let Some(list) = self.by_slug_lower.get(&s_lower) {
                    push_unique(list);
                }
            }
        }

        if let Some(obs_eol) = obs.eol_hash.as_deref() {
            for &candidate in &slug_candidates {
                if self.eol_hash_for_skill(candidate).as_deref() == Some(obs_eol) {
                    return (OwnershipClass::LibraryMatch, Some(candidate.id.clone()));
                }
            }

            // Full folded-hash lookup catches renamed copies with identical content.
            self.ensure_eol_hash_index();
            if let Some(candidates) = self.by_eol_hash.get(obs_eol) {
                if let Some(best) =
                    Self::pick_preferred(candidates, &obs.leaf_name, obs.frontmatter_name.as_deref())
                {
                    return (OwnershipClass::LibraryMatch, Some(best.id.clone()));
                }
            }
        }

        if let Some(best) =
            Self::pick_preferred(&slug_candidates, &obs.leaf_name, obs.frontmatter_name.as_deref())
        {
            return (OwnershipClass::LibraryDiverged, Some(best.id.clone()));
        }

        (OwnershipClass::AgentAuthored, None)
    }
}

/// Strictly read-only scan of one registered `deployment_target` (`Owner Decision #2`).
///
/// Never modifies files, directories, or symlinks on disk. Respects the WSL
/// non-wake rule and preserves existing DB `deployments` and `target_entries`
/// whenever the target root is offline or a stopped WSL distro.
pub fn scan_deployment_target_internal(
    store: &SkillStore,
    target_id: &str,
) -> Result<TargetScanSummaryDto, AppError> {
    let lock = target_scan_lock(target_id);
    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());

    let target = store
        .get_deployment_target(target_id)
        .map_err(AppError::db)?
        .ok_or_else(|| AppError::not_found(format!("Deployment target not found: {target_id}")))?;

    match hermes_profiles::check_target_root_accessibility(&target.skills_dir) {
        TargetRootAccessibility::WslDistroStopped(distro) => {
            return Ok(TargetScanSummaryDto {
                target_id: target.id,
                display_name: target.display_name,
                kind: target.kind,
                agent_key: target.agent_key,
                complete: false,
                skipped_offline: true,
                skip_reason: Some(format!("wsl_distro_stopped:{distro}")),
                tracked_deployments: 0,
                reconciled_symlinks: 0,
                agent_authored_count: 0,
                vendor_bundled_count: 0,
                vendor_bundled_edited_count: 0,
                library_match_count: 0,
                library_diverged_count: 0,
                third_party_count: 0,
                pruned_entries: 0,
            });
        }
        TargetRootAccessibility::Inaccessible => {
            return Ok(TargetScanSummaryDto {
                target_id: target.id,
                display_name: target.display_name,
                kind: target.kind,
                agent_key: target.agent_key,
                complete: false,
                skipped_offline: true,
                skip_reason: Some("root_inaccessible".to_string()),
                tracked_deployments: 0,
                reconciled_symlinks: 0,
                agent_authored_count: 0,
                vendor_bundled_count: 0,
                vendor_bundled_edited_count: 0,
                library_match_count: 0,
                library_diverged_count: 0,
                third_party_count: 0,
                pruned_entries: 0,
            });
        }
        TargetRootAccessibility::Accessible => {}
    }

    let observed_at_ms = chrono::Utc::now().timestamp_millis();
    let skills_root = Path::new(&target.skills_dir);
    let recursive = target.recursive_scan || target.agent_key == "hermes";
    let walk = walk_target_root_readonly(skills_root, recursive);
    let scan_complete = !walk.had_io_errors;

    let bundled_manifest = BundledManifest::load(skills_root);
    let hub_lock = HubLockIndex::load(skills_root);

    let all_managed = store.get_all_skills().map_err(AppError::db)?;
    let mut index = LibraryIndex::new(&all_managed);
    let case_insensitive = target_registry::path_uses_case_insensitive_segments(&target.skills_dir);

    // Pre-classify each observed skill off the SQLite write lock so disk hashing
    // never holds the DB mutex.
    struct PreclassifiedSkill {
        obs: ObservedSkill,
        central_link_skill_id: Option<String>,
        central_link_source_hash: Option<String>,
        real_dir_class: Option<(OwnershipClass, Option<String>)>,
    }

    let mut preclassified = Vec::with_capacity(walk.skills.len());
    for obs in walk.skills {
        if obs.is_link {
            let matched = index.match_central_symlink(Path::new(&obs.found_path));
            let central_link_skill_id = matched.map(|m| m.id.clone());
            let central_link_source_hash = matched.and_then(|m| m.content_hash.clone());
            preclassified.push(PreclassifiedSkill {
                obs,
                central_link_skill_id,
                central_link_source_hash,
                real_dir_class: None,
            });
        } else {
            let classification = if let Some(origin_hash) =
                bundled_manifest.lookup(obs.frontmatter_name.as_deref(), &obs.leaf_name)
            {
                let untouched = origin_hash.is_some_and(|hash| {
                    hermes_profiles::hermes_matches_origin_hash(Path::new(&obs.found_path), hash)
                });
                if untouched {
                    (OwnershipClass::VendorBundled, None)
                } else {
                    (OwnershipClass::VendorBundledEdited, None)
                }
            } else if hub_lock.is_hub_installed(
                &obs.relative_path,
                obs.frontmatter_name.as_deref(),
                &obs.leaf_name,
            ) {
                (OwnershipClass::ThirdParty, None)
            } else {
                index.classify_real_dir(&obs)
            };

            preclassified.push(PreclassifiedSkill {
                obs,
                central_link_skill_id: None,
                central_link_source_hash: None,
                real_dir_class: Some(classification),
            });
        }
    }

    let now = chrono::Utc::now().timestamp_millis();
    let mut summary = TargetScanSummaryDto {
        target_id: target.id.clone(),
        display_name: target.display_name.clone(),
        kind: target.kind,
        agent_key: target.agent_key.clone(),
        complete: scan_complete,
        skipped_offline: false,
        skip_reason: None,
        tracked_deployments: 0,
        reconciled_symlinks: 0,
        agent_authored_count: 0,
        vendor_bundled_count: 0,
        vendor_bundled_edited_count: 0,
        library_match_count: 0,
        library_diverged_count: 0,
        third_party_count: 0,
        pruned_entries: 0,
    };

    store
        .in_write_transaction(|conn| {
            let existing_deployments =
                target_registry::list_deployments_for_target_in_conn(conn, &target.id)?;
            let existing_entries =
                target_registry::list_target_entries_in_conn(conn, Some(&target.id))?;

            let mut dep_by_key: HashMap<String, &DeploymentRecord> = HashMap::new();
            for dep in &existing_deployments {
                dep_by_key.insert(rel_key(&dep.relative_path, case_insensitive), dep);
            }

            let mut entry_by_key: HashMap<String, &TargetEntryRecord> = HashMap::new();
            for entry in &existing_entries {
                entry_by_key.insert(rel_key(&entry.relative_path, case_insensitive), entry);
            }

            let mut seen_deployment_ids: HashSet<String> = HashSet::new();
            let mut seen_entry_keys: HashSet<String> = HashSet::new();

            for item in &preclassified {
                let obs = &item.obs;
                let key = rel_key(&obs.relative_path, case_insensitive);
                let existing_entry = entry_by_key.get(&key).copied();

                // 1. Preserve existing tracked deployments (`CODEX-12`).
                if let Some(existing_dep) = dep_by_key.get(&key).copied() {
                    seen_deployment_ids.insert(existing_dep.id.clone());
                    summary.tracked_deployments += 1;

                    let (status, last_error, mode) = if obs.is_link {
                        if index
                            .symlink_matches_skill(Path::new(&obs.found_path), &existing_dep.skill_id)
                        {
                            ("ok".to_string(), None, obs.mode.to_string())
                        } else {
                            (
                                "foreign_replaced".to_string(),
                                Some(
                                    "Symlink target no longer points to bound library skill"
                                        .to_string(),
                                ),
                                obs.mode.to_string(),
                            )
                        }
                    } else if matches!(existing_dep.mode.as_str(), "symlink" | "junction") {
                        (
                            "foreign_replaced".to_string(),
                            Some(
                                "Symlink deployment was replaced by a real directory".to_string(),
                            ),
                            existing_dep.mode.clone(),
                        )
                    } else {
                        ("ok".to_string(), None, "copy".to_string())
                    };

                    let updated = DeploymentRecord {
                        id: existing_dep.id.clone(),
                        skill_id: existing_dep.skill_id.clone(),
                        target_id: target.id.clone(),
                        relative_path: existing_dep.relative_path.clone(),
                        target_path: obs.found_path.clone(),
                        mode,
                        enabled: existing_dep.enabled,
                        status,
                        synced_at: existing_dep.synced_at,
                        last_error,
                        source_hash: existing_dep.source_hash.clone(),
                        deployed_tree_oid: existing_dep.deployed_tree_oid.clone(),
                    };
                    target_registry::upsert_deployment_with_legacy_sync_in_conn(
                        conn, &updated, false,
                    )?;

                    if let Some(shadow) = existing_entry {
                        if matches!(
                            shadow.user_disposition,
                            UserDisposition::ExternalOwned | UserDisposition::Ignored
                        ) {
                            seen_entry_keys.insert(key);
                        } else {
                            target_registry::delete_target_entry_in_conn(conn, &shadow.id)?;
                        }
                    }
                    continue;
                }

                // 2. Honor protected user dispositions (`ExternalOwned` / `Ignored`, `CODEX-11`).
                if let Some(existing) = existing_entry {
                    if matches!(
                        existing.user_disposition,
                        UserDisposition::ExternalOwned | UserDisposition::Ignored
                    ) {
                        seen_entry_keys.insert(key);
                        let observation = TargetEntryRecord {
                            id: existing.id.clone(),
                            target_id: target.id.clone(),
                            relative_path: existing.relative_path.clone(),
                            found_path: obs.found_path.clone(),
                            frontmatter_name: obs
                                .frontmatter_name
                                .clone()
                                .or_else(|| existing.frontmatter_name.clone()),
                            fingerprint: obs.eol_hash.clone().or_else(|| obs.raw_hash.clone()),
                            ownership_class: existing.ownership_class,
                            matched_skill_id: existing.matched_skill_id.clone(),
                            user_disposition: existing.user_disposition,
                            first_seen_at: existing.first_seen_at,
                            last_seen_at: now,
                        };
                        target_registry::upsert_target_entry_observation_in_conn(
                            conn,
                            &observation,
                        )?;
                        continue;
                    }
                }

                // 3. Untracked symlink or junction.
                if obs.is_link {
                    if let Some(skill_id) = item.central_link_skill_id.as_deref() {
                        let dep = DeploymentRecord {
                            id: uuid::Uuid::new_v4().to_string(),
                            skill_id: skill_id.to_string(),
                            target_id: target.id.clone(),
                            relative_path: obs.relative_path.clone(),
                            target_path: obs.found_path.clone(),
                            mode: obs.mode.to_string(),
                            enabled: true,
                            status: "ok".to_string(),
                            synced_at: Some(now),
                            last_error: None,
                            source_hash: item.central_link_source_hash.clone(),
                            deployed_tree_oid: None,
                        };
                        let saved = target_registry::upsert_deployment_with_legacy_sync_in_conn(
                            conn, &dep, false,
                        )?;
                        seen_deployment_ids.insert(saved.id);
                        summary.reconciled_symlinks += 1;
                        summary.tracked_deployments += 1;
                        if let Some(shadow) = existing_entry {
                            target_registry::delete_target_entry_in_conn(conn, &shadow.id)?;
                        }
                    } else {
                        // Foreign symlink pointing outside central library: strictly ThirdParty,
                        // NEVER fall back to name/hash library matching (`CODEX-12`).
                        seen_entry_keys.insert(key);
                        summary.third_party_count += 1;
                        let entry = TargetEntryRecord {
                            id: existing_entry
                                .map(|e| e.id.clone())
                                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
                            target_id: target.id.clone(),
                            relative_path: obs.relative_path.clone(),
                            found_path: obs.found_path.clone(),
                            frontmatter_name: obs.frontmatter_name.clone(),
                            fingerprint: obs.eol_hash.clone().or_else(|| obs.raw_hash.clone()),
                            ownership_class: OwnershipClass::ThirdParty,
                            matched_skill_id: None,
                            user_disposition: UserDisposition::Inbox,
                            first_seen_at: existing_entry.map(|e| e.first_seen_at).unwrap_or(now),
                            last_seen_at: now,
                        };
                        target_registry::upsert_target_entry_observation_in_conn(conn, &entry)?;
                    }
                    continue;
                }

                // 4. Untracked real directory.
                let (ownership_class, matched_skill_id) = item
                    .real_dir_class
                    .clone()
                    .unwrap_or((OwnershipClass::AgentAuthored, None));

                match ownership_class {
                    OwnershipClass::AgentAuthored => summary.agent_authored_count += 1,
                    OwnershipClass::VendorBundled => summary.vendor_bundled_count += 1,
                    OwnershipClass::VendorBundledEdited => summary.vendor_bundled_edited_count += 1,
                    OwnershipClass::LibraryMatch => summary.library_match_count += 1,
                    OwnershipClass::LibraryDiverged => summary.library_diverged_count += 1,
                    OwnershipClass::ThirdParty => summary.third_party_count += 1,
                    OwnershipClass::Archived | OwnershipClass::Stray => {}
                }

                seen_entry_keys.insert(key);
                let entry = TargetEntryRecord {
                    id: existing_entry
                        .map(|e| e.id.clone())
                        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
                    target_id: target.id.clone(),
                    relative_path: obs.relative_path.clone(),
                    found_path: obs.found_path.clone(),
                    frontmatter_name: obs.frontmatter_name.clone(),
                    fingerprint: obs.eol_hash.clone().or_else(|| obs.raw_hash.clone()),
                    ownership_class,
                    matched_skill_id,
                    user_disposition: UserDisposition::Inbox,
                    first_seen_at: existing_entry.map(|e| e.first_seen_at).unwrap_or(now),
                    last_seen_at: now,
                };
                target_registry::upsert_target_entry_observation_in_conn(conn, &entry)?;
            }

            // 5. Mark redirected non-skill symlinks replacing tracked deployments as `foreign_replaced`.
            for redirected in &walk.redirected_links {
                let key = rel_key(&redirected.relative_path, case_insensitive);
                if let Some(existing_dep) = dep_by_key.get(&key).copied() {
                    if seen_deployment_ids.insert(existing_dep.id.clone()) {
                        let updated = DeploymentRecord {
                            id: existing_dep.id.clone(),
                            skill_id: existing_dep.skill_id.clone(),
                            target_id: target.id.clone(),
                            relative_path: existing_dep.relative_path.clone(),
                            target_path: redirected.found_path.clone(),
                            mode: redirected.mode.to_string(),
                            enabled: existing_dep.enabled,
                            status: "foreign_replaced".to_string(),
                            synced_at: existing_dep.synced_at,
                            last_error: Some(
                                "Symlink target no longer points to a valid library skill"
                                    .to_string(),
                            ),
                            source_hash: existing_dep.source_hash.clone(),
                            deployed_tree_oid: existing_dep.deployed_tree_oid.clone(),
                        };
                        target_registry::upsert_deployment_with_legacy_sync_in_conn(
                            conn, &updated, false,
                        )?;
                    }
                }
            }

            // 6. Mark dangling tracked symlinks/junctions as `missing` (`CODEX-13`).
            for item in &walk.dangling {
                let key = rel_key(&item.relative_path, case_insensitive);
                if let Some(existing_dep) = dep_by_key.get(&key).copied() {
                    if seen_deployment_ids.insert(existing_dep.id.clone()) {
                        let updated = DeploymentRecord {
                            id: existing_dep.id.clone(),
                            skill_id: existing_dep.skill_id.clone(),
                            target_id: target.id.clone(),
                            relative_path: existing_dep.relative_path.clone(),
                            target_path: item.found_path.clone(),
                            mode: existing_dep.mode.clone(),
                            enabled: existing_dep.enabled,
                            status: "missing".to_string(),
                            synced_at: existing_dep.synced_at,
                            last_error: Some("Dangling symlink or junction target".to_string()),
                            source_hash: existing_dep.source_hash.clone(),
                            deployed_tree_oid: existing_dep.deployed_tree_oid.clone(),
                        };
                        target_registry::upsert_deployment_with_legacy_sync_in_conn(
                            conn, &updated, false,
                        )?;
                    }
                }
                if entry_by_key.contains_key(&key) {
                    seen_entry_keys.insert(key);
                }
            }

            // 7. Only reconcile vanished rows when the scan was 100% accessible & complete (`CODEX-13`, `M4`).
            if scan_complete {
                for existing_dep in &existing_deployments {
                    let committed_after_scan = existing_dep
                        .synced_at
                        .is_some_and(|ts| ts > observed_at_ms);
                    if !seen_deployment_ids.contains(&existing_dep.id) && !committed_after_scan {
                        let updated = DeploymentRecord {
                            id: existing_dep.id.clone(),
                            skill_id: existing_dep.skill_id.clone(),
                            target_id: target.id.clone(),
                            relative_path: existing_dep.relative_path.clone(),
                            target_path: existing_dep.target_path.clone(),
                            mode: existing_dep.mode.clone(),
                            enabled: existing_dep.enabled,
                            status: "missing".to_string(),
                            synced_at: existing_dep.synced_at,
                            last_error: Some("Deployment path missing on disk".to_string()),
                            source_hash: existing_dep.source_hash.clone(),
                            deployed_tree_oid: existing_dep.deployed_tree_oid.clone(),
                        };
                        target_registry::upsert_deployment_with_legacy_sync_in_conn(
                            conn, &updated, false,
                        )?;
                    }
                }

                for existing_entry in &existing_entries {
                    let key = rel_key(&existing_entry.relative_path, case_insensitive);
                    let observed_after_scan = existing_entry.last_seen_at > observed_at_ms;
                    if seen_entry_keys.contains(&key) || observed_after_scan {
                        continue;
                    }
                    // Prune vanished Inbox rows; preserve explicit user dispositions (`ExternalOwned`/`Ignored`).
                    if existing_entry.user_disposition == UserDisposition::Inbox {
                        target_registry::delete_target_entry_in_conn(conn, &existing_entry.id)?;
                        summary.pruned_entries += 1;
                    }
                }
            }

            Ok(())
        })
        .map_err(AppError::db)?;

    Ok(summary)
}

pub fn scan_all_deployment_targets_internal(
    store: &SkillStore,
    include_hidden: bool,
) -> Result<Vec<TargetScanSummaryDto>, AppError> {
    let targets = list_deployment_targets_internal(store, None, include_hidden)?;
    let mut results = Vec::with_capacity(targets.len());
    for target in targets {
        if !target.enabled {
            continue;
        }
        results.push(scan_deployment_target_internal(store, &target.id)?);
    }
    Ok(results)
}

// ── Inbox listing & dispositions ──

fn is_default_inbox_class(class: OwnershipClass) -> bool {
    matches!(
        class,
        OwnershipClass::AgentAuthored
            | OwnershipClass::VendorBundledEdited
            | OwnershipClass::LibraryDiverged
    )
}

fn entry_leaf_name(relative_path: &str) -> &str {
    relative_path
        .rsplit('/')
        .next()
        .unwrap_or(relative_path)
}

/// List unmanaged target entries for the Inbox review queue alongside per-target
/// summary counts of hidden bundled skills and identical library copies.
pub fn list_inbox_items_internal(
    store: &SkillStore,
    target_id: Option<&str>,
    include_bundled: bool,
    include_ignored: bool,
) -> Result<InboxListDto, AppError> {
    let targets = store.list_deployment_targets().map_err(AppError::db)?;
    let target_map: HashMap<String, DeploymentTargetRecord> = targets
        .into_iter()
        .map(|t| (t.id.clone(), t))
        .collect();

    if let Some(tid) = target_id {
        if !target_map.contains_key(tid) {
            return Err(AppError::not_found(format!(
                "Deployment target not found: {tid}"
            )));
        }
    }

    let entries = store
        .list_target_entries(target_id)
        .map_err(AppError::db)?;
    let skills = store.get_all_skills().map_err(AppError::db)?;
    let skill_names: HashMap<String, String> = skills
        .into_iter()
        .map(|s| (s.id, s.name))
        .collect();

    // Load `.curator_ledger.jsonl` at most once per accessible Hermes target.
    let mut ledger_cache: HashMap<String, HashMap<String, ProvenanceHintDto>> = HashMap::new();
    let mut summaries: HashMap<String, InboxTargetSummaryDto> = HashMap::new();

    let mut items = Vec::new();
    let mut total_library_match = 0usize;
    let mut total_vendor_bundled = 0usize;
    let mut total_third_party = 0usize;
    let mut total_ignored = 0usize;
    let mut total_external_owned = 0usize;

    for entry in entries {
        let Some(target) = target_map.get(&entry.target_id) else {
            continue;
        };

        let summary = summaries
            .entry(target.id.clone())
            .or_insert_with(|| InboxTargetSummaryDto {
                target_id: target.id.clone(),
                display_name: target.display_name.clone(),
                kind: target.kind,
                agent_key: target.agent_key.clone(),
                instance_key: target.instance_key.clone(),
                inbox_count: 0,
                agent_authored_count: 0,
                vendor_bundled_edited_count: 0,
                library_diverged_count: 0,
                library_match_count: 0,
                vendor_bundled_count: 0,
                third_party_count: 0,
                ignored_count: 0,
                external_owned_count: 0,
            });

        match entry.user_disposition {
            UserDisposition::Ignored => {
                summary.ignored_count += 1;
                total_ignored += 1;
            }
            UserDisposition::ExternalOwned => {
                summary.external_owned_count += 1;
                total_external_owned += 1;
            }
            UserDisposition::Inbox => match entry.ownership_class {
                OwnershipClass::AgentAuthored => {
                    summary.agent_authored_count += 1;
                    summary.inbox_count += 1;
                }
                OwnershipClass::VendorBundledEdited => {
                    summary.vendor_bundled_edited_count += 1;
                    summary.inbox_count += 1;
                }
                OwnershipClass::LibraryDiverged => {
                    summary.library_diverged_count += 1;
                    summary.inbox_count += 1;
                }
                OwnershipClass::LibraryMatch => {
                    summary.library_match_count += 1;
                    total_library_match += 1;
                }
                OwnershipClass::VendorBundled => {
                    summary.vendor_bundled_count += 1;
                    total_vendor_bundled += 1;
                }
                OwnershipClass::ThirdParty => {
                    summary.third_party_count += 1;
                    total_third_party += 1;
                }
                OwnershipClass::Archived | OwnershipClass::Stray => {}
            },
        }

        let disposition_visible = match entry.user_disposition {
            UserDisposition::Inbox => true,
            UserDisposition::Ignored | UserDisposition::ExternalOwned => include_ignored,
        };
        if !disposition_visible {
            continue;
        }

        let class_visible = is_default_inbox_class(entry.ownership_class)
            || (include_bundled && entry.ownership_class == OwnershipClass::VendorBundled)
            || (include_ignored && entry.user_disposition != UserDisposition::Inbox);
        if !class_visible {
            continue;
        }

        let provenance = if target.agent_key == "hermes" {
            let ledger = ledger_cache.entry(target.id.clone()).or_insert_with(|| {
                if hermes_profiles::check_target_root_accessibility(&target.skills_dir)
                    == TargetRootAccessibility::Accessible
                {
                    hermes_profiles::read_curator_ledger(Path::new(&target.skills_dir))
                } else {
                    HashMap::new()
                }
            });
            entry
                .frontmatter_name
                .as_deref()
                .and_then(|name| ledger.get(name))
                .or_else(|| ledger.get(entry_leaf_name(&entry.relative_path)))
                .cloned()
        } else {
            None
        };

        let matched_skill_name = entry
            .matched_skill_id
            .as_deref()
            .and_then(|id| skill_names.get(id))
            .cloned();

        items.push(InboxItemDto {
            id: entry.id,
            target_id: target.id.clone(),
            target_kind: target.kind,
            target_display_name: target.display_name.clone(),
            agent_key: target.agent_key.clone(),
            instance_key: target.instance_key.clone(),
            relative_path: entry.relative_path,
            found_path: entry.found_path,
            frontmatter_name: entry.frontmatter_name,
            fingerprint: entry.fingerprint,
            ownership_class: entry.ownership_class,
            matched_skill_id: entry.matched_skill_id,
            matched_skill_name,
            user_disposition: entry.user_disposition,
            first_seen_at: entry.first_seen_at,
            last_seen_at: entry.last_seen_at,
            provenance,
        });
    }

    let mut target_summaries: Vec<InboxTargetSummaryDto> = summaries.into_values().collect();
    target_summaries.sort_by(|a, b| a.display_name.cmp(&b.display_name).then(a.target_id.cmp(&b.target_id)));

    let total_items = items.len();
    Ok(InboxListDto {
        items,
        total_items,
        library_match_count: total_library_match,
        vendor_bundled_count: total_vendor_bundled,
        third_party_count: total_third_party,
        ignored_count: total_ignored,
        external_owned_count: total_external_owned,
        targets: target_summaries,
    })
}

pub fn set_inbox_entry_disposition_internal(
    store: &SkillStore,
    entry_id: &str,
    disposition: UserDisposition,
) -> Result<TargetEntryRecord, AppError> {
    store
        .set_target_entry_disposition_by_id(entry_id, disposition)
        .map_err(AppError::db)?
        .ok_or_else(|| AppError::not_found(format!("Inbox entry not found: {entry_id}")))
}

// ── End-to-end nested-path adopt_target_entry ──

fn validate_relative_path(relative_path: &str) -> Result<String, AppError> {
    let trimmed = relative_path.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return Err(AppError::invalid_input("Entry relative path is empty"));
    }
    let normalized = trimmed.replace('\\', "/");
    if normalized.starts_with('/') {
        return Err(AppError::invalid_input(
            "Entry relative path must not be absolute",
        ));
    }
    for comp in Path::new(&normalized).components() {
        match comp {
            Component::Normal(_) => {}
            Component::CurDir | Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(AppError::invalid_input(format!(
                    "Unsafe entry relative path: '{relative_path}'"
                )));
            }
        }
    }
    Ok(target_registry::normalize_relative_path(&normalized))
}

fn validate_source_tree_safety(source_dir: &Path, canon_source: &Path) -> Result<(), AppError> {
    let mut stack = vec![source_dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = std::fs::read_dir(&dir).map_err(|err| {
            AppError::io(format!(
                "Failed to read source directory {}: {err}",
                dir.display()
            ))
        })?;
        for entry_res in entries {
            let entry = entry_res.map_err(AppError::io)?;
            let name = entry.file_name().to_string_lossy().to_string();
            let path = entry.path();
            let meta = std::fs::symlink_metadata(&path).map_err(AppError::io)?;
            let ft = meta.file_type();

            if name == ".git" {
                return Err(AppError::invalid_input(format!(
                    "Refusing to adopt {}: contains an unrepresented .git repository",
                    source_dir.display()
                )));
            }

            let kind = sync_engine::entry_kind(&path).map_err(AppError::io)?;
            if ft.is_symlink() || is_link_kind(kind) {
                let target_canon = dunce::canonicalize(&path).ok();
                if target_canon
                    .as_ref()
                    .is_none_or(|resolved| !resolved.starts_with(canon_source))
                {
                    return Err(AppError::invalid_input(format!(
                        "Refusing to adopt {}: contains escaping or dangling symlink '{}'",
                        source_dir.display(),
                        path.display()
                    )));
                }
                return Err(AppError::invalid_input(format!(
                    "Refusing to adopt {}: contains symlink '{}' (library skills cannot contain symlinks)",
                    source_dir.display(),
                    path.display()
                )));
            }

            if ft.is_dir() {
                stack.push(path);
            } else if !ft.is_file() {
                return Err(AppError::invalid_input(format!(
                    "Refusing to adopt {}: contains unsupported special file '{}'",
                    source_dir.display(),
                    path.display()
                )));
            }
        }
    }
    Ok(())
}

fn validate_adopt_source(
    target: &DeploymentTargetRecord,
    entry: &TargetEntryRecord,
) -> Result<(PathBuf, String), AppError> {
    match hermes_profiles::check_target_root_accessibility(&target.skills_dir) {
        TargetRootAccessibility::WslDistroStopped(distro) => {
            return Err(AppError::io(format!(
                "WSL distribution '{distro}' is not running; start it before adopting this skill"
            )));
        }
        TargetRootAccessibility::Inaccessible => {
            return Err(AppError::io(format!(
                "Target skills root is not accessible: {}",
                target.skills_dir
            )));
        }
        TargetRootAccessibility::Accessible => {}
    }

    let rel_path = validate_relative_path(&entry.relative_path)?;
    let target_root = PathBuf::from(&target.skills_dir);
    let expected_path = target_root.join(&rel_path);
    let source_path = PathBuf::from(&entry.found_path);

    let meta = std::fs::symlink_metadata(&source_path).map_err(|err| {
        AppError::not_found(format!(
            "Skill directory no longer exists at {}: {err}",
            source_path.display()
        ))
    })?;
    let kind = sync_engine::entry_kind(&source_path).map_err(AppError::io)?;
    if meta.file_type().is_symlink() || is_link_kind(kind) {
        return Err(AppError::invalid_input(format!(
            "Refusing to adopt {}: entry is a symlink or junction, not a real directory",
            source_path.display()
        )));
    }
    if !meta.file_type().is_dir() {
        return Err(AppError::invalid_input(format!(
            "Refusing to adopt {}: entry is not a directory",
            source_path.display()
        )));
    }

    let canon_root = dunce::canonicalize(&target_root).map_err(AppError::io)?;
    let canon_source = dunce::canonicalize(&source_path).map_err(AppError::io)?;
    if !canon_source.starts_with(&canon_root) || canon_source == canon_root {
        return Err(AppError::invalid_input(format!(
            "Refusing to adopt {}: path escapes target root {}",
            source_path.display(),
            target_root.display()
        )));
    }
    if let Ok(canon_expected) = dunce::canonicalize(&expected_path) {
        if canon_expected != canon_source {
            return Err(AppError::invalid_input(format!(
                "Refusing to adopt {}: entry path no longer matches relative path '{}'",
                source_path.display(),
                rel_path
            )));
        }
    }

    if !scanner::has_safe_skill_marker(&source_path)
        || !skill_metadata::is_valid_skill_dir(&source_path)
    {
        return Err(AppError::invalid_input(format!(
            "Refusing to adopt {}: missing a valid regular SKILL.md",
            source_path.display()
        )));
    }

    validate_source_tree_safety(&source_path, &canon_source)?;
    Ok((source_path, rel_path))
}

fn resolve_adopt_slug(
    rel_path: &str,
    name_override: Option<&str>,
) -> Result<String, AppError> {
    if let Some(raw) = name_override {
        let trimmed = raw.trim();
        if trimmed.is_empty() || !skill_metadata::is_portable_dir_name(trimmed) {
            return Err(AppError::invalid_input(format!(
                "Invalid destination skill slug '{raw}': must be a single portable directory name with no path separators or traversal"
            )));
        }
        return Ok(trimmed.to_string());
    }

    let leaf = entry_leaf_name(rel_path);
    if skill_metadata::is_portable_dir_name(leaf) {
        return Ok(leaf.to_string());
    }

    skill_metadata::sanitize_skill_name(leaf).ok_or_else(|| {
        AppError::invalid_input(format!(
            "Cannot derive a portable skill slug from '{rel_path}'; pass --name <slug>"
        ))
    })
}

fn is_antigravity_project_target(store: &SkillStore, target: &DeploymentTargetRecord) -> bool {
    if target.kind != TargetKind::ProjectDir {
        return false;
    }
    if target.agent_key == sync_engine::ANTIGRAVITY {
        return true;
    }
    let Some(rel_dir) = target.instance_key.as_deref() else {
        return false;
    };
    let disabled: Vec<String> = store
        .get_setting("disabled_tools")
        .ok()
        .flatten()
        .and_then(|v| serde_json::from_str(&v).ok())
        .unwrap_or_default();
    if disabled.iter().any(|k| k == sync_engine::ANTIGRAVITY) {
        return false;
    }
    tool_adapters::all_tool_adapters(store)
        .iter()
        .any(|adapter| {
            adapter.key == sync_engine::ANTIGRAVITY && adapter.reads_project_relative_dir(rel_dir)
        })
}

fn resolve_adopt_binding_mode(
    store: &SkillStore,
    target: &DeploymentTargetRecord,
    entry: &TargetEntryRecord,
    prefer_link: Option<bool>,
) -> Result<&'static str, AppError> {
    if entry.ownership_class == OwnershipClass::VendorBundledEdited {
        if prefer_link == Some(true) {
            return Err(AppError::invalid_input(
                "Cannot link an edited bundled skill (vendor_bundled_edited): Hermes skills_sync.py \
                 can remove symlinked bundled backups. Adopt in copy mode instead.",
            ));
        }
        return Ok("copy");
    }

    if target_registry::is_wsl_unc_path(&target.skills_dir) {
        if prefer_link == Some(true) {
            return Err(AppError::invalid_input(
                "Cannot symlink a WSL UNC target; adopt in copy mode instead.",
            ));
        }
        return Ok("copy");
    }

    if is_antigravity_project_target(store, target) {
        if prefer_link == Some(true) {
            return Err(AppError::invalid_input(
                "Cannot symlink an Antigravity project skill outside the workspace; adopt in copy mode instead.",
            ));
        }
        return Ok("copy");
    }

    let default_link = target.sync_mode_override.as_deref() != Some("copy");
    let use_link = prefer_link.unwrap_or(default_link);
    Ok(if use_link { "symlink" } else { "copy" })
}

fn check_central_slug_collision(
    store: &SkillStore,
    slug: &str,
    central_path: &Path,
) -> Result<(), AppError> {
    let central_root = central_repo::skills_dir();
    let path_is_contained = if central_root.exists() {
        path_guard::is_path_safe(&central_root, central_path)
    } else {
        skill_metadata::is_portable_dir_name(slug)
            && central_path.parent() == Some(central_root.as_path())
    };
    if !path_is_contained || central_path == central_root {
        return Err(AppError::invalid_input(format!(
            "Refusing unsafe library destination: {}",
            central_path.display()
        )));
    }

    let central_str = central_path.to_string_lossy().to_string();
    let exists_on_disk = central_path.symlink_metadata().is_ok();
    let exists_in_db = store
        .get_skill_by_central_path(&central_str)
        .map_err(AppError::db)?
        .is_some()
        || store
            .get_all_skills()
            .map_err(AppError::db)?
            .iter()
            .any(|skill| target_registry::same_platform_path(&skill.central_path, &central_str));

    if exists_on_disk || exists_in_db {
        return Err(AppError::invalid_input(format!(
            "Library skill '{slug}' already exists at {}. Pass --name <new-slug> to adopt without overwriting.",
            central_path.display()
        )));
    }

    Ok(())
}

/// Copy a validated skill directory into an owner-only staging directory,
/// skipping `.DS_Store`, refusing any symlink that appears mid-walk, and
/// preserving Unix executable bits (`0o755`/`0o644`).
fn stage_copy_for_adopt(src: &Path, staged: &Path) -> Result<(), AppError> {
    std::fs::create_dir_all(staged).map_err(AppError::io)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(staged, std::fs::Permissions::from_mode(0o700))
            .map_err(AppError::io)?;
    }
    copy_dir_preserving_exec(src, staged)
}

fn copy_dir_preserving_exec(src: &Path, dst: &Path) -> Result<(), AppError> {
    for entry_res in std::fs::read_dir(src).map_err(AppError::io)? {
        let entry = entry_res.map_err(AppError::io)?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str == ".DS_Store" {
            continue;
        }
        if name_str == ".git" {
            return Err(AppError::invalid_input(
                "Source skill directory gained a .git entry while staging",
            ));
        }

        let src_path = entry.path();
        let meta = std::fs::symlink_metadata(&src_path).map_err(AppError::io)?;
        let ft = meta.file_type();
        if ft.is_symlink() {
            return Err(AppError::invalid_input(format!(
                "Refusing to copy symlink '{}' during adopt staging",
                src_path.display()
            )));
        }

        let dst_path = dst.join(&name);
        if ft.is_dir() {
            std::fs::create_dir_all(&dst_path).map_err(AppError::io)?;
            copy_dir_preserving_exec(&src_path, &dst_path)?;
        } else if ft.is_file() {
            std::fs::copy(&src_path, &dst_path).map_err(AppError::io)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let exec = (meta.permissions().mode() & 0o111) != 0;
                let mode = if exec { 0o755 } else { 0o644 };
                std::fs::set_permissions(&dst_path, std::fs::Permissions::from_mode(mode))
                    .map_err(AppError::io)?;
            }
        } else {
            return Err(AppError::invalid_input(format!(
                "Unsupported special file '{}' encountered during adopt staging",
                src_path.display()
            )));
        }
    }
    Ok(())
}

/// Adopt an unmanaged real skill directory from a `deployment_target` into the
/// central library, seed its `Origin::Checkpoint` baseline, and bind it back at
/// the exact originating nested `relative_path` (either symlink or copy mode).
///
/// When `dry_run == true`, performs every safety, containment, collision, and
/// mode check without writing anything to disk or SQLite (`AGY-1`).
pub fn adopt_target_entry_internal(
    store: &SkillStore,
    entry_id: &str,
    name_override: Option<String>,
    prefer_link: Option<bool>,
    dry_run: bool,
) -> Result<AdoptResultDto, AppError> {
    let entry = store
        .get_target_entry(entry_id)
        .map_err(AppError::db)?
        .ok_or_else(|| AppError::not_found(format!("Inbox entry not found: {entry_id}")))?;
    let target = store
        .get_deployment_target(&entry.target_id)
        .map_err(AppError::db)?
        .ok_or_else(|| {
            AppError::not_found(format!("Deployment target not found: {}", entry.target_id))
        })?;

    let (source_path, rel_path) = validate_adopt_source(&target, &entry)?;
    let slug = resolve_adopt_slug(&rel_path, name_override.as_deref())?;
    let central_path = central_repo::skills_dir().join(&slug);
    check_central_slug_collision(store, &slug, &central_path)?;

    let desired_binding_mode = resolve_adopt_binding_mode(store, &target, &entry, prefer_link)?;
    let meta = skill_metadata::parse_skill_md(&source_path);
    let skill_name = meta
        .name
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| slug.clone());

    if dry_run {
        return Ok(AdoptResultDto {
            skill_id: None,
            deployment_id: None,
            skill_slug: slug,
            skill_name,
            central_path: central_path.to_string_lossy().to_string(),
            target_id: target.id,
            target_path: source_path.to_string_lossy().to_string(),
            relative_path: rel_path,
            binding_mode: desired_binding_mode.to_string(),
            ownership_class: entry.ownership_class,
            dry_run: true,
        });
    }

    sync_metadata::with_repo_lock("adopt target entry", || {
        // Re-validate under RepoLock against TOCTOU races.
        let (source_path, rel_path) =
            validate_adopt_source(&target, &entry).map_err(|e| anyhow::anyhow!(e.message))?;
        check_central_slug_collision(store, &slug, &central_path)
            .map_err(|e| anyhow::anyhow!(e.message))?;

        let pre_stage_hash = content_hash::hash_directory(&source_path)?;
        let pre_stage_manifest = baseline::manifest_of(&source_path)?;

        // Mute watcher before staging so neither library nor target writes echo back.
        file_watcher::mute_self_writes(&central_path);
        file_watcher::mute_self_writes(&source_path);

        if let Some(parent) = central_path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        let staged = skill_placement::staged_sibling(&central_path);
        file_watcher::mute_self_writes(&staged);

        if let Err(err) = stage_copy_for_adopt(&source_path, &staged) {
            let _ = std::fs::remove_dir_all(&staged);
            anyhow::bail!("{}", err.message);
        }

        let content_hash = match content_hash::hash_directory(&staged) {
            Ok(h) => h,
            Err(err) => {
                let _ = std::fs::remove_dir_all(&staged);
                return Err(err);
            }
        };

        if central_path.symlink_metadata().is_ok() {
            let _ = std::fs::remove_dir_all(&staged);
            anyhow::bail!(
                "Library skill '{slug}' appeared at {} while staging",
                central_path.display()
            );
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755));
        }

        if let Err(err) = std::fs::rename(&staged, &central_path) {
            let _ = std::fs::remove_dir_all(&staged);
            return Err(err.into());
        }

        let now = chrono::Utc::now().timestamp_millis();
        let skill_id = uuid::Uuid::new_v4().to_string();
        let record = SkillRecord {
            id: skill_id.clone(),
            name: skill_name.clone(),
            description: meta.description.clone(),
            source_type: "local".to_string(),
            source_ref: None,
            source_ref_resolved: None,
            source_subpath: None,
            source_branch: None,
            source_revision: None,
            remote_revision: None,
            central_path: central_path.to_string_lossy().to_string(),
            content_hash: Some(content_hash.clone()),
            enabled: true,
            created_at: now,
            updated_at: now,
            status: "ok".to_string(),
            update_status: "local_only".to_string(),
            last_checked_at: Some(now),
            last_check_error: None,
        };

        let inserted_row = skill_placement::InsertedRow::before_insert(&skill_id);
        skill_placement::register_new_skill_unlocked(store, &record, true)?;

        if let Err(err) = sync_metadata::write_all_from_db_unlocked(store) {
            skill_placement::undo_new_install(store, Some(inserted_row), &central_path, true);
            return Err(err);
        }

        let checkpoint_note = format!("adopted from {}", target.display_name);
        if let Err(err) =
            baseline::record_checkpoint_unlocked(&skill_id, &central_path, Some(&checkpoint_note))
        {
            skill_placement::undo_new_install(store, Some(inserted_row), &central_path, true);
            return Err(err);
        }

        let rollback_central = || {
            let _ = baseline::forget_unlocked(&skill_id);
            skill_placement::undo_new_install(store, Some(inserted_row), &central_path, true);
            let _ = sync_metadata::write_all_from_db_unlocked(store);
        };

        let actual_mode = if desired_binding_mode == "symlink" {
            // Verify source directory did not mutate while staging before replacing it (`CODEX-9`).
            let post_stage_hash = match content_hash::hash_directory(&source_path) {
                Ok(h) => h,
                Err(err) => {
                    rollback_central();
                    return Err(err);
                }
            };
            let post_stage_manifest = match baseline::manifest_of(&source_path) {
                Ok(m) => m,
                Err(err) => {
                    rollback_central();
                    return Err(err);
                }
            };
            if post_stage_hash != pre_stage_hash || post_stage_manifest != pre_stage_manifest {
                rollback_central();
                anyhow::bail!(
                    "Source skill directory changed while staging; aborting symlink swap so no edits are lost"
                );
            }

            let written_mode = match sync_engine::sync_skill_for_tool(
                &target.agent_key,
                &central_path,
                &source_path,
                SyncMode::Symlink,
                ReplacePolicy::UserConfirmed,
            ) {
                Ok(mode) => mode,
                Err(err) => {
                    rollback_central();
                    return Err(err);
                }
            };

            if written_mode == SyncMode::Copy {
                "copy"
            } else {
                detect_entry_mode(&source_path)
            }
        } else {
            "copy"
        };

        let deployment_id = uuid::Uuid::new_v4().to_string();
        let deployed_tree_oid = if actual_mode == "copy" {
            match baseline::snapshot_deployment_tree(&deployment_id, &central_path) {
                Ok(oid) => Some(oid),
                Err(err) => {
                    rollback_central();
                    return Err(err);
                }
            }
        } else {
            None
        };

        let deployment = DeploymentRecord {
            id: deployment_id.clone(),
            skill_id: skill_id.clone(),
            target_id: target.id.clone(),
            relative_path: rel_path.clone(),
            target_path: source_path.to_string_lossy().to_string(),
            mode: actual_mode.to_string(),
            enabled: true,
            status: "ok".to_string(),
            synced_at: Some(now),
            last_error: None,
            source_hash: Some(content_hash),
            deployed_tree_oid,
        };

        if let Err(err) = store.upsert_deployment(&deployment) {
            if actual_mode == "copy" {
                let _ = baseline::forget_deployment_tree(&deployment_id);
            }
            rollback_central();
            return Err(err);
        }
        store.delete_target_entry(&entry.id)?;

        Ok(AdoptResultDto {
            skill_id: Some(skill_id),
            deployment_id: Some(deployment_id),
            skill_slug: slug,
            skill_name,
            central_path: central_path.to_string_lossy().to_string(),
            target_id: target.id.clone(),
            target_path: source_path.to_string_lossy().to_string(),
            relative_path: rel_path,
            binding_mode: actual_mode.to_string(),
            ownership_class: entry.ownership_class,
            dry_run: false,
        })
    })
    .map_err(AppError::io)
}

// ── Tauri command entry points ──

#[tauri::command]
pub async fn discover_hermes_profiles(
    store: State<'_, Arc<SkillStore>>,
) -> Result<Vec<DeploymentTargetRecord>, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || discover_hermes_profiles_internal(&store)).await?
}

#[tauri::command]
pub async fn register_agent_instance_target(
    agent_key: String,
    instance_key: String,
    display_name: String,
    skills_dir: String,
    recursive_scan: Option<bool>,
    sync_mode_override: Option<String>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<DeploymentTargetRecord, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        register_agent_instance_target_internal(
            &store,
            &agent_key,
            &instance_key,
            &display_name,
            &skills_dir,
            recursive_scan.unwrap_or(agent_key == "hermes"),
            sync_mode_override,
        )
    })
    .await?
}

#[tauri::command]
pub async fn list_deployment_targets(
    kind: Option<String>,
    include_hidden: Option<bool>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<Vec<DeploymentTargetRecord>, AppError> {
    let parsed_kind = match kind.as_deref() {
        Some(raw) if !raw.trim().is_empty() => Some(
            TargetKind::parse(raw.trim()).map_err(|err| AppError::invalid_input(err.to_string()))?,
        ),
        _ => None,
    };
    let include_hidden = include_hidden.unwrap_or(false);
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        list_deployment_targets_internal(&store, parsed_kind, include_hidden)
    })
    .await?
}

#[tauri::command]
pub async fn scan_deployment_target(
    target_id: String,
    store: State<'_, Arc<SkillStore>>,
) -> Result<TargetScanSummaryDto, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || scan_deployment_target_internal(&store, &target_id))
        .await?
}

#[tauri::command]
pub async fn scan_all_deployment_targets(
    include_hidden: Option<bool>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<Vec<TargetScanSummaryDto>, AppError> {
    let include_hidden = include_hidden.unwrap_or(false);
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        scan_all_deployment_targets_internal(&store, include_hidden)
    })
    .await?
}

#[tauri::command]
pub async fn list_inbox_items(
    target_id: Option<String>,
    include_bundled: Option<bool>,
    include_ignored: Option<bool>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<InboxListDto, AppError> {
    let include_bundled = include_bundled.unwrap_or(false);
    let include_ignored = include_ignored.unwrap_or(false);
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        list_inbox_items_internal(&store, target_id.as_deref(), include_bundled, include_ignored)
    })
    .await?
}

#[tauri::command]
pub async fn set_inbox_entry_disposition(
    entry_id: String,
    disposition: UserDisposition,
    store: State<'_, Arc<SkillStore>>,
) -> Result<TargetEntryRecord, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        set_inbox_entry_disposition_internal(&store, &entry_id, disposition)
    })
    .await?
}

#[tauri::command]
pub async fn adopt_target_entry(
    entry_id: String,
    name_override: Option<String>,
    prefer_link: Option<bool>,
    dry_run: Option<bool>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<AdoptResultDto, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        adopt_target_entry_internal(
            &store,
            &entry_id,
            name_override,
            prefer_link,
            dry_run.unwrap_or(false),
        )
    })
    .await?
}

#[tauri::command]
pub async fn set_target_auto_link_identical(
    target_id: String,
    enabled: bool,
    store: State<'_, Arc<SkillStore>>,
) -> Result<DeploymentTargetRecord, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        set_target_auto_link_identical_internal(&store, &target_id, enabled)
    })
    .await?
}

#[tauri::command]
pub async fn set_deployment_target_enabled(
    target_id: String,
    enabled: bool,
    store: State<'_, Arc<SkillStore>>,
) -> Result<DeploymentTargetRecord, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        set_deployment_target_enabled_internal(&store, &target_id, enabled)
    })
    .await?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::central_repo::Scratch;
    use crate::core::target_registry::hermes_profiles::set_test_running_wsl_distros;
    use std::fs;

    fn write_skill(dir: &Path, name: &str, body: &str) {
        fs::create_dir_all(dir).unwrap();
        fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: {name} desc\n---\n{body}\n"),
        )
        .unwrap();
    }

    fn insert_managed_skill(store: &SkillStore, slug: &str, body: &str) -> SkillRecord {
        let central_dir = central_repo::skills_dir().join(slug);
        write_skill(&central_dir, slug, body);
        let hash = content_hash::hash_directory(&central_dir).unwrap();
        let rec = SkillRecord {
            id: format!("skill-{slug}"),
            name: slug.to_string(),
            description: Some(format!("{slug} desc")),
            source_type: "local".to_string(),
            source_ref: None,
            source_ref_resolved: None,
            source_subpath: None,
            source_branch: None,
            source_revision: None,
            remote_revision: None,
            central_path: central_dir.to_string_lossy().to_string(),
            content_hash: Some(hash),
            enabled: true,
            created_at: 100,
            updated_at: 100,
            status: "ok".to_string(),
            update_status: "local_only".to_string(),
            last_checked_at: None,
            last_check_error: None,
        };
        store.insert_skill(&rec).unwrap();
        rec
    }

    fn create_link_dir(source: &Path, dest: &Path) {
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(source, dest).unwrap();
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_dir(source, dest).is_err() {
                junction::create(source, dest).unwrap();
            }
        }
    }

    #[test]
    fn scan_classifies_bundled_edited_hub_foreign_links_central_links_library_and_authored() {
        let scratch = Scratch::new();
        let db_path = scratch.path().join("inbox.db");
        let store = SkillStore::new(&db_path).unwrap();

        let lib_same = insert_managed_skill(&store, "lib-same", "# identical body");
        let lib_div = insert_managed_skill(&store, "lib-diverged", "# library body");
        let lib_linked = insert_managed_skill(&store, "visual-artifact-pilots", "# linked body");
        let _lib_foreign_decoy = insert_managed_skill(&store, "cua-driver", "# decoy body");

        let skills_root = scratch.path().join("hermes-profile-skills");
        fs::create_dir_all(&skills_root).unwrap();

        // 1. Untouched stock bundled skill (BunOK) -> VendorBundled (hidden from default Inbox)
        let stock_dir = skills_root.join("stock-bundled");
        write_skill(&stock_dir, "stock-bundled", "# stock");
        let stock_hash = hermes_profiles::hermes_dir_hash(&stock_dir, "\\", false).unwrap();

        // 2. Modified stock bundled skill (BunMod) -> VendorBundledEdited (shown in Inbox)
        let edited_dir = skills_root.join("codebase-inspection");
        write_skill(&edited_dir, "codebase-inspection", "# original");
        let edited_orig_hash = hermes_profiles::hermes_dir_hash(&edited_dir, "/", false).unwrap();
        write_skill(&edited_dir, "codebase-inspection", "# original + 1 byte edit!");

        fs::write(
            skills_root.join(".bundled_manifest"),
            format!("\u{feff}stock-bundled:{stock_hash}\ncodebase-inspection:{edited_orig_hash}\n"),
        )
        .unwrap();

        // 3. Hub-installed skill -> ThirdParty
        let hub_dir = skills_root.join("community").join("hub-tool");
        write_skill(&hub_dir, "hub-tool", "# from hub");
        fs::create_dir_all(skills_root.join(".hub")).unwrap();
        fs::write(
            skills_root.join(".hub").join("lock.json"),
            r#"{"installed":{"acme/hub-tool":{"install_path":"community/hub-tool"}}}"#,
        )
        .unwrap();

        // 4. Foreign symlink pointing outside central library (even with identical content/name!) -> ThirdParty (CODEX-12)
        let external_dir = scratch.path().join("external-cua").join("cua-driver");
        write_skill(&external_dir, "cua-driver", "# decoy body");
        create_link_dir(&external_dir, &skills_root.join("cua-driver"));

        // 5. Untracked nested symlink pointing into central library -> reconciled into deployments
        create_link_dir(
            Path::new(&lib_linked.central_path),
            &skills_root.join("creative").join("visual-artifact-pilots"),
        );

        // 6. Real dir identical to library (with CRLF line endings!) -> LibraryMatch
        let same_dir = skills_root.join("lib-same");
        fs::create_dir_all(&same_dir).unwrap();
        fs::write(
            same_dir.join("SKILL.md"),
            "---\r\nname: lib-same\r\ndescription: lib-same desc\r\n---\r\n# identical body\r\n",
        )
        .unwrap();

        // 7. Real dir same slug as library with edits -> LibraryDiverged
        write_skill(&skills_root.join("lib-diverged"), "lib-diverged", "# profile edit");

        // 8. Brand-new self-authored skill with .curator_ledger.jsonl provenance -> AgentAuthored
        write_skill(
            &skills_root.join("sanitized-diagnostics-extraction"),
            "sanitized-diagnostics-extraction",
            "# authored by hermes",
        );
        fs::write(
            skills_root.join(".curator_ledger.jsonl"),
            "bad json line\n{\"skill\":\"sanitized-diagnostics-extraction\",\"action\":\"create\",\"ts\":\"2026-12-14T05:31:37Z\"}\n",
        )
        .unwrap();

        // 9. Dot-dir (.archive) & embedded plugin bundle must be ignored completely
        write_skill(&skills_root.join(".archive").join("archived-skill"), "archived-skill", "# old");
        write_skill(
            &skills_root
                .join("plugin-bundle")
                .join("v1")
                .join("skills")
                .join("embedded-skill"),
            "embedded-skill",
            "# embedded",
        );

        let target = register_agent_instance_target_internal(
            &store,
            "hermes",
            "profile:acumatica-dev",
            "Hermes (acumatica-dev)",
            &skills_root.to_string_lossy(),
            true,
            Some("copy".to_string()),
        )
        .unwrap();

        let summary = scan_deployment_target_internal(&store, &target.id).unwrap();
        assert!(summary.complete);
        assert!(!summary.skipped_offline);
        assert_eq!(summary.reconciled_symlinks, 1);
        assert_eq!(summary.vendor_bundled_count, 1);
        assert_eq!(summary.vendor_bundled_edited_count, 1);
        assert_eq!(summary.library_match_count, 1);
        assert_eq!(summary.library_diverged_count, 1);
        assert_eq!(summary.agent_authored_count, 1);
        assert_eq!(summary.third_party_count, 2); // hub-tool + foreign symlink cua-driver

        // Central symlink reconciled into deployments with nested relative_path
        let deps = store.list_deployments_for_target(&target.id).unwrap();
        assert_eq!(deps.len(), 1);
        assert_eq!(deps[0].skill_id, lib_linked.id);
        assert_eq!(deps[0].relative_path, "creative/visual-artifact-pilots");

        // Foreign symlink must NOT match central library (`CODEX-12`)
        let all_entries = store.list_target_entries(Some(&target.id)).unwrap();
        let cua = all_entries
            .iter()
            .find(|e| e.relative_path == "cua-driver")
            .expect("foreign symlink recorded");
        assert_eq!(cua.ownership_class, OwnershipClass::ThirdParty);
        assert_eq!(cua.matched_skill_id, None);

        let lib_same_entry = all_entries
            .iter()
            .find(|e| e.relative_path == "lib-same")
            .expect("library match recorded");
        assert_eq!(lib_same_entry.ownership_class, OwnershipClass::LibraryMatch);
        assert_eq!(lib_same_entry.matched_skill_id.as_deref(), Some(lib_same.id.as_str()));

        // Default Inbox hides VendorBundled, LibraryMatch, and ThirdParty
        let inbox = list_inbox_items_internal(&store, Some(&target.id), false, false).unwrap();
        assert_eq!(inbox.total_items, 3);
        assert_eq!(inbox.vendor_bundled_count, 1);
        assert_eq!(inbox.library_match_count, 1);
        assert_eq!(inbox.third_party_count, 2);

        let classes: Vec<OwnershipClass> = inbox.items.iter().map(|i| i.ownership_class).collect();
        assert!(classes.contains(&OwnershipClass::VendorBundledEdited));
        assert!(classes.contains(&OwnershipClass::LibraryDiverged));
        assert!(classes.contains(&OwnershipClass::AgentAuthored));

        let authored = inbox
            .items
            .iter()
            .find(|i| i.relative_path == "sanitized-diagnostics-extraction")
            .unwrap();
        assert_eq!(
            authored.provenance.as_ref().map(|p| p.last_action.as_str()),
            Some("create")
        );
        assert_eq!(
            authored
                .provenance
                .as_ref()
                .and_then(|p| p.recorded_at.as_deref()),
            Some("2026-12-14T05:31:37Z")
        );

        let diverged = inbox
            .items
            .iter()
            .find(|i| i.relative_path == "lib-diverged")
            .unwrap();
        assert_eq!(diverged.matched_skill_id.as_deref(), Some(lib_div.id.as_str()));

        // include_bundled = true reveals the untouched stock bundled skill
        let with_bundled = list_inbox_items_internal(&store, Some(&target.id), true, false).unwrap();
        assert_eq!(with_bundled.total_items, 4);
    }

    #[test]
    fn dispositions_ignored_and_external_owned_survive_rescans() {
        let scratch = Scratch::new();
        let db_path = scratch.path().join("disp.db");
        let store = SkillStore::new(&db_path).unwrap();

        let skills_root = scratch.path().join("hermes-skills");
        write_skill(&skills_root.join("alpha"), "alpha", "# alpha");
        write_skill(&skills_root.join("beta"), "beta", "# beta");

        let target = register_agent_instance_target_internal(
            &store,
            "hermes",
            "profile:disp",
            "Hermes (disp)",
            &skills_root.to_string_lossy(),
            true,
            Some("copy".to_string()),
        )
        .unwrap();

        scan_deployment_target_internal(&store, &target.id).unwrap();
        let inbox_before = list_inbox_items_internal(&store, Some(&target.id), false, false).unwrap();
        assert_eq!(inbox_before.total_items, 2);

        let alpha_id = inbox_before
            .items
            .iter()
            .find(|i| i.relative_path == "alpha")
            .unwrap()
            .id
            .clone();
        let beta_id = inbox_before
            .items
            .iter()
            .find(|i| i.relative_path == "beta")
            .unwrap()
            .id
            .clone();

        set_inbox_entry_disposition_internal(&store, &alpha_id, UserDisposition::Ignored).unwrap();
        set_inbox_entry_disposition_internal(&store, &beta_id, UserDisposition::ExternalOwned)
            .unwrap();

        // Rescan multiple times: dispositions MUST survive untouched.
        scan_deployment_target_internal(&store, &target.id).unwrap();
        scan_deployment_target_internal(&store, &target.id).unwrap();

        let inbox_after = list_inbox_items_internal(&store, Some(&target.id), false, false).unwrap();
        assert_eq!(inbox_after.total_items, 0);
        assert_eq!(inbox_after.ignored_count, 1);
        assert_eq!(inbox_after.external_owned_count, 1);

        let alpha_row = store.get_target_entry(&alpha_id).unwrap().unwrap();
        let beta_row = store.get_target_entry(&beta_id).unwrap().unwrap();
        assert_eq!(alpha_row.user_disposition, UserDisposition::Ignored);
        assert_eq!(beta_row.user_disposition, UserDisposition::ExternalOwned);

        let with_ignored = list_inbox_items_internal(&store, Some(&target.id), false, true).unwrap();
        assert_eq!(with_ignored.total_items, 2);
    }

    #[test]
    fn stopped_wsl_target_scan_skips_without_pruning_db_rows() {
        let scratch = Scratch::new();
        let db_path = scratch.path().join("wsl-scan.db");
        let store = SkillStore::new(&db_path).unwrap();

        set_test_running_wsl_distros(Some(vec!["openclaw".to_string()]));
        let wsl_root = r"\\wsl.localhost\hermes\home\user\.hermes\skills";
        let target = register_agent_instance_target_internal(
            &store,
            "hermes",
            "wsl:hermes",
            "Hermes (WSL hermes)",
            wsl_root,
            true,
            None,
        )
        .unwrap();

        let entry = store
            .upsert_target_entry(&TargetEntryRecord {
                id: "entry-wsl-1".to_string(),
                target_id: target.id.clone(),
                relative_path: "wsl-authored".to_string(),
                found_path: format!(r"{wsl_root}\wsl-authored"),
                frontmatter_name: Some("wsl-authored".to_string()),
                fingerprint: Some("fp1".to_string()),
                ownership_class: OwnershipClass::AgentAuthored,
                matched_skill_id: None,
                user_disposition: UserDisposition::Inbox,
                first_seen_at: 100,
                last_seen_at: 100,
            })
            .unwrap();

        let summary = scan_deployment_target_internal(&store, &target.id).unwrap();
        assert!(summary.skipped_offline);
        assert!(!summary.complete);
        assert_eq!(
            summary.skip_reason.as_deref(),
            Some("wsl_distro_stopped:hermes")
        );

        // Pre-existing DB entry must remain untouched.
        assert!(store.get_target_entry(&entry.id).unwrap().is_some());
        set_test_running_wsl_distros(None);
    }

    #[test]
    fn adopt_flat_symlink_and_nested_copy_and_dry_run_and_guards() {
        let scratch = Scratch::new();
        central_repo::ensure_central_repo(false).unwrap();
        let db_path = scratch.path().join("adopt.db");
        let store = SkillStore::new(&db_path).unwrap();

        // 1. Default Windows Hermes target (symlink mode: sync_mode_override = None)
        let default_hermes_root = scratch.path().join("default-hermes-skills");
        let flat_dir = default_hermes_root.join("rockfoundry-card-maintenance");
        write_skill(&flat_dir, "rockfoundry-card-maintenance", "# card rules");

        let default_target = store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: target_registry::global_target_id("hermes"),
                kind: TargetKind::GlobalAgent,
                agent_key: "hermes".to_string(),
                instance_key: None,
                project_id: None,
                display_name: "Hermes Agent".to_string(),
                skills_dir: default_hermes_root.to_string_lossy().to_string(),
                disabled_dir: None,
                recursive_scan: true,
                sync_mode_override: None,
                auto_link_identical: false,
                discovery_source: "builtin".to_string(),
                enabled: true,
                hidden: false,
                created_at: 100,
                updated_at: 100,
            })
            .unwrap();

        scan_deployment_target_internal(&store, &default_target.id).unwrap();
        let flat_entry = store
            .list_target_entries(Some(&default_target.id))
            .unwrap()
            .into_iter()
            .find(|e| e.relative_path == "rockfoundry-card-maintenance")
            .unwrap();

        // Dry run writes NOTHING to disk or DB (`AGY-1`).
        let dry = adopt_target_entry_internal(&store, &flat_entry.id, None, None, true).unwrap();
        assert!(dry.dry_run);
        assert!(dry.skill_id.is_none());
        assert_eq!(dry.skill_slug, "rockfoundry-card-maintenance");
        assert_eq!(dry.binding_mode, "symlink");
        assert!(!central_repo::skills_dir()
            .join("rockfoundry-card-maintenance")
            .exists());
        assert!(store.get_all_skills().unwrap().is_empty());
        assert!(store.get_target_entry(&flat_entry.id).unwrap().is_some());

        // Real adopt in symlink mode replaces target dir with link, seeds checkpoint baseline.
        let adopted = adopt_target_entry_internal(&store, &flat_entry.id, None, None, false).unwrap();
        assert!(!adopted.dry_run);
        let flat_skill_id = adopted.skill_id.clone().expect("skill created");
        assert!(matches!(adopted.binding_mode.as_str(), "symlink" | "junction"));
        assert!(central_repo::skills_dir()
            .join("rockfoundry-card-maintenance")
            .join("SKILL.md")
            .is_file());
        assert!(
            matches!(
                sync_engine::entry_kind(&flat_dir).unwrap(),
                EntryKind::Symlink | EntryKind::Junction
            ),
            "target path must now be a symlink or junction"
        );
        assert!(store.get_target_entry(&flat_entry.id).unwrap().is_none());

        let cp = baseline::load_checkpoint(&flat_skill_id)
            .unwrap()
            .expect("Origin::Checkpoint baseline must be seeded");
        assert_eq!(cp.origin, baseline::Origin::Checkpoint);
        assert!(cp.tree_id.is_some());

        let deps = store.list_deployments_for_target(&default_target.id).unwrap();
        assert_eq!(deps.len(), 1);
        assert_eq!(deps[0].relative_path, "rockfoundry-card-maintenance");

        // 2. Copy-mode Hermes profile with nested skill + edited bundled skill + collision skill
        let profile_root = scratch.path().join("profile-lumen-skills");
        let nested_dir = profile_root.join("taught").join("smart-home-stack");
        write_skill(&nested_dir, "smart-home-stack", "# smart home");

        // Edited bundled skill (BunMod) -> MUST refuse prefer_link = Some(true)
        let bun_mod_dir = profile_root.join("requesting-code-review");
        write_skill(&bun_mod_dir, "requesting-code-review", "# stock");
        let orig_md5 = hermes_profiles::hermes_dir_hash(&bun_mod_dir, "/", false).unwrap();
        write_skill(&bun_mod_dir, "requesting-code-review", "# edited by hermes");
        fs::write(
            profile_root.join(".bundled_manifest"),
            format!("requesting-code-review:{orig_md5}\n"),
        )
        .unwrap();

        // Collision candidate sharing slug with already-adopted `rockfoundry-card-maintenance`
        write_skill(
            &profile_root.join("rockfoundry-card-maintenance"),
            "rockfoundry-card-maintenance",
            "# different variant",
        );

        let profile_target = register_agent_instance_target_internal(
            &store,
            "hermes",
            "profile:lumen",
            "Hermes (Lumen)",
            &profile_root.to_string_lossy(),
            true,
            Some("copy".to_string()),
        )
        .unwrap();

        scan_deployment_target_internal(&store, &profile_target.id).unwrap();
        let profile_entries = store.list_target_entries(Some(&profile_target.id)).unwrap();

        // Nested copy-mode adopt preserves `taught/smart-home-stack`, keeps real dir, stamps deployed_tree_oid
        let nested_entry = profile_entries
            .iter()
            .find(|e| e.relative_path == "taught/smart-home-stack")
            .unwrap();
        let nested_res =
            adopt_target_entry_internal(&store, &nested_entry.id, None, None, false).unwrap();
        assert_eq!(nested_res.binding_mode, "copy");
        assert_eq!(nested_res.relative_path, "taught/smart-home-stack");
        assert_eq!(nested_res.skill_slug, "smart-home-stack");
        assert_eq!(sync_engine::entry_kind(&nested_dir).unwrap(), EntryKind::Other);
        assert!(nested_dir.join("SKILL.md").is_file());

        let profile_deps = store.list_deployments_for_target(&profile_target.id).unwrap();
        let nested_dep = profile_deps
            .iter()
            .find(|d| d.relative_path == "taught/smart-home-stack")
            .expect("nested deployment recorded");
        assert_eq!(nested_dep.mode, "copy");
        assert!(nested_dep.deployed_tree_oid.is_some());

        // VendorBundledEdited MUST refuse --link (`prefer_link = Some(true)`), and default to copy
        let bun_entry = profile_entries
            .iter()
            .find(|e| e.relative_path == "requesting-code-review")
            .unwrap();
        assert_eq!(bun_entry.ownership_class, OwnershipClass::VendorBundledEdited);
        let link_err = adopt_target_entry_internal(&store, &bun_entry.id, None, Some(true), false)
            .unwrap_err();
        assert!(link_err.message.contains("vendor_bundled_edited"));

        let bun_copy =
            adopt_target_entry_internal(&store, &bun_entry.id, None, None, false).unwrap();
        assert_eq!(bun_copy.binding_mode, "copy");
        assert_eq!(sync_engine::entry_kind(&bun_mod_dir).unwrap(), EntryKind::Other);

        // Collision without --name MUST fail closed; traversal --name MUST fail closed; valid --name succeeds
        let collide_entry = profile_entries
            .iter()
            .find(|e| e.relative_path == "rockfoundry-card-maintenance")
            .unwrap();
        assert!(adopt_target_entry_internal(&store, &collide_entry.id, None, None, false).is_err());
        assert!(adopt_target_entry_internal(
            &store,
            &collide_entry.id,
            Some("../escape".to_string()),
            None,
            true,
        )
        .is_err());
        let renamed = adopt_target_entry_internal(
            &store,
            &collide_entry.id,
            Some("rockfoundry-lumen".to_string()),
            None,
            false,
        )
        .unwrap();
        assert_eq!(renamed.skill_slug, "rockfoundry-lumen");

        // Rescanning profile after adopt must NOT re-add adopted entries to target_entries
        scan_deployment_target_internal(&store, &profile_target.id).unwrap();
        assert!(store.list_target_entries(Some(&profile_target.id)).unwrap().is_empty());
    }

    #[test]
    fn adopt_refuses_embedded_git_repo_in_both_dry_run_and_apply() {
        let scratch = Scratch::new();
        central_repo::ensure_central_repo(false).unwrap();
        let db_path = scratch.path().join("git-guard.db");
        let store = SkillStore::new(&db_path).unwrap();

        let root = scratch.path().join("hermes-skills");
        let git_skill = root.join("nested-repo-skill");
        write_skill(&git_skill, "nested-repo-skill", "# body");
        fs::create_dir_all(git_skill.join(".git")).unwrap();

        let target = register_agent_instance_target_internal(
            &store,
            "hermes",
            "profile:gitcheck",
            "Hermes (gitcheck)",
            &root.to_string_lossy(),
            true,
            Some("copy".to_string()),
        )
        .unwrap();
        scan_deployment_target_internal(&store, &target.id).unwrap();
        let entry = store.list_target_entries(Some(&target.id)).unwrap().remove(0);

        let dry_err = adopt_target_entry_internal(&store, &entry.id, None, None, true).unwrap_err();
        assert!(dry_err.message.contains(".git"));
        let apply_err =
            adopt_target_entry_internal(&store, &entry.id, None, None, false).unwrap_err();
        assert!(apply_err.message.contains(".git"));

        // Also verify escaping symlink inside a skill directory is refused identically in dry-run and apply.
        let outside = scratch.path().join("secret-outside");
        fs::create_dir_all(&outside).unwrap();
        let sym_skill = root.join("symlink-escape-skill");
        write_skill(&sym_skill, "symlink-escape-skill", "# body");
        create_link_dir(&outside, &sym_skill.join("leak"));

        scan_deployment_target_internal(&store, &target.id).unwrap();
        let sym_entry = store
            .list_target_entries(Some(&target.id))
            .unwrap()
            .into_iter()
            .find(|e| e.relative_path == "symlink-escape-skill")
            .unwrap();
        let sym_dry_err =
            adopt_target_entry_internal(&store, &sym_entry.id, None, None, true).unwrap_err();
        assert!(sym_dry_err.message.contains("symlink"));
        let sym_apply_err =
            adopt_target_entry_internal(&store, &sym_entry.id, None, None, false).unwrap_err();
        assert!(sym_apply_err.message.contains("symlink"));
    }

    #[test]
    fn adopt_nested_explicit_link_and_antigravity_project_refuses_link() {
        let scratch = Scratch::new();
        central_repo::ensure_central_repo(false).unwrap();
        let db_path = scratch.path().join("nested-link.db");
        let store = SkillStore::new(&db_path).unwrap();

        // 1. Nested skill in a copy-mode local Hermes profile adopted with explicit `prefer_link = Some(true)`
        let profile_root = scratch.path().join("hermes-profile-skills");
        let nested_dir = profile_root.join("taught").join("linked-nested");
        write_skill(&nested_dir, "linked-nested", "# nested linkable");

        let profile_target = register_agent_instance_target_internal(
            &store,
            "hermes",
            "profile:linktest",
            "Hermes (linktest)",
            &profile_root.to_string_lossy(),
            true,
            Some("copy".to_string()),
        )
        .unwrap();

        scan_deployment_target_internal(&store, &profile_target.id).unwrap();
        let entry = store
            .list_target_entries(Some(&profile_target.id))
            .unwrap()
            .into_iter()
            .find(|e| e.relative_path == "taught/linked-nested")
            .unwrap();

        let res = adopt_target_entry_internal(&store, &entry.id, None, Some(true), false).unwrap();
        assert_eq!(res.relative_path, "taught/linked-nested");
        assert!(matches!(res.binding_mode.as_str(), "symlink" | "junction"));
        assert!(
            matches!(
                sync_engine::entry_kind(&nested_dir).unwrap(),
                EntryKind::Symlink | EntryKind::Junction
            ),
            "nested category path must be replaced by a symlink or junction"
        );
        assert!(profile_root.join("taught").is_dir());

        // 2. Antigravity ProjectDir MUST refuse prefer_link = Some(true) and default to copy
        let proj_root = scratch.path().join("my-project");
        let proj_skills = proj_root.join(".agents").join("skills");
        let proj_skill_dir = proj_skills.join("proj-local-skill");
        write_skill(&proj_skill_dir, "proj-local-skill", "# project skill");

        let proj_target = store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: target_registry::project_dir_target_id("proj-1", ".agents/skills"),
                kind: TargetKind::ProjectDir,
                agent_key: "antigravity".to_string(),
                instance_key: Some(".agents/skills".to_string()),
                project_id: None,
                display_name: "my-project (.agents/skills)".to_string(),
                skills_dir: proj_skills.to_string_lossy().to_string(),
                disabled_dir: None,
                recursive_scan: false,
                sync_mode_override: None,
                auto_link_identical: false,
                discovery_source: "project".to_string(),
                enabled: true,
                hidden: false,
                created_at: 100,
                updated_at: 100,
            })
            .unwrap();

        scan_deployment_target_internal(&store, &proj_target.id).unwrap();
        let proj_entry = store
            .list_target_entries(Some(&proj_target.id))
            .unwrap()
            .into_iter()
            .find(|e| e.relative_path == "proj-local-skill")
            .unwrap();

        let link_err =
            adopt_target_entry_internal(&store, &proj_entry.id, None, Some(true), true).unwrap_err();
        assert!(link_err.message.contains("Antigravity"));

        let dry_copy =
            adopt_target_entry_internal(&store, &proj_entry.id, None, None, true).unwrap();
        assert_eq!(dry_copy.binding_mode, "copy");
    }

    #[test]
    fn scan_respects_external_owned_central_symlink_and_tracks_redirected_deployments() {
        let scratch = Scratch::new();
        let db_path = scratch.path().join("codex-guards.db");
        let store = SkillStore::new(&db_path).unwrap();

        let lib_skill = insert_managed_skill(&store, "shared-skill", "# central");
        let external_skill = scratch.path().join("external-replacement");
        write_skill(&external_skill, "external-replacement", "# foreign");

        let skills_root = scratch.path().join("hermes-skills");
        let link_path = skills_root.join("shared-skill");
        create_link_dir(Path::new(&lib_skill.central_path), &link_path);

        let target = register_agent_instance_target_internal(
            &store,
            "hermes",
            "profile:guards",
            "Hermes (guards)",
            &skills_root.to_string_lossy(),
            true,
            Some("copy".to_string()),
        )
        .unwrap();

        // Pre-mark `shared-skill` as ExternalOwned (`CODEX-11`): scan MUST NOT create a deployment!
        store
            .upsert_target_entry(&TargetEntryRecord {
                id: "ext-1".to_string(),
                target_id: target.id.clone(),
                relative_path: "shared-skill".to_string(),
                found_path: link_path.to_string_lossy().to_string(),
                frontmatter_name: Some("shared-skill".to_string()),
                fingerprint: None,
                ownership_class: OwnershipClass::ThirdParty,
                matched_skill_id: None,
                user_disposition: UserDisposition::ExternalOwned,
                first_seen_at: 50,
                last_seen_at: 50,
            })
            .unwrap();

        scan_deployment_target_internal(&store, &target.id).unwrap();
        assert!(
            store.list_deployments_for_target(&target.id).unwrap().is_empty(),
            "ExternalOwned disposition must prevent auto-reconciliation into deployments"
        );
        let kept = store.get_target_entry("ext-1").unwrap().unwrap();
        assert_eq!(kept.user_disposition, UserDisposition::ExternalOwned);

        // Now test a tracked deployment whose symlink is redirected to a foreign folder (`CODEX-12`).
        let redirected_link = skills_root.join("tracked-skill");
        create_link_dir(&external_skill, &redirected_link);
        let dep = store
            .upsert_deployment(&DeploymentRecord {
                id: "dep-tracked-1".to_string(),
                skill_id: lib_skill.id.clone(),
                target_id: target.id.clone(),
                relative_path: "tracked-skill".to_string(),
                target_path: redirected_link.to_string_lossy().to_string(),
                mode: "symlink".to_string(),
                enabled: true,
                status: "ok".to_string(),
                synced_at: Some(50),
                last_error: None,
                source_hash: lib_skill.content_hash.clone(),
                deployed_tree_oid: None,
            })
            .unwrap();

        scan_deployment_target_internal(&store, &target.id).unwrap();
        let after = store.get_deployment(&dep.id).unwrap().unwrap();
        assert_eq!(after.id, dep.id);
        assert_eq!(after.skill_id, lib_skill.id);
        assert_eq!(after.status, "foreign_replaced");
    }

    #[test]
    fn copy_adopt_pins_deployment_base_tree_for_clean_three_way_merge() {
        let scratch = Scratch::new();
        let db_path = scratch.path().join("adopt-merge.db");
        let store = SkillStore::new(&db_path).unwrap();

        let profile_skills = scratch.path().join("hermes-profile-skills");
        let bundled_dir = profile_skills.join("software-development/codebase-inspection");
        write_skill(
            &bundled_dir,
            "codebase-inspection",
            "line 1: base intro\nline 2: shared middle\nline 3: base outro",
        );
        // Stock hash differs -> classifies as VendorBundledEdited, forcing copy mode on adopt.
        fs::write(
            profile_skills.join(".bundled_manifest"),
            "codebase-inspection:00000000000000000000000000000000\n",
        )
        .unwrap();

        let target = register_agent_instance_target_internal(
            &store,
            "hermes",
            "profile:acumatica-dev",
            "Hermes (acumatica-dev)",
            &profile_skills.to_string_lossy(),
            true,
            Some("copy".to_string()),
        )
        .unwrap();

        scan_deployment_target_internal(&store, &target.id).unwrap();
        let inbox = list_inbox_items_internal(&store, Some(&target.id), false, false).unwrap();
        let entry = inbox
            .items
            .iter()
            .find(|item| item.relative_path == "software-development/codebase-inspection")
            .expect("edited bundled skill should appear in inbox");
        assert_eq!(entry.ownership_class, OwnershipClass::VendorBundledEdited);

        let adopted = adopt_target_entry_internal(&store, &entry.id, None, None, false).unwrap();
        assert_eq!(adopted.binding_mode, "copy");
        let deployment_id = adopted
            .deployment_id
            .clone()
            .expect("real adopt should return deployment_id");

        let dep = store.get_deployment(&deployment_id).unwrap().unwrap();
        let tree_oid = dep
            .deployed_tree_oid
            .as_deref()
            .expect("copy adopt must stamp deployed_tree_oid");
        assert!(
            baseline::read_deployment_tree(tree_oid).unwrap().is_some(),
            "pinned deployment tree must be readable via read_deployment_tree"
        );

        let initial_status =
            crate::core::target_sync::classify_deployment_sync(&store, &deployment_id).unwrap();
        assert_eq!(
            initial_status.state,
            crate::core::target_sync::TargetSyncState::InSync
        );
        assert!(initial_status.has_base_tree);

        // Edit library top line and profile copy bottom line on disjoint lines.
        let lib_skill_md = PathBuf::from(&adopted.central_path).join("SKILL.md");
        let target_skill_md = PathBuf::from(&adopted.target_path).join("SKILL.md");
        fs::write(
            &lib_skill_md,
            "---\nname: codebase-inspection\ndescription: codebase-inspection desc\n---\n\
             line 1: library refined intro\nline 2: shared middle\nline 3: base outro\n",
        )
        .unwrap();
        fs::write(
            &target_skill_md,
            "---\nname: codebase-inspection\ndescription: codebase-inspection desc\n---\n\
             line 1: base intro\nline 2: shared middle\nline 3: hermes profile outro\n",
        )
        .unwrap();

        let diverged =
            crate::core::target_sync::classify_deployment_sync(&store, &deployment_id).unwrap();
        assert_eq!(
            diverged.state,
            crate::core::target_sync::TargetSyncState::Diverged
        );
        assert!(diverged.clean_auto_mergeable);

        let merged =
            crate::core::target_sync::merge_with_target(&store, &deployment_id, None, false)
                .unwrap();
        assert!(
            matches!(
                merged,
                crate::core::target_sync::TargetMergeOutcome::Merged { .. }
            ),
            "disjoint edits should auto-merge cleanly: {merged:?}"
        );

        let expected_merged = "---\nname: codebase-inspection\ndescription: codebase-inspection desc\n---\n\
             line 1: library refined intro\nline 2: shared middle\nline 3: hermes profile outro\n";
        assert_eq!(fs::read_to_string(&lib_skill_md).unwrap(), expected_merged);
        assert_eq!(
            fs::read_to_string(&target_skill_md).unwrap(),
            expected_merged
        );

        let after_status =
            crate::core::target_sync::classify_deployment_sync(&store, &deployment_id).unwrap();
        assert_eq!(
            after_status.state,
            crate::core::target_sync::TargetSyncState::InSync
        );
        assert!(after_status.has_base_tree);
    }

    #[test]
    fn target_toggle_helpers_update_auto_link_and_enabled_flags() {
        let scratch = Scratch::new();
        let db_path = scratch.path().join("toggles.db");
        let store = SkillStore::new(&db_path).unwrap();

        let profile_skills = scratch.path().join("profile-toggle-skills");
        fs::create_dir_all(&profile_skills).unwrap();
        let target = register_agent_instance_target_internal(
            &store,
            "hermes",
            "profile:toggles",
            "Hermes (toggles)",
            &profile_skills.to_string_lossy(),
            true,
            Some("copy".to_string()),
        )
        .unwrap();
        assert!(!target.auto_link_identical);
        assert!(target.enabled);

        let auto_on = set_target_auto_link_identical_internal(&store, &target.id, true).unwrap();
        assert!(auto_on.auto_link_identical);

        let disabled = set_deployment_target_enabled_internal(&store, &target.id, false).unwrap();
        assert!(!disabled.enabled);

        assert!(set_target_auto_link_identical_internal(&store, "missing-target", true).is_err());
        assert!(set_deployment_target_enabled_internal(&store, "missing-target", true).is_err());
    }
}
