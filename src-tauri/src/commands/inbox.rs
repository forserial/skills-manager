//! Unified Target Discovery, Read-Only Target Scanning, Inbox Review Queue,
//! and Nested-Path Adopt-and-Link (Stage 2 Track 3 · sm-w5y.5).
//!
//! All target scans are strictly read-only on disk (Owner Decision #2), honor
//! the WSL non-wake invariant (`wsl.exe -l --running`), and serialize DB
//! persistence per `target_id` inside one write transaction so user
//! dispositions (`ignored`, `external_owned`) and tracked deployments survive
//! rescans and offline roots (`CODEX-11`, `CODEX-12`, `CODEX-13`, `M4`).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use tauri::State;

use crate::core::ownership_classifier::{
    self, OwnershipContext, UnmanagedEntryInput, OWNER_HINT_BROKEN_LINK, OWNER_HINT_CLAUDE_SYNCED,
    OWNER_HINT_CODEX_SYSTEM, OWNER_HINT_CUA_DRIVER, OWNER_HINT_DEV_OVERRIDE,
    OWNER_HINT_HERMES_BUNDLED, OWNER_HINT_HERMES_HUB, OWNER_HINT_HINDSIGHT, OWNER_HINT_ORCA,
};
use crate::core::skill_identity::{
    self, NonWakingPathStatus, PhysicalEntryId, SafeEntryResolution,
};
use crate::core::target_registry::hermes_profiles::{
    self, BundledManifest, HubLockIndex, ProvenanceHintDto, TargetRootAccessibility,
};
use crate::core::target_registry::{
    self, DeploymentRecord, DeploymentTargetRecord, OwnershipClass, StoredBrokenLinkIdentity,
    TargetEntryRecord, TargetKind, UserDisposition,
};
use crate::core::{
    baseline, central_repo, content_hash, deployment_diagnostics,
    error::{AppError, TargetConflictDetail},
    file_watcher, path_guard, scanner, skill_metadata, skill_placement,
    skill_store::{SkillRecord, SkillStore},
    sync_engine::{self, EntryKind},
    sync_metadata, target_sync, tool_adapters,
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
    #[serde(default)]
    pub broken_link_count: usize,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_hint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link_target: Option<String>,
    #[serde(default)]
    pub hindsight_diverged: bool,
    pub first_seen_at: i64,
    pub last_seen_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provenance: Option<ProvenanceHintDto>,
    /// Authoritative backend eligibility for explicit `Adopt & Link` (`CODEX-W3-9`).
    #[serde(default)]
    pub can_link: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cannot_link_reason: Option<String>,
    /// Default binding mode (`"copy"` or `"symlink"`) when `prefer_link` is omitted.
    #[serde(default)]
    pub default_binding_mode: String,
    /// Authoritative backend eligibility for safe `Remove Broken Link` (`CODEX-W8-W3-19`).
    #[serde(default)]
    pub can_remove_broken_link: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub broken_link_blocked_reason: Option<String>,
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
    #[serde(default)]
    pub broken_link_count: usize,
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
    #[serde(default)]
    pub broken_link_count: usize,
    pub ignored_count: usize,
    pub external_owned_count: usize,
    pub targets: Vec<InboxTargetSummaryDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PointerReconcileItemDto {
    pub deployment_id: String,
    pub skill_id: String,
    pub skill_name: String,
    pub target_id: String,
    pub target_display_name: String,
    pub target_path: String,
    pub relative_path: String,
    pub previous_status: String,
    pub observed_status: String,
    pub changed: bool,
    pub is_broken_link: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_link_target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_hint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedReconcileTargetDto {
    pub target_id: String,
    pub display_name: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PointerReconcileReportDto {
    pub dry_run: bool,
    pub targets_checked: usize,
    pub deployments_checked: usize,
    pub updated_count: usize,
    pub ok_count: usize,
    pub foreign_replaced_count: usize,
    pub missing_count: usize,
    pub broken_link_count: usize,
    pub skipped_targets: Vec<SkippedReconcileTargetDto>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unverified_warnings: Vec<String>,
    pub items: Vec<PointerReconcileItemDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoveBrokenLinkOutcomeDto {
    pub ok: bool,
    pub dry_run: bool,
    pub entry_id: String,
    pub target_id: String,
    pub target_display_name: String,
    pub relative_path: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link_target: Option<String>,
    pub removed_from_disk: bool,
    pub db_entry_removed: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pruned_parent_dirs: Vec<String>,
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

pub fn discover_hermes_profiles_with_policy_internal(
    store: &SkillStore,
    local_only: bool,
) -> Result<Vec<DeploymentTargetRecord>, AppError> {
    hermes_profiles::discover_and_register_hermes_profiles_with_policy(store, local_only)
        .map_err(AppError::io)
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
    link_target: Option<String>,
    broken_identity: Option<StoredBrokenLinkIdentity>,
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
    skipped_offline_links: HashSet<String>,
    walk_incomplete: bool,
}

fn should_skip_scan_name(name: &str) -> bool {
    name.starts_with('.') || NON_DOT_SCAN_SKIP_DIRS.contains(&name)
}

fn is_embedded_bundle_container(root: &Path, dir: &Path) -> bool {
    dir != root
        && !matches!(
            skill_identity::inspect_dir_entry_non_waking(&dir.join("skills")),
            SafeEntryResolution::Skip
        )
}

fn is_link_kind(kind: EntryKind) -> bool {
    matches!(kind, EntryKind::Symlink | EntryKind::Junction)
}

fn broken_link_kind_str(kind: EntryKind) -> &'static str {
    match kind {
        EntryKind::Junction => "junction",
        _ => "symlink",
    }
}

fn exact_rel_key(rel: &str) -> String {
    target_registry::normalize_relative_path(rel)
}

/// Bind live observed relative paths to existing records (`TargetEntryRecord` or
/// enabled `DeploymentRecord`) in two passes:
///
/// - **Pass A (exact path first):** Any existing row whose exact normalized path is
///   still observed on disk binds 1-to-1 to that observation and never participates as
///   a rename source for a sibling directory.
/// - **Pass B (unambiguous folded rename fallback, `case_insensitive` only):** Among
///   vanished existing rows (not matched in Pass A) and unmatched live observations,
///   carry an existing row across a spelling change only when both the unmatched
///   existing bucket and eligible unmatched observation bucket for that folded key
///   have length 1.
fn match_observed_paths_to_existing<'a, T, F>(
    skills_root: &Path,
    observed_exact: &HashSet<String>,
    exact_reserved: &HashSet<String>,
    existing: impl IntoIterator<Item = &'a T>,
    existing_rel: F,
    case_insensitive: bool,
) -> HashMap<String, &'a T>
where
    F: Fn(&T) -> &str,
{
    let mut matched: HashMap<String, &'a T> = HashMap::new();
    let mut unmatched_existing: Vec<&'a T> = Vec::new();

    for record in existing {
        let exact = exact_rel_key(existing_rel(record));
        if observed_exact.contains(&exact) {
            matched.insert(exact, record);
        } else {
            unmatched_existing.push(record);
        }
    }

    if !case_insensitive || unmatched_existing.is_empty() {
        return matched;
    }

    let mut unmatched_existing_by_fold: HashMap<String, Vec<&'a T>> = HashMap::new();
    for record in unmatched_existing {
        let folded = target_registry::fold_relative_path_for_fs(existing_rel(record), true);
        unmatched_existing_by_fold
            .entry(folded)
            .or_default()
            .push(record);
    }

    let mut unmatched_obs_by_fold: HashMap<String, Vec<String>> = HashMap::new();
    for obs_exact in observed_exact {
        if matched.contains_key(obs_exact) {
            continue;
        }
        let folded = target_registry::fold_relative_path_for_fs(obs_exact, true);
        unmatched_obs_by_fold
            .entry(folded)
            .or_default()
            .push(obs_exact.clone());
    }

    for (folded, mut existing_bucket) in unmatched_existing_by_fold {
        if existing_bucket.len() != 1 {
            continue;
        }
        let Some(obs_bucket) = unmatched_obs_by_fold.remove(&folded) else {
            continue;
        };
        let record = existing_bucket.remove(0);
        let old_rel = existing_rel(record);
        // Only carry an existing row's ID/disposition to a differently-spelled
        // observation if both spellings physically alias the same entry on disk,
        // or the prior path genuinely vanished from disk (`NotFound`). A still-present
        // non-skill directory (e.g. `SKILL.md` renamed to `SKILL.saved`) must retain
        // its own record rather than transferring identity to a folded sibling.
        let old_path_vanished = matches!(
            skill_identity::resolve_path_non_waking(
                &skills_root.join(exact_rel_key(old_rel)),
                false,
                true,
            ),
            NonWakingPathStatus::MissingTail { .. }
        );
        let mut eligible: Vec<String> = obs_bucket
            .into_iter()
            .filter(|obs_exact| {
                target_registry::paths_are_physical_aliases_on_disk(
                    skills_root,
                    old_rel,
                    obs_exact,
                ) || (old_path_vanished && !exact_reserved.contains(obs_exact))
            })
            .collect();
        if eligible.len() == 1 {
            matched.insert(eligible.remove(0), record);
        }
    }

    matched
}

struct MatchedScanRecords<'a> {
    dep_by_exact: HashMap<String, &'a DeploymentRecord>,
    entry_by_exact: HashMap<String, &'a TargetEntryRecord>,
}

fn match_scan_records<'a>(
    skills_root: &Path,
    preclassified: &[PreclassifiedSkill],
    redirected_links: &[ObservedRedirectedLink],
    dangling: &[ObservedDangling],
    skipped_offline_links: &HashSet<String>,
    existing_deployments: &'a [DeploymentRecord],
    existing_entries: &'a [TargetEntryRecord],
    case_insensitive: bool,
) -> MatchedScanRecords<'a> {
    let mut observed_exact: HashSet<String> = HashSet::new();
    for item in preclassified {
        observed_exact.insert(exact_rel_key(&item.obs.relative_path));
    }
    for item in redirected_links {
        observed_exact.insert(exact_rel_key(&item.relative_path));
    }
    for item in dangling {
        observed_exact.insert(exact_rel_key(&item.relative_path));
    }
    for rel in skipped_offline_links {
        observed_exact.insert(exact_rel_key(rel));
    }

    let exact_entry_matches: HashSet<String> = existing_entries
        .iter()
        .map(|e| exact_rel_key(&e.relative_path))
        .filter(|k| observed_exact.contains(k))
        .collect();
    let exact_dep_matches: HashSet<String> = existing_deployments
        .iter()
        .filter(|d| d.enabled)
        .map(|d| exact_rel_key(&d.relative_path))
        .filter(|k| observed_exact.contains(k))
        .collect();

    let dep_by_exact = match_observed_paths_to_existing(
        skills_root,
        &observed_exact,
        &exact_entry_matches,
        existing_deployments.iter().filter(|d| d.enabled),
        |d| &d.relative_path,
        case_insensitive,
    );
    let entry_by_exact = match_observed_paths_to_existing(
        skills_root,
        &observed_exact,
        &exact_dep_matches,
        existing_entries.iter(),
        |e| &e.relative_path,
        case_insensitive,
    );

    MatchedScanRecords {
        dep_by_exact,
        entry_by_exact,
    }
}

fn walk_target_root_readonly(skills_root: &Path, recursive: bool) -> WalkOutcome {
    let mut outcome = WalkOutcome {
        skills: Vec::new(),
        dangling: Vec::new(),
        redirected_links: Vec::new(),
        skipped_offline_links: HashSet::new(),
        walk_incomplete: false,
    };
    let Some(canon_root) = skill_identity::canonicalize_dir_non_waking(skills_root) else {
        // Root disappeared or became inaccessible between accessibility check
        // and walk start (`CODEX-W2-12`): mark incomplete so no rows are pruned.
        outcome.walk_incomplete = true;
        return outcome;
    };
    let mut visited = HashSet::new();

    walk_target_dir_recursive(
        skills_root,
        &canon_root,
        skills_root,
        recursive,
        &mut visited,
        &mut outcome,
    );

    // Re-confirm root is still present and resolves to the same canonical dir
    // after walking so mid-walk root removal/swap cannot prune valid records.
    if skill_identity::canonicalize_dir_non_waking(skills_root).as_deref()
        != Some(canon_root.as_path())
    {
        outcome.walk_incomplete = true;
    }

    outcome
        .skills
        .sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
    outcome
}

fn walk_target_dir_recursive(
    root: &Path,
    canon_root: &Path,
    dir: &Path,
    recursive: bool,
    visited: &mut HashSet<PathBuf>,
    out: &mut WalkOutcome,
) {
    let Some(canon_dir) = skill_identity::canonicalize_dir_non_waking(dir) else {
        out.walk_incomplete = true;
        return;
    };
    if !visited.insert(canon_dir) {
        return;
    }

    let entries = match std::fs::read_dir(dir) {
        Ok(iter) => iter,
        Err(err) => {
            // Root disappearance (`NotFound` on `root`) or any non-NotFound I/O
            // error or vanished root ancestor makes the walk incomplete (`CODEX-W2-12`).
            if dir == root
                || err.kind() != std::io::ErrorKind::NotFound
                || skill_identity::canonicalize_dir_non_waking(root).as_deref() != Some(canon_root)
            {
                out.walk_incomplete = true;
            }
            return;
        }
    };

    for entry_res in entries {
        let entry = match entry_res {
            Ok(e) => e,
            Err(_) => {
                out.walk_incomplete = true;
                continue;
            }
        };

        let name = entry.file_name().to_string_lossy().to_string();
        if should_skip_scan_name(&name) {
            continue;
        }

        let path = entry.path();
        let rel_path = path
            .strip_prefix(root)
            .ok()
            .map(|rel| target_registry::normalize_relative_path(&rel.to_string_lossy()))
            .unwrap_or_default();
        if rel_path.is_empty() {
            continue;
        }

        let (resolved_entry, entry_kind, entry_is_dir) =
            match skill_identity::resolve_path_non_waking(&path, false, false) {
                NonWakingPathStatus::Resolved {
                    resolved_path,
                    entry_kind,
                    is_dir,
                    ..
                } => (resolved_path, entry_kind, is_dir),
                NonWakingPathStatus::UnavailableOffline { .. } => {
                    out.skipped_offline_links.insert(rel_path);
                    continue;
                }
                NonWakingPathStatus::Broken { .. }
                | NonWakingPathStatus::HopLimitOrLoop { .. }
                | NonWakingPathStatus::MissingTail { .. }
                | NonWakingPathStatus::IoError(_) => {
                    out.walk_incomplete = true;
                    continue;
                }
            };

        if is_link_kind(entry_kind) {
            let mode = match entry_kind {
                EntryKind::Junction => "junction",
                _ => "symlink",
            };
            let leaf_obs_before =
                skill_identity::broken_link_leaf_observation_no_follow(&resolved_entry);
            match skill_identity::resolve_path_non_waking(&resolved_entry, true, false) {
                NonWakingPathStatus::UnavailableOffline { .. } => {
                    // Destination points into a stopped WSL distro / offline root:
                    // NEVER mark as broken/missing and never wake the distro.
                    out.skipped_offline_links.insert(rel_path);
                }
                NonWakingPathStatus::Broken {
                    first_leaf_link_target,
                } => {
                    let fallback_target = if first_leaf_link_target.is_none()
                        && leaf_obs_before
                            .as_ref()
                            .and_then(|o| o.raw_link_target.as_ref())
                            .is_none()
                    {
                        std::fs::read_link(&resolved_entry).ok()
                    } else {
                        None
                    };
                    let leaf_obs_after =
                        skill_identity::broken_link_leaf_observation_no_follow(&resolved_entry);
                    let resolved_or_fallback = first_leaf_link_target
                        .as_deref()
                        .or(fallback_target.as_deref());
                    let paired = pair_broken_link_leaf_and_target(
                        leaf_obs_before,
                        leaf_obs_after,
                        resolved_or_fallback,
                    );
                    let link_target = paired
                        .as_ref()
                        .map(|(_, target)| target.clone())
                        .or_else(|| {
                            resolved_or_fallback
                                .map(ownership_classifier::clean_link_target_display)
                                .filter(|s| !s.trim().is_empty())
                        });
                    let found_path = path.to_string_lossy().to_string();
                    let parent_phys = resolved_entry
                        .parent()
                        .and_then(skill_identity::physical_entry_id_no_follow);
                    let broken_identity = match (parent_phys, paired) {
                        (Some(parent_id), Some((obs, target_str))) => {
                            Some(StoredBrokenLinkIdentity {
                                parent_physical_id: skill_identity::format_physical_entry_id(
                                    parent_id,
                                ),
                                leaf_physical_id: skill_identity::format_physical_entry_id(
                                    obs.physical_id,
                                ),
                                entry_kind: broken_link_kind_str(entry_kind).to_string(),
                                found_path: found_path.clone(),
                                link_target: target_str,
                                leaf_timestamp_fingerprint: Some(obs.leaf_fingerprint),
                            })
                        }
                        _ => {
                            out.walk_incomplete = true;
                            None
                        }
                    };
                    out.dangling.push(ObservedDangling {
                        relative_path: rel_path,
                        found_path,
                        link_target,
                        broken_identity,
                    });
                }
                NonWakingPathStatus::HopLimitOrLoop { .. }
                | NonWakingPathStatus::MissingTail { .. }
                | NonWakingPathStatus::IoError(_) => {
                    // Exceeding MAX_LINK_HOPS (16) or hitting a transient I/O error
                    // cannot prove the destination is dangling (hop 17+ may resolve
                    // to a live skill or stopped WSL root). Fail closed: mark the
                    // walk incomplete and preserve any prior persisted observation
                    // (`CODEX-W8-W2-1`, `AGY-W8-W2-6`).
                    out.skipped_offline_links.insert(rel_path);
                    out.walk_incomplete = true;
                }
                NonWakingPathStatus::Resolved {
                    resolved_path: target_resolved,
                    is_dir: true,
                    ..
                } => {
                    if scanner::has_safe_skill_marker(&target_resolved)
                        && skill_metadata::is_valid_skill_dir(&target_resolved)
                    {
                        let parsed = skill_metadata::parse_skill_md(&target_resolved);
                        let raw_hash = content_hash::hash_directory(&target_resolved).ok();
                        let eol_hash =
                            content_hash::hash_directory_eol_insensitive(&target_resolved).ok();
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
                        let stays_in_root =
                            skill_identity::canonicalize_dir_non_waking(&target_resolved)
                                .is_some_and(|ct| ct.starts_with(canon_root) && ct != canon_root);
                        if stays_in_root && !is_embedded_bundle_container(root, &target_resolved) {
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
                NonWakingPathStatus::Resolved { is_dir: false, .. } => {
                    out.redirected_links.push(ObservedRedirectedLink {
                        relative_path: rel_path,
                        found_path: path.to_string_lossy().to_string(),
                        mode,
                    });
                }
            }
            continue;
        }

        if !entry_is_dir {
            continue;
        }

        if scanner::has_safe_skill_marker(&resolved_entry)
            && skill_metadata::is_valid_skill_dir(&resolved_entry)
        {
            let parsed = skill_metadata::parse_skill_md(&resolved_entry);
            let raw_hash = content_hash::hash_directory(&resolved_entry).ok();
            let eol_hash = content_hash::hash_directory_eol_insensitive(&resolved_entry).ok();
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

        if recursive && !is_embedded_bundle_container(root, &resolved_entry) {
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
    /// Cached live `(managed_manifest, has_protected_entries)` per skill id so
    /// `LibraryMatch` is confirmed against live central bytes, `.gitignore`, and
    /// Unix executable bits (`CODEX-W2-16`).
    managed_manifests: HashMap<&'a str, Option<(target_sync::DirManifest, bool)>>,
}

impl<'a> LibraryIndex<'a> {
    fn new(all_managed: &'a [SkillRecord]) -> Self {
        let central_root_canon =
            skill_identity::canonicalize_dir_non_waking(&central_repo::skills_dir());
        let mut canonical_by_id = HashMap::with_capacity(all_managed.len());
        let mut by_canonical_central = HashMap::with_capacity(all_managed.len());
        let mut by_raw_hash: HashMap<&'a str, Vec<&'a SkillRecord>> = HashMap::new();
        let mut by_slug_lower: HashMap<String, Vec<&'a SkillRecord>> = HashMap::new();

        for skill in all_managed {
            if let Some(canon) =
                skill_identity::canonicalize_dir_non_waking(Path::new(&skill.central_path))
            {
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
            managed_manifests: HashMap::new(),
        }
    }

    fn central_managed_manifest(
        &mut self,
        skill: &'a SkillRecord,
    ) -> Option<(target_sync::DirManifest, bool)> {
        if let Some(cached) = self.managed_manifests.get(skill.id.as_str()) {
            return cached.clone();
        }
        let captured = target_sync::ObservedSkillDir::capture(Path::new(&skill.central_path), None)
            .ok()
            .map(|obs| (obs.managed_manifest, !obs.protected_entries.is_empty()));
        self.managed_manifests
            .insert(skill.id.as_str(), captured.clone());
        captured
    }

    /// Match a symlink/junction strictly when its canonical destination lies
    /// inside `central_repo::skills_dir()` and equals a known managed skill.
    fn match_central_symlink(&self, link_path: &Path) -> Option<&'a SkillRecord> {
        let central_root = self.central_root_canon.as_ref()?;
        let resolved = skill_identity::canonicalize_dir_non_waking(link_path)?;
        if !resolved.starts_with(central_root) || resolved == *central_root {
            return None;
        }
        self.by_canonical_central.get(&resolved).copied()
    }

    fn symlink_matches_skill(&self, link_path: &Path, skill_id: &str) -> bool {
        let Some(expected) = self.canonical_by_id.get(skill_id) else {
            return false;
        };
        match skill_identity::resolve_path_non_waking(link_path, true, false) {
            NonWakingPathStatus::Resolved {
                resolved_path,
                is_dir: true,
                ..
            } => skill_identity::same_physical_dir_root_non_waking(&resolved_path, expected),
            _ => false,
        }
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

    fn pick_unique_name_match<'b>(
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
        let fm_sanitized = frontmatter_name
            .and_then(skill_metadata::sanitize_skill_name)
            .map(|s| s.to_ascii_lowercase());
        let matching: Vec<&'b SkillRecord> = candidates
            .iter()
            .copied()
            .filter(|s| {
                let dir_matches = Path::new(&s.central_path)
                    .file_name()
                    .is_some_and(|n| n.to_string_lossy().to_ascii_lowercase() == leaf_lower);
                let skill_name_lower = s.name.trim().to_ascii_lowercase();
                let leaf_name_matches = skill_name_lower == leaf_lower;
                let fm_matches = fm_lower
                    .as_deref()
                    .is_some_and(|fm| skill_name_lower == fm)
                    || fm_sanitized
                        .as_deref()
                        .is_some_and(|fm| skill_name_lower == fm);
                dir_matches || leaf_name_matches || fm_matches
            })
            .collect();
        if matching.len() == 1 {
            Some(matching[0])
        } else {
            None
        }
    }

    /// Classify an unmanaged real directory against the central library (`CODEX-W2-16`, `R2-09`):
    /// - Collects ALL central library skills whose live managed manifest equals
    ///   the observed entry's managed manifest (covering `.gitignore`, live bytes,
    ///   Unix executable bits, and protected-entry absence).
    /// - Exactly 1 exact match (or 1 unambiguous leaf/frontmatter-name match among
    ///   multiple identical candidates) -> `(OwnershipClass::LibraryMatch, Some(id))`.
    /// - 2+ ambiguous identical candidates with no unique name match ->
    ///   `(OwnershipClass::LibraryDiverged, None)` so it stays visible in Inbox
    ///   and is NEVER auto-linked (`R2-09`).
    /// - Same slug / frontmatter `name:` (or stale-hash candidate) with any
    ///   content, `.gitignore`, executable-bit, or protected-entry difference ->
    ///   `(OwnershipClass::LibraryDiverged, unique_id_or_none)`.
    /// - No match -> `(OwnershipClass::AgentAuthored, None)`.
    fn classify_real_dir(&mut self, obs: &ObservedSkill) -> (OwnershipClass, Option<String>) {
        // Gather slug/frontmatter-name candidates (always checked even when
        // `skills.content_hash` in SQLite is stale after an external edit).
        let mut slug_candidates: Vec<&'a SkillRecord> = Vec::new();
        let push_unique = |dest: &mut Vec<&'a SkillRecord>, list: &[&'a SkillRecord]| {
            for &skill in list {
                if !dest.iter().any(|s| s.id == skill.id) {
                    dest.push(skill);
                }
            }
        };

        let leaf_lower = obs.leaf_name.to_ascii_lowercase();
        if let Some(list) = self.by_slug_lower.get(&leaf_lower) {
            push_unique(&mut slug_candidates, list);
        }
        if let Some(fm) = obs.frontmatter_name.as_deref() {
            let fm_lower = fm.trim().to_ascii_lowercase();
            if let Some(list) = self.by_slug_lower.get(&fm_lower) {
                push_unique(&mut slug_candidates, list);
            }
            if let Some(sanitized) = skill_metadata::sanitize_skill_name(fm) {
                let s_lower = sanitized.to_ascii_lowercase();
                if let Some(list) = self.by_slug_lower.get(&s_lower) {
                    push_unique(&mut slug_candidates, list);
                }
            }
        }

        let mut raw_hash_candidates: Vec<&'a SkillRecord> = Vec::new();
        if let Some(raw_hash) = obs.raw_hash.as_deref() {
            if let Some(list) = self.by_raw_hash.get(raw_hash) {
                push_unique(&mut raw_hash_candidates, list);
            }
        }

        let mut eol_candidates: Vec<&'a SkillRecord> = Vec::new();
        if let Some(obs_eol) = obs.eol_hash.as_deref() {
            self.ensure_eol_hash_index();
            if let Some(list) = self.by_eol_hash.get(obs_eol) {
                push_unique(&mut eol_candidates, list);
            }
        }

        // Deduplicated union of ALL candidate library skills so we never pick
        // the first raw-hash hit while another identical library skill exists (`R2-09`).
        let mut all_exact_candidates: Vec<&'a SkillRecord> = Vec::new();
        push_unique(&mut all_exact_candidates, &raw_hash_candidates);
        push_unique(&mut all_exact_candidates, &slug_candidates);
        push_unique(&mut all_exact_candidates, &eol_candidates);

        // Capture target managed manifest once lazily if any candidate exists.
        let obs_path = Path::new(&obs.found_path);
        let exact_matches: Vec<&'a SkillRecord> = if all_exact_candidates.is_empty() {
            Vec::new()
        } else if let Some((obs_manifest, obs_has_protected)) =
            target_sync::ObservedSkillDir::capture(obs_path, None)
                .ok()
                .map(|o| (o.managed_manifest, !o.protected_entries.is_empty()))
        {
            if obs_has_protected {
                Vec::new()
            } else {
                let mut exact = Vec::new();
                for &cand in &all_exact_candidates {
                    if let Some((central_manifest, central_has_protected)) =
                        self.central_managed_manifest(cand)
                    {
                        if !central_has_protected
                            && target_sync::manifests_equal(&central_manifest, &obs_manifest)
                        {
                            exact.push(cand);
                        }
                    }
                }
                exact
            }
        } else {
            Vec::new()
        };

        if exact_matches.len() == 1 {
            return (OwnershipClass::LibraryMatch, Some(exact_matches[0].id.clone()));
        }
        if exact_matches.len() > 1 {
            if let Some(unique) = Self::pick_unique_name_match(
                &exact_matches,
                &obs.leaf_name,
                obs.frontmatter_name.as_deref(),
            ) {
                return (OwnershipClass::LibraryMatch, Some(unique.id.clone()));
            }
            let names: Vec<&str> = exact_matches.iter().map(|s| s.name.as_str()).collect();
            log::debug!(
                "Ambiguous exact library match for {} (candidates: {}); keeping visible in Inbox without matched_skill_id",
                obs.relative_path,
                names.join(", ")
            );
            return (OwnershipClass::LibraryDiverged, None);
        }

        // Same slug/name (or stale-hash) candidate that failed exact manifest equality
        // must surface in Inbox as `LibraryDiverged`.
        if !slug_candidates.is_empty() {
            let best = Self::pick_unique_name_match(
                &slug_candidates,
                &obs.leaf_name,
                obs.frontmatter_name.as_deref(),
            );
            return (OwnershipClass::LibraryDiverged, best.map(|s| s.id.clone()));
        }
        if !raw_hash_candidates.is_empty() {
            let best = Self::pick_unique_name_match(
                &raw_hash_candidates,
                &obs.leaf_name,
                obs.frontmatter_name.as_deref(),
            );
            return (OwnershipClass::LibraryDiverged, best.map(|s| s.id.clone()));
        }

        (OwnershipClass::AgentAuthored, None)
    }
}

struct PreclassifiedSkill {
    obs: ObservedSkill,
    central_link_skill_id: Option<String>,
    central_link_source_hash: Option<String>,
    ownership_class: OwnershipClass,
    matched_skill_id: Option<String>,
    owner_hint: Option<String>,
    link_target: Option<String>,
    default_disposition: UserDisposition,
    deterministic_classification: bool,
}

struct PreclassifiedWalk {
    skills: Vec<PreclassifiedSkill>,
    dangling: Vec<ObservedDangling>,
    redirected_links: Vec<ObservedRedirectedLink>,
    skipped_offline_links: HashSet<String>,
    scan_complete: bool,
}

struct ResolvedEntryUpdate {
    ownership_class: OwnershipClass,
    matched_skill_id: Option<String>,
    owner_hint: Option<String>,
    link_target: Option<String>,
    user_disposition: UserDisposition,
    force_write_class_and_disposition: bool,
}

fn empty_offline_summary(target: &DeploymentTargetRecord, skip_reason: String) -> TargetScanSummaryDto {
    TargetScanSummaryDto {
        target_id: target.id.clone(),
        display_name: target.display_name.clone(),
        kind: target.kind,
        agent_key: target.agent_key.clone(),
        complete: false,
        skipped_offline: true,
        skip_reason: Some(skip_reason),
        tracked_deployments: 0,
        reconciled_symlinks: 0,
        agent_authored_count: 0,
        vendor_bundled_count: 0,
        vendor_bundled_edited_count: 0,
        library_match_count: 0,
        library_diverged_count: 0,
        third_party_count: 0,
        broken_link_count: 0,
        pruned_entries: 0,
    }
}

fn increment_summary_class(summary: &mut TargetScanSummaryDto, class: OwnershipClass) {
    match class {
        OwnershipClass::AgentAuthored => summary.agent_authored_count += 1,
        OwnershipClass::VendorBundled => summary.vendor_bundled_count += 1,
        OwnershipClass::VendorBundledEdited => summary.vendor_bundled_edited_count += 1,
        OwnershipClass::LibraryMatch => summary.library_match_count += 1,
        OwnershipClass::LibraryDiverged => summary.library_diverged_count += 1,
        OwnershipClass::ThirdParty => summary.third_party_count += 1,
        OwnershipClass::BrokenLink => summary.broken_link_count += 1,
        OwnershipClass::Archived | OwnershipClass::Stray => {}
    }
}

fn check_scan_root_non_waking(effective_root: &str) -> Result<(), String> {
    hermes_profiles::with_wsl_probe_pass(|| {
        if let Some(block) = hermes_profiles::check_wsl_path_block(effective_root) {
            return Err(block.short_reason());
        }
        match skill_identity::resolve_path_non_waking(Path::new(effective_root), true, false) {
            NonWakingPathStatus::Resolved { is_dir: true, .. } => Ok(()),
            NonWakingPathStatus::UnavailableOffline { reason } => {
                if let Some(block) = hermes_profiles::check_wsl_path_block(effective_root) {
                    Err(block.short_reason())
                } else {
                    Err(reason)
                }
            }
            _ => Err("root_inaccessible".to_string()),
        }
    })
}

fn default_disposition_for_class(
    class: OwnershipClass,
    owner_hint: Option<&str>,
) -> UserDisposition {
    match class {
        OwnershipClass::VendorBundled => UserDisposition::ExternalOwned,
        OwnershipClass::ThirdParty => match owner_hint {
            Some(
                OWNER_HINT_ORCA
                | OWNER_HINT_HINDSIGHT
                | OWNER_HINT_CUA_DRIVER
                | OWNER_HINT_DEV_OVERRIDE
                | OWNER_HINT_CLAUDE_SYNCED
                | OWNER_HINT_CODEX_SYSTEM
                | OWNER_HINT_HERMES_BUNDLED
                | OWNER_HINT_HERMES_HUB,
            ) => UserDisposition::ExternalOwned,
            _ => UserDisposition::Inbox,
        },
        OwnershipClass::BrokenLink
        | OwnershipClass::AgentAuthored
        | OwnershipClass::VendorBundledEdited
        | OwnershipClass::LibraryDiverged
        | OwnershipClass::LibraryMatch
        | OwnershipClass::Archived
        | OwnershipClass::Stray => UserDisposition::Inbox,
    }
}

fn entry_has_explicit_disposition(
    prev: &TargetEntryRecord,
    explicit_dispositions: &BTreeMap<String, String>,
) -> bool {
    explicit_dispositions.contains_key(&prev.id)
        || prev.user_disposition == UserDisposition::Ignored
        || prev.user_disposition
            != default_disposition_for_class(prev.ownership_class, prev.owner_hint.as_deref())
}

fn resolve_rescan_entry_state(
    existing: Option<&TargetEntryRecord>,
    new_class: OwnershipClass,
    new_matched_skill_id: Option<String>,
    new_owner_hint: Option<String>,
    new_link_target: Option<String>,
    default_disposition: UserDisposition,
    deterministic: bool,
    explicit_dispositions: &BTreeMap<String, String>,
) -> ResolvedEntryUpdate {
    let Some(prev) = existing else {
        return ResolvedEntryUpdate {
            ownership_class: new_class,
            matched_skill_id: new_matched_skill_id,
            owner_hint: new_owner_hint,
            link_target: new_link_target,
            user_disposition: default_disposition,
            force_write_class_and_disposition: false,
        };
    };

    let is_explicit = entry_has_explicit_disposition(prev, explicit_dispositions);

    // Transition 1: healthy entry broke and became a dangling link.
    // Refresh live disk ownership metadata while preserving any explicit operator
    // disposition (`CODEX-W8-W2-14`); automatically assigned dispositions move to `Inbox`.
    if prev.ownership_class != OwnershipClass::BrokenLink && new_class == OwnershipClass::BrokenLink
    {
        let next_disposition = if is_explicit {
            prev.user_disposition
        } else {
            UserDisposition::Inbox
        };
        return ResolvedEntryUpdate {
            ownership_class: OwnershipClass::BrokenLink,
            matched_skill_id: None,
            owner_hint: new_owner_hint.or_else(|| Some(OWNER_HINT_BROKEN_LINK.to_string())),
            link_target: new_link_target,
            user_disposition: next_disposition,
            force_write_class_and_disposition: true,
        };
    }

    // Transition 2: previously broken link was repaired and now resolves cleanly.
    // Refresh live disk ownership metadata while preserving explicit operator
    // dispositions (`CODEX-W8-W2-14`); automatic `Inbox` returns to classifier default.
    if prev.ownership_class == OwnershipClass::BrokenLink && new_class != OwnershipClass::BrokenLink
    {
        let next_disposition = if is_explicit {
            prev.user_disposition
        } else {
            default_disposition
        };
        return ResolvedEntryUpdate {
            ownership_class: new_class,
            matched_skill_id: new_matched_skill_id,
            owner_hint: new_owner_hint,
            link_target: new_link_target,
            user_disposition: next_disposition,
            force_write_class_and_disposition: true,
        };
    }

    // Steady state: preserve explicit operator disposition overrides while
    // refreshing deterministic ownership metadata (`owner_hint`, `link_target`).
    if prev.user_disposition == UserDisposition::ExternalOwned {
        if deterministic {
            return ResolvedEntryUpdate {
                ownership_class: new_class,
                matched_skill_id: prev.matched_skill_id.clone(),
                owner_hint: new_owner_hint.or_else(|| prev.owner_hint.clone()),
                link_target: new_link_target,
                user_disposition: UserDisposition::ExternalOwned,
                force_write_class_and_disposition: true,
            };
        }
        return ResolvedEntryUpdate {
            ownership_class: prev.ownership_class,
            matched_skill_id: prev.matched_skill_id.clone(),
            owner_hint: prev.owner_hint.clone(),
            link_target: new_link_target.or_else(|| prev.link_target.clone()),
            user_disposition: prev.user_disposition,
            force_write_class_and_disposition: false,
        };
    }

    ResolvedEntryUpdate {
        ownership_class: new_class,
        matched_skill_id: new_matched_skill_id,
        owner_hint: new_owner_hint,
        link_target: new_link_target,
        user_disposition: prev.user_disposition,
        force_write_class_and_disposition: false,
    }
}

fn upsert_target_entry_scan_in_conn(
    conn: &rusqlite::Connection,
    entry: &TargetEntryRecord,
    force_write_class_and_disposition: bool,
) -> rusqlite::Result<String> {
    if !force_write_class_and_disposition {
        let saved = target_registry::upsert_target_entry_observation_in_conn(conn, entry)?;
        return Ok(saved.id);
    }

    let relative_path = target_registry::normalize_relative_path(&entry.relative_path);
    let existing_id: Option<String> = conn
        .query_row(
            "SELECT id FROM target_entries WHERE id = ?1 AND target_id = ?2",
            params![entry.id, entry.target_id],
            |row| row.get(0),
        )
        .optional()?;

    if let Some(existing_id) = existing_id {
        conn.execute(
            "DELETE FROM target_entries WHERE target_id = ?1 AND relative_path = ?2 AND id != ?3",
            params![entry.target_id, relative_path, existing_id],
        )?;
        conn.execute(
            "UPDATE target_entries
             SET relative_path = ?1,
                 found_path = ?2,
                 frontmatter_name = COALESCE(?3, frontmatter_name),
                 fingerprint = ?4,
                 ownership_class = ?5,
                 matched_skill_id = ?6,
                 user_disposition = ?7,
                 owner_hint = ?8,
                 link_target = ?9,
                 last_seen_at = ?10
             WHERE id = ?11",
            params![
                relative_path,
                entry.found_path,
                entry.frontmatter_name,
                entry.fingerprint,
                entry.ownership_class.as_str(),
                entry.matched_skill_id,
                entry.user_disposition.as_str(),
                entry.owner_hint,
                entry.link_target,
                entry.last_seen_at,
                existing_id,
            ],
        )?;
        target_registry::bump_target_mutation_epoch_in_conn(conn, &entry.target_id)?;
        return Ok(existing_id);
    }

    let saved = target_registry::upsert_target_entry_observation_in_conn(conn, entry)?;
    Ok(saved.id)
}

fn preclassify_walk(
    mut walk: WalkOutcome,
    skills_root: &Path,
    index: &mut LibraryIndex<'_>,
) -> PreclassifiedWalk {
    let bundled_manifest = match BundledManifest::try_load(skills_root) {
        Ok(manifest) => manifest,
        Err(_) => {
            // Inaccessible / offline / cyclic `.bundled_manifest`: mark scan
            // incomplete without touching any offline root (`CODEX-W8-W2-7`).
            walk.walk_incomplete = true;
            BundledManifest::default()
        }
    };
    let hub_lock = match HubLockIndex::try_load(skills_root) {
        Ok(lock) => lock,
        Err(_) => {
            // Inaccessible / offline / cyclic `.hub` or `.hub/lock.json`: mark
            // scan incomplete without touching any offline root (`CODEX-W8-W2-7`).
            walk.walk_incomplete = true;
            HubLockIndex::default()
        }
    };
    let effective_home = target_registry::effective_home_dir();
    let central_skills_dir = central_repo::skills_dir();

    let mut ownership_ctx = OwnershipContext::new(skills_root)
        .with_bundled_manifest(&bundled_manifest)
        .with_hub_lock(&hub_lock)
        .with_central_skills_dir(&central_skills_dir);
    if let Some(ref home) = effective_home {
        ownership_ctx = ownership_ctx.with_effective_home(home);
    }

    let mut preclassified = Vec::with_capacity(walk.skills.len());
    for obs in walk.skills {
        let entry_path = Path::new(&obs.found_path);
        if obs.is_link {
            let matched = index.match_central_symlink(entry_path);
            let central_link_skill_id = matched.map(|m| m.id.clone());
            let central_link_source_hash = matched.and_then(|m| m.content_hash.clone());
            if central_link_skill_id.is_some() {
                preclassified.push(PreclassifiedSkill {
                    obs,
                    central_link_skill_id,
                    central_link_source_hash,
                    ownership_class: OwnershipClass::LibraryMatch,
                    matched_skill_id: None,
                    owner_hint: None,
                    link_target: None,
                    default_disposition: UserDisposition::Inbox,
                    deterministic_classification: false,
                });
                continue;
            }

            let decision = ownership_classifier::classify_unmanaged_entry(
                &ownership_ctx,
                &UnmanagedEntryInput {
                    entry_path,
                    relative_path: &obs.relative_path,
                    frontmatter_name: obs.frontmatter_name.as_deref(),
                },
            );
            let (ownership_class, owner_hint, link_target, default_disposition, deterministic) =
                match decision {
                    Ok(dec) => match dec.classification {
                        Some(classified) => (
                            classified.ownership_class,
                            Some(classified.owner_hint),
                            dec.link_target,
                            classified.default_disposition,
                            true,
                        ),
                        None => (
                            OwnershipClass::ThirdParty,
                            None,
                            dec.link_target,
                            UserDisposition::Inbox,
                            false,
                        ),
                    },
                    Err(_) => (
                        OwnershipClass::ThirdParty,
                        None,
                        None,
                        UserDisposition::Inbox,
                        false,
                    ),
                };

            preclassified.push(PreclassifiedSkill {
                obs,
                central_link_skill_id: None,
                central_link_source_hash: None,
                ownership_class,
                matched_skill_id: None,
                owner_hint,
                link_target,
                default_disposition,
                deterministic_classification: deterministic,
            });
            continue;
        }

        let decision = ownership_classifier::classify_unmanaged_entry(
            &ownership_ctx,
            &UnmanagedEntryInput {
                entry_path,
                relative_path: &obs.relative_path,
                frontmatter_name: obs.frontmatter_name.as_deref(),
            },
        );
        match decision {
            Ok(dec) if dec.classification.is_some() => {
                let classified = dec.classification.expect("checked is_some");
                preclassified.push(PreclassifiedSkill {
                    obs,
                    central_link_skill_id: None,
                    central_link_source_hash: None,
                    ownership_class: classified.ownership_class,
                    matched_skill_id: None,
                    owner_hint: Some(classified.owner_hint),
                    link_target: dec.link_target,
                    default_disposition: classified.default_disposition,
                    deterministic_classification: true,
                });
            }
            Ok(dec) => {
                let (ownership_class, matched_skill_id) = index.classify_real_dir(&obs);
                preclassified.push(PreclassifiedSkill {
                    obs,
                    central_link_skill_id: None,
                    central_link_source_hash: None,
                    ownership_class,
                    matched_skill_id,
                    owner_hint: None,
                    link_target: dec.link_target,
                    default_disposition: UserDisposition::Inbox,
                    deterministic_classification: false,
                });
            }
            Err(_) => {
                let (ownership_class, matched_skill_id) = index.classify_real_dir(&obs);
                preclassified.push(PreclassifiedSkill {
                    obs,
                    central_link_skill_id: None,
                    central_link_source_hash: None,
                    ownership_class,
                    matched_skill_id,
                    owner_hint: None,
                    link_target: None,
                    default_disposition: UserDisposition::Inbox,
                    deterministic_classification: false,
                });
            }
        }
    }

    PreclassifiedWalk {
        skills: preclassified,
        dangling: walk.dangling,
        redirected_links: walk.redirected_links,
        skipped_offline_links: walk.skipped_offline_links,
        scan_complete: !walk.walk_incomplete,
    }
}

fn deployment_needs_base_heal(dep: &DeploymentRecord) -> bool {
    match dep.deployed_tree_oid.as_deref() {
        None => true,
        Some(oid) => baseline::read_verified_deployment_tree(&dep.id, oid)
            .ok()
            .flatten()
            .is_none(),
    }
}

/// Auto-heal missing/unverified `deployed_tree_oid` on tracked copy deployments
/// confirmed equal to the central library during an authorized scan (`CODEX-W2-27`).
///
/// Runs under `TargetMutationLock` after the scan transaction commits and
/// re-verifies `FullInventory` so no concurrent edit can be silently absorbed.
fn auto_heal_equal_legacy_copies(
    store: &SkillStore,
    target: &DeploymentTargetRecord,
    candidate_dep_ids: &[String],
) {
    if candidate_dep_ids.is_empty() {
        return;
    }

    for dep_id in candidate_dep_ids {
        let Ok(_lock) = target_sync::TargetMutationLock::acquire(
            &target.id,
            "auto-heal equal legacy copy deployment base",
        ) else {
            continue;
        };

        let Ok(Some(dep)) = store.get_deployment(dep_id) else {
            continue;
        };
        if !dep.enabled || dep.mode != "copy" || !deployment_needs_base_heal(&dep) {
            continue;
        }
        let Ok(Some(skill)) = store.get_skill_by_id(&dep.skill_id) else {
            continue;
        };
        let Ok(central_dir) =
            target_sync::validated_library_dir(&skill.name, &skill.central_path)
        else {
            continue;
        };
        let Ok(target_dir) =
            target_sync::validated_target_path(target, &dep.relative_path, &dep.target_path)
        else {
            continue;
        };

        let Ok(central_obs) = target_sync::ObservedSkillDir::capture(&central_dir, None) else {
            continue;
        };
        let Ok(target_obs) = target_sync::ObservedSkillDir::capture(&target_dir, None) else {
            continue;
        };
        if !central_obs.protected_entries.is_empty() || !target_obs.protected_entries.is_empty() {
            continue;
        }
        if !target_sync::manifests_equal(
            &central_obs.managed_manifest,
            &target_obs.managed_manifest,
        ) {
            continue;
        }

        let Ok(oid) =
            baseline::write_deployment_tree_from_entries(&central_obs.managed_tree_entries())
        else {
            continue;
        };

        // Re-verify neither side changed while writing the tree object.
        let still_equal = target_sync::FullInventory::capture(&central_dir)
            .ok()
            .is_some_and(|inv| inv == central_obs.inventory)
            && target_sync::FullInventory::capture(&target_dir)
                .ok()
                .is_some_and(|inv| inv == target_obs.inventory);
        if !still_equal {
            continue;
        }

        let Ok(ref_pin) = baseline::CommittedRefPin::pin(&dep.id, &oid) else {
            continue;
        };

        let updated = DeploymentRecord {
            deployed_tree_oid: Some(oid),
            ..dep.clone()
        };
        if store
            .update_existing_deployment_atomic(&updated, Some("copy"), false, false)
            .is_err()
        {
            let _ = ref_pin.rollback();
        } else {
            ref_pin.finalize();
        }
    }
}

/// Side-effect-free `--dry-run` scan preview of one target (`CODEX-W2-24`).
/// Never writes to SQLite, `baselines.git`, or disk.
pub fn scan_deployment_target_preview_internal(
    store: &SkillStore,
    target: &DeploymentTargetRecord,
) -> Result<TargetScanSummaryDto, AppError> {
    hermes_profiles::with_wsl_probe_pass(|| scan_deployment_target_preview_in_pass(store, target))
}

fn scan_deployment_target_preview_in_pass(
    store: &SkillStore,
    target: &DeploymentTargetRecord,
) -> Result<TargetScanSummaryDto, AppError> {
    let effective_skills_dir = skill_identity::effective_target_skills_dir(store, target);
    if let Err(skip_reason) = check_scan_root_non_waking(&effective_skills_dir) {
        return Ok(empty_offline_summary(target, skip_reason));
    }

    let skills_root = Path::new(&effective_skills_dir);
    let recursive = target.recursive_scan || target.agent_key == "hermes";
    let walk = walk_target_root_readonly(skills_root, recursive);
    let all_managed = store.get_all_skills().map_err(AppError::db)?;
    let mut index = LibraryIndex::new(&all_managed);
    let PreclassifiedWalk {
        skills: preclassified,
        dangling,
        redirected_links: redirected,
        skipped_offline_links,
        scan_complete,
    } = preclassify_walk(walk, skills_root, &mut index);

    let existing_deployments = store
        .list_deployments_for_target(&target.id)
        .map_err(AppError::db)?;
    let existing_entries = store
        .list_target_entries(Some(&target.id))
        .map_err(AppError::db)?;
    let explicit_dispositions = store
        .list_explicit_entry_dispositions()
        .map_err(AppError::db)?;
    let case_insensitive = target_registry::dir_uses_case_insensitive_fs(&effective_skills_dir);

    let MatchedScanRecords {
        dep_by_exact,
        entry_by_exact,
    } = match_scan_records(
        skills_root,
        &preclassified,
        &redirected,
        &dangling,
        &skipped_offline_links,
        &existing_deployments,
        &existing_entries,
        case_insensitive,
    );

    let mut seen_entry_ids: HashSet<String> = HashSet::new();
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
        broken_link_count: 0,
        pruned_entries: 0,
    };

    for item in &preclassified {
        let obs = &item.obs;
        let exact_key = exact_rel_key(&obs.relative_path);
        let existing_entry = entry_by_exact.get(&exact_key).copied();

        if dep_by_exact.contains_key(&exact_key) {
            summary.tracked_deployments += 1;
            if let Some(entry) = existing_entry.filter(|e| {
                matches!(
                    e.user_disposition,
                    UserDisposition::ExternalOwned | UserDisposition::Ignored
                )
            }) {
                seen_entry_ids.insert(entry.id.clone());
            }
            continue;
        }
        if obs.is_link && item.central_link_skill_id.is_some() {
            if let Some(entry) = existing_entry.filter(|e| {
                matches!(
                    e.user_disposition,
                    UserDisposition::ExternalOwned | UserDisposition::Ignored
                )
            }) {
                seen_entry_ids.insert(entry.id.clone());
                continue;
            }
            summary.reconciled_symlinks += 1;
            summary.tracked_deployments += 1;
            continue;
        }

        let resolved = resolve_rescan_entry_state(
            existing_entry,
            item.ownership_class,
            item.matched_skill_id.clone(),
            item.owner_hint.clone(),
            item.link_target.clone(),
            item.default_disposition,
            item.deterministic_classification,
            &explicit_dispositions,
        );
        if let Some(entry) = existing_entry {
            seen_entry_ids.insert(entry.id.clone());
        }
        if resolved.user_disposition != UserDisposition::Ignored {
            increment_summary_class(&mut summary, resolved.ownership_class);
        }
    }

    for item in &dangling {
        let exact_key = exact_rel_key(&item.relative_path);
        if dep_by_exact.contains_key(&exact_key) {
            if let Some(entry) = entry_by_exact.get(&exact_key).copied() {
                seen_entry_ids.insert(entry.id.clone());
            }
            continue;
        }
        let existing_entry = entry_by_exact.get(&exact_key).copied();
        let resolved = resolve_rescan_entry_state(
            existing_entry,
            OwnershipClass::BrokenLink,
            None,
            Some(OWNER_HINT_BROKEN_LINK.to_string()),
            item.link_target.clone(),
            UserDisposition::Inbox,
            true,
            &explicit_dispositions,
        );
        if let Some(entry) = existing_entry {
            seen_entry_ids.insert(entry.id.clone());
        }
        if resolved.user_disposition != UserDisposition::Ignored {
            increment_summary_class(&mut summary, resolved.ownership_class);
        }
    }

    for rel in &skipped_offline_links {
        let exact_key = exact_rel_key(rel);
        if let Some(entry) = entry_by_exact.get(&exact_key).copied() {
            seen_entry_ids.insert(entry.id.clone());
        }
    }

    if scan_complete {
        for existing_entry in &existing_entries {
            if !seen_entry_ids.contains(&existing_entry.id)
                && existing_entry.user_disposition == UserDisposition::Inbox
            {
                summary.pruned_entries += 1;
            }
        }
    }

    if matches!(target.kind, TargetKind::GlobalAgent | TargetKind::SharedDir)
        && store
            .get_deployment_target(&target.id)
            .map_err(AppError::db)?
            .is_some()
    {
        let reconcile_report =
            reconcile_global_deployment_pointers_internal(store, Some(&target.id), true)?;
        if !reconcile_report.skipped_targets.is_empty()
            || !reconcile_report.unverified_warnings.is_empty()
        {
            summary.complete = false;
        }
    }

    Ok(summary)
}

/// Side-effect-free `--dry-run` scan preview of all enabled targets plus any
/// newly preview-discovered targets (`CODEX-W2-24`).
pub fn scan_all_deployment_targets_preview_internal(
    store: &SkillStore,
    include_hidden: bool,
    extra_targets: &[DeploymentTargetRecord],
) -> Result<Vec<TargetScanSummaryDto>, AppError> {
    hermes_profiles::with_wsl_probe_pass(|| {
        let mut targets = list_deployment_targets_internal(store, None, include_hidden)?;
        let mut known_ids: HashSet<String> = targets.iter().map(|t| t.id.clone()).collect();
        for extra in extra_targets {
            if (include_hidden || !extra.hidden) && known_ids.insert(extra.id.clone()) {
                targets.push(extra.clone());
            }
        }
        let mut results = Vec::with_capacity(targets.len());
        for target in targets {
            if !target.enabled {
                continue;
            }
            results.push(scan_deployment_target_preview_internal(store, &target)?);
        }
        Ok(results)
    })
}

/// Strictly read-only scan of one registered `deployment_target` (`Owner Decision #2`).
///
/// Never modifies files, directories, or symlinks on disk. Respects the WSL
/// non-wake rule, fences stale cross-process observations via SQLite's durable
/// per-target mutation epoch (`AGY-W2-6`, `CODEX-W2-11`), preserves disabled
/// deployments (`AGY-W2-6`) and incomplete walks (`CODEX-W2-12`), handles
/// Windows case-only renames in place (`CODEX-W2-13`), and auto-heals equal
/// legacy copy baselines (`CODEX-W2-27`).
pub fn scan_deployment_target_internal(
    store: &SkillStore,
    target_id: &str,
) -> Result<TargetScanSummaryDto, AppError> {
    hermes_profiles::with_wsl_probe_pass(|| {
        let lock = target_scan_lock(target_id);
        let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        scan_deployment_target_unlocked(store, target_id, 2)
    })
}

fn scan_deployment_target_unlocked(
    store: &SkillStore,
    target_id: &str,
    max_attempts: usize,
) -> Result<TargetScanSummaryDto, AppError> {
    let attempts = max_attempts.max(1);
    for attempt in 0..attempts {
        // Atomically snapshot `(target, pre_walk_epoch)` (and global tool settings
        // when expanding a `global://<tool>` placeholder) from ONE consistent
        // SQLite read transaction so a concurrent target relocation or adapter
        // override change cannot split the reads (`CODEX-W2-11`, `R2-08`, `R2-09`).
        let (target, pre_walk_epoch, effective_skills_dir) = {
            let (base_target, base_epoch) = store
                .get_deployment_target_with_epoch(target_id)
                .map_err(AppError::db)?
                .ok_or_else(|| {
                    AppError::not_found(format!("Deployment target not found: {target_id}"))
                })?;
            if base_target.kind == TargetKind::GlobalAgent
                && base_target.instance_key.is_none()
                && base_target.skills_dir.trim().starts_with("global://")
            {
                let snapshot = store
                    .snapshot_deployment_targets_with_epochs(target_id)
                    .map_err(AppError::db)?;
                let (t, epoch) = snapshot.primary.ok_or_else(|| {
                    AppError::not_found(format!("Deployment target not found: {target_id}"))
                })?;
                let eff = skill_identity::effective_target_skills_dir_from_settings(
                    &snapshot.tool_settings,
                    &t,
                );
                (t, epoch, eff)
            } else {
                let eff = base_target.skills_dir.clone();
                (base_target, base_epoch, eff)
            }
        };

        if let Err(skip_reason) = check_scan_root_non_waking(&effective_skills_dir) {
            let _ = store.set_target_scan_incomplete(&target.id, true);
            return Ok(empty_offline_summary(&target, skip_reason));
        }

        let skills_root = Path::new(&effective_skills_dir);
        #[cfg(test)]
        invoke_after_root_check_hook(skills_root);

        let recursive = target.recursive_scan || target.agent_key == "hermes";
        let walk = walk_target_root_readonly(skills_root, recursive);

        let all_managed = store.get_all_skills().map_err(AppError::db)?;
        let mut index = LibraryIndex::new(&all_managed);
        let case_insensitive =
            target_registry::dir_uses_case_insensitive_fs(&effective_skills_dir);

        // Pre-classify each observed skill off the SQLite write lock so disk hashing
        // never holds the DB mutex.
        let PreclassifiedWalk {
            skills: preclassified,
            dangling,
            redirected_links,
            skipped_offline_links,
            scan_complete,
        } = preclassify_walk(walk, skills_root, &mut index);

        #[cfg(test)]
        invoke_after_scan_walk_hook(&target.id);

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
            broken_link_count: 0,
            pruned_entries: 0,
        };

        enum ScanTxOutcome {
            StaleEpoch,
            TargetDeleted,
            Committed(Vec<String>),
        }

        let tx_outcome = store
            .in_write_transaction(|conn| {
                // Durable cross-process fencing (`AGY-W2-6`, `CODEX-W2-11`, `R2-08`, `R2-09`):
                // reject stale disk observations if another process/scan mutated
                // this target, relocated its root, or changed its global adapter config.
                let current_epoch =
                    target_registry::read_target_mutation_epoch_in_conn(conn, &target.id)?;
                let live_target = target_registry::get_deployment_target_in_conn(conn, &target.id)?;
                let Some(live_target) = live_target else {
                    return Ok(ScanTxOutcome::TargetDeleted);
                };
                let live_tool_settings =
                    tool_adapters::GlobalToolSettingsSnapshot::read_in_conn(conn)?;
                let live_effective_dir = skill_identity::effective_target_skills_dir_from_settings(
                    &live_tool_settings,
                    &live_target,
                );
                if current_epoch != pre_walk_epoch
                    || live_target.skills_dir != target.skills_dir
                    || live_effective_dir != effective_skills_dir
                    || live_target.disabled_dir != target.disabled_dir
                    || live_target.recursive_scan != target.recursive_scan
                {
                    return Ok(ScanTxOutcome::StaleEpoch);
                }

                let existing_deployments =
                    target_registry::list_deployments_for_target_in_conn(conn, &target.id)?;
                let existing_entries =
                    target_registry::list_target_entries_in_conn(conn, Some(&target.id))?;
                let explicit_dispositions =
                    target_registry::read_explicit_entry_dispositions_in_conn(conn)?;

                // Exclude disabled deployments (`!dep.enabled`) from active
                // `skills_dir` matching so toggled-off skills in `skills-disabled`
                // are never marked `missing` (`AGY-W2-6`). Match exact paths first
                // and only carry over a vanished row's ID via folded equality when
                // the rename is unambiguous.
                let MatchedScanRecords {
                    dep_by_exact,
                    entry_by_exact,
                } = match_scan_records(
                    skills_root,
                    &preclassified,
                    &redirected_links,
                    &dangling,
                    &skipped_offline_links,
                    &existing_deployments,
                    &existing_entries,
                    case_insensitive,
                );

                let mut seen_deployment_ids: HashSet<String> = HashSet::new();
                let mut seen_entry_ids: HashSet<String> = HashSet::new();
                let mut auto_heal_dep_ids: Vec<String> = Vec::new();

                for item in &preclassified {
                    let obs = &item.obs;
                    let exact_key = exact_rel_key(&obs.relative_path);
                    let existing_entry = entry_by_exact.get(&exact_key).copied();

                    // 1. Preserve existing enabled tracked deployments (`CODEX-12`).
                    if let Some(existing_dep) = dep_by_exact.get(&exact_key).copied() {
                        seen_deployment_ids.insert(existing_dep.id.clone());
                        summary.tracked_deployments += 1;

                        let (status, last_error, mode) = if obs.is_link {
                            if index.symlink_matches_skill(
                                Path::new(&obs.found_path),
                                &existing_dep.skill_id,
                            ) {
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
                                    "Symlink deployment was replaced by a real directory"
                                        .to_string(),
                                ),
                                existing_dep.mode.clone(),
                            )
                        } else {
                            if deployment_needs_base_heal(existing_dep) {
                                auto_heal_dep_ids.push(existing_dep.id.clone());
                            }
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
                        target_registry::upsert_deployment_observation_with_scoped_legacy_sync_in_conn(
                            conn, &updated, false,
                        )?;

                        if let Some(shadow) = existing_entry {
                            if matches!(
                                shadow.user_disposition,
                                UserDisposition::ExternalOwned | UserDisposition::Ignored
                            ) {
                                seen_entry_ids.insert(shadow.id.clone());
                            } else {
                                target_registry::delete_target_entry_in_conn(conn, &shadow.id)?;
                            }
                        }
                        continue;
                    }

                    // 2. Untracked symlink pointing into central library -> reconcile deployment
                    //    unless explicitly protected (`ExternalOwned` / `Ignored`, `CODEX-11`).
                    if obs.is_link {
                        if let Some(skill_id) = item.central_link_skill_id.as_deref() {
                            if let Some(existing) = existing_entry.filter(|e| {
                                matches!(
                                    e.user_disposition,
                                    UserDisposition::ExternalOwned | UserDisposition::Ignored
                                )
                            }) {
                                seen_entry_ids.insert(existing.id.clone());
                                let observation = TargetEntryRecord {
                                    id: existing.id.clone(),
                                    target_id: target.id.clone(),
                                    relative_path: obs.relative_path.clone(),
                                    found_path: obs.found_path.clone(),
                                    frontmatter_name: obs
                                        .frontmatter_name
                                        .clone()
                                        .or_else(|| existing.frontmatter_name.clone()),
                                    fingerprint: obs
                                        .eol_hash
                                        .clone()
                                        .or_else(|| obs.raw_hash.clone()),
                                    ownership_class: existing.ownership_class,
                                    matched_skill_id: existing.matched_skill_id.clone(),
                                    user_disposition: existing.user_disposition,
                                    owner_hint: existing.owner_hint.clone(),
                                    link_target: existing.link_target.clone(),
                                    first_seen_at: existing.first_seen_at,
                                    last_seen_at: now,
                                };
                                target_registry::upsert_target_entry_observation_in_conn(
                                    conn,
                                    &observation,
                                )?;
                                continue;
                            }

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
                            let saved =
                                target_registry::upsert_deployment_observation_with_scoped_legacy_sync_in_conn(
                                    conn, &dep, false,
                                )?;
                            seen_deployment_ids.insert(saved.id);
                            summary.reconciled_symlinks += 1;
                            summary.tracked_deployments += 1;
                            if let Some(shadow) = existing_entry {
                                target_registry::delete_target_entry_in_conn(conn, &shadow.id)?;
                            }
                            continue;
                        }
                    }

                    // 3. Unmanaged entry (external link or real directory) classified via
                    //    `core::ownership_classifier` + `LibraryIndex`, honoring persisted
                    //    operator dispositions and state transitions (`B-8`, `F4`, `CODEX-W8-W2-14`).
                    let resolved = resolve_rescan_entry_state(
                        existing_entry,
                        item.ownership_class,
                        item.matched_skill_id.clone(),
                        item.owner_hint.clone(),
                        item.link_target.clone(),
                        item.default_disposition,
                        item.deterministic_classification,
                        &explicit_dispositions,
                    );
                    if resolved.user_disposition != UserDisposition::Ignored {
                        increment_summary_class(&mut summary, resolved.ownership_class);
                    }

                    let entry = TargetEntryRecord {
                        id: existing_entry
                            .map(|e| e.id.clone())
                            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
                        target_id: target.id.clone(),
                        relative_path: obs.relative_path.clone(),
                        found_path: obs.found_path.clone(),
                        frontmatter_name: obs
                            .frontmatter_name
                            .clone()
                            .or_else(|| existing_entry.and_then(|e| e.frontmatter_name.clone())),
                        fingerprint: obs.eol_hash.clone().or_else(|| obs.raw_hash.clone()),
                        ownership_class: resolved.ownership_class,
                        matched_skill_id: resolved.matched_skill_id,
                        user_disposition: resolved.user_disposition,
                        owner_hint: resolved.owner_hint,
                        link_target: resolved.link_target,
                        first_seen_at: existing_entry.map(|e| e.first_seen_at).unwrap_or(now),
                        last_seen_at: now,
                    };
                    let saved_id = upsert_target_entry_scan_in_conn(
                        conn,
                        &entry,
                        resolved.force_write_class_and_disposition,
                    )?;
                    if entry.ownership_class != OwnershipClass::BrokenLink {
                        target_registry::prune_broken_link_identities_in_conn(
                            conn,
                            &[saved_id.clone()],
                        )?;
                    }
                    seen_entry_ids.insert(saved_id);
                }

                // 4. Mark redirected non-skill symlinks replacing tracked deployments as `foreign_replaced`.
                for redirected in &redirected_links {
                    let exact_key = exact_rel_key(&redirected.relative_path);
                    if let Some(existing_dep) = dep_by_exact.get(&exact_key).copied() {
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
                            target_registry::upsert_deployment_observation_with_scoped_legacy_sync_in_conn(
                                conn, &updated, false,
                            )?;
                        }
                    }
                }

                // 5. Dangling symlinks/junctions:
                //    - Tracked deployments -> mark `missing` (`CODEX-13`).
                //    - Unmanaged dangling links -> record as `OwnershipClass::BrokenLink`
                //      with `owner_hint = "broken_link"` and `link_target` (`B-8`, `F4`).
                for item in &dangling {
                    let exact_key = exact_rel_key(&item.relative_path);
                    if let Some(existing_dep) = dep_by_exact.get(&exact_key).copied() {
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
                            target_registry::upsert_deployment_observation_with_scoped_legacy_sync_in_conn(
                                conn, &updated, false,
                            )?;
                        }
                        if let Some(existing) = entry_by_exact.get(&exact_key).copied() {
                            seen_entry_ids.insert(existing.id.clone());
                        }
                        continue;
                    }

                    let Some(ref broken_identity) = item.broken_identity else {
                        // Physical identity could not be captured at scan time:
                        // fail closed rather than persisting an unverifiable
                        // cleanup candidate (`CODEX-W8-W2-2`).
                        if let Some(existing) = entry_by_exact.get(&exact_key).copied() {
                            seen_entry_ids.insert(existing.id.clone());
                            target_registry::prune_broken_link_identities_in_conn(
                                conn,
                                &[existing.id.clone()],
                            )?;
                        }
                        continue;
                    };

                    let existing_entry = entry_by_exact.get(&exact_key).copied();
                    let resolved = resolve_rescan_entry_state(
                        existing_entry,
                        OwnershipClass::BrokenLink,
                        None,
                        Some(OWNER_HINT_BROKEN_LINK.to_string()),
                        item.link_target.clone(),
                        UserDisposition::Inbox,
                        true,
                        &explicit_dispositions,
                    );
                    if resolved.user_disposition != UserDisposition::Ignored {
                        increment_summary_class(&mut summary, resolved.ownership_class);
                    }
                    let entry = TargetEntryRecord {
                        id: existing_entry
                            .map(|e| e.id.clone())
                            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
                        target_id: target.id.clone(),
                        relative_path: item.relative_path.clone(),
                        found_path: item.found_path.clone(),
                        frontmatter_name: existing_entry.and_then(|e| e.frontmatter_name.clone()),
                        fingerprint: None,
                        ownership_class: resolved.ownership_class,
                        matched_skill_id: None,
                        user_disposition: resolved.user_disposition,
                        owner_hint: resolved.owner_hint,
                        link_target: resolved.link_target,
                        first_seen_at: existing_entry.map(|e| e.first_seen_at).unwrap_or(now),
                        last_seen_at: now,
                    };
                    let saved_id = upsert_target_entry_scan_in_conn(
                        conn,
                        &entry,
                        resolved.force_write_class_and_disposition,
                    )?;
                    if entry.ownership_class == OwnershipClass::BrokenLink {
                        target_registry::upsert_broken_link_identity_in_conn(
                            conn,
                            &saved_id,
                            broken_identity,
                        )?;
                    } else {
                        target_registry::prune_broken_link_identities_in_conn(
                            conn,
                            &[saved_id.clone()],
                        )?;
                    }
                    seen_entry_ids.insert(saved_id);
                }

                // 6. Preserve entries/deployments whose link target is on a stopped WSL distro.
                for rel in &skipped_offline_links {
                    let exact_key = exact_rel_key(rel);
                    if let Some(dep) = dep_by_exact.get(&exact_key).copied() {
                        seen_deployment_ids.insert(dep.id.clone());
                    }
                    if let Some(entry) = entry_by_exact.get(&exact_key).copied() {
                        seen_entry_ids.insert(entry.id.clone());
                    }
                }

                // 7. Only reconcile vanished rows when the scan was 100% accessible & complete (`CODEX-12`, `CODEX-13`).
                if scan_complete {
                    for existing_dep in &existing_deployments {
                        if !existing_dep.enabled {
                            continue;
                        }
                        if !seen_deployment_ids.contains(&existing_dep.id) {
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
                            target_registry::upsert_deployment_observation_with_scoped_legacy_sync_in_conn(
                                conn, &updated, false,
                            )?;
                        }
                    }

                    for existing_entry in &existing_entries {
                        if seen_entry_ids.contains(&existing_entry.id) {
                            continue;
                        }
                        // Prune vanished Inbox rows; preserve explicit user dispositions (`ExternalOwned`/`Ignored`).
                        if existing_entry.user_disposition == UserDisposition::Inbox {
                            target_registry::delete_target_entry_in_conn(conn, &existing_entry.id)?;
                            summary.pruned_entries += 1;
                        }
                    }
                }

                target_registry::set_target_scan_incomplete_in_conn(
                    conn,
                    &target.id,
                    !scan_complete,
                )?;
                target_registry::bump_target_mutation_epoch_in_conn(conn, &target.id)?;
                Ok(ScanTxOutcome::Committed(auto_heal_dep_ids))
            })
            .map_err(AppError::db)?;

        match tx_outcome {
            ScanTxOutcome::TargetDeleted => {
                return Err(AppError::not_found(format!(
                    "Deployment target {target_id} was removed while scanning"
                )));
            }
            ScanTxOutcome::StaleEpoch => {
                if attempt + 1 < attempts {
                    continue;
                }
                let _ = store.set_target_scan_incomplete(&target.id, true);
                summary.complete = false;
                summary.skip_reason = Some("stale_scan_epoch".to_string());
                return Ok(summary);
            }
            ScanTxOutcome::Committed(auto_heal_dep_ids) => {
                let mut healed_target = target.clone();
                healed_target.skills_dir = effective_skills_dir;
                auto_heal_equal_legacy_copies(store, &healed_target, &auto_heal_dep_ids);
                if matches!(target.kind, TargetKind::GlobalAgent | TargetKind::SharedDir) {
                    #[cfg(test)]
                    invoke_before_post_scan_reconcile_hook(&target.id);
                    let reconcile_report = reconcile_global_deployment_pointers_internal(
                        store,
                        Some(&target.id),
                        false,
                    )?;
                    if !reconcile_report.skipped_targets.is_empty()
                        || !reconcile_report.unverified_warnings.is_empty()
                    {
                        summary.complete = false;
                        store
                            .set_target_scan_incomplete(&target.id, true)
                            .map_err(AppError::db)?;
                    }
                }
                return Ok(summary);
            }
        }
    }

    unreachable!("attempts >= 1 always returns inside loop")
}

pub fn scan_all_deployment_targets_internal(
    store: &SkillStore,
    include_hidden: bool,
) -> Result<Vec<TargetScanSummaryDto>, AppError> {
    hermes_profiles::with_wsl_probe_pass(|| {
        let targets = list_deployment_targets_internal(store, None, include_hidden)?;
        let mut results = Vec::with_capacity(targets.len());
        for target in targets {
            if !target.enabled {
                continue;
            }
            results.push(scan_deployment_target_internal(store, &target.id)?);
        }
        Ok(results)
    })
}

// ── Inbox listing & dispositions ──

fn is_default_inbox_class(class: OwnershipClass) -> bool {
    matches!(
        class,
        OwnershipClass::AgentAuthored
            | OwnershipClass::VendorBundledEdited
            | OwnershipClass::LibraryDiverged
            | OwnershipClass::BrokenLink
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
    hermes_profiles::with_wsl_probe_pass(|| {
        list_inbox_items_in_pass(store, target_id, include_bundled, include_ignored)
    })
}

fn list_inbox_items_in_pass(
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

    // Load `.curator_ledger.jsonl`, unsupported symlink reasons, and live
    // protection metadata at most once per target (strictly non-waking for WSL).
    let mut ledger_cache: HashMap<String, HashMap<String, ProvenanceHintDto>> = HashMap::new();
    let mut unsupported_link_cache: HashMap<String, Option<String>> = HashMap::new();
    let mut protection_guard_cache: HashMap<
        String,
        Option<Result<target_sync::TargetProtectionGuard, String>>,
    > = HashMap::new();
    let mut summaries: HashMap<String, InboxTargetSummaryDto> = HashMap::new();

    let mut items = Vec::new();
    let mut total_library_match = 0usize;
    let mut total_vendor_bundled = 0usize;
    let mut total_third_party = 0usize;
    let mut total_broken_links = 0usize;
    let mut total_ignored = 0usize;
    let mut total_external_owned = 0usize;
    let effective_home = target_registry::effective_home_dir();
    let central_skills_dir = central_repo::skills_dir();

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
                broken_link_count: 0,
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
                match entry.ownership_class {
                    OwnershipClass::VendorBundled => {
                        summary.vendor_bundled_count += 1;
                        total_vendor_bundled += 1;
                    }
                    OwnershipClass::ThirdParty => {
                        summary.third_party_count += 1;
                        total_third_party += 1;
                    }
                    _ => {}
                }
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
                OwnershipClass::BrokenLink => {
                    summary.broken_link_count += 1;
                    summary.inbox_count += 1;
                    total_broken_links += 1;
                }
                OwnershipClass::Archived | OwnershipClass::Stray => {}
            },
        }

        let disposition_visible = match entry.user_disposition {
            UserDisposition::Inbox => true,
            UserDisposition::ExternalOwned => {
                include_ignored
                    || (include_bundled && entry.ownership_class == OwnershipClass::VendorBundled)
            }
            UserDisposition::Ignored => include_ignored,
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

        let effective_root = skill_identity::effective_target_skills_dir(store, target);
        let provenance = if target.agent_key == "hermes" {
            let ledger = ledger_cache.entry(target.id.clone()).or_insert_with(|| {
                if check_scan_root_non_waking(&effective_root).is_ok() {
                    hermes_profiles::read_curator_ledger(Path::new(&effective_root))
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

        let hindsight_diverged = if entry.owner_hint.as_deref() == Some(OWNER_HINT_HINDSIGHT)
            && check_scan_root_non_waking(&effective_root).is_ok()
        {
            let mut ctx = OwnershipContext::new(Path::new(&effective_root))
                .with_central_skills_dir(&central_skills_dir);
            if let Some(ref home) = effective_home {
                ctx = ctx.with_effective_home(home);
            }
            ownership_classifier::classify_unmanaged_entry(
                &ctx,
                &UnmanagedEntryInput {
                    entry_path: Path::new(&entry.found_path),
                    relative_path: &entry.relative_path,
                    frontmatter_name: entry.frontmatter_name.as_deref(),
                },
            )
            .map(|dec| dec.diverged_from_canonical)
            .unwrap_or(false)
        } else {
            false
        };

        let mut target_for_eval = target.clone();
        target_for_eval.skills_dir = effective_root;
        let (can_link, cannot_link_reason, default_binding_mode) =
            evaluate_inbox_link_eligibility(
                store,
                &target_for_eval,
                &entry,
                &mut unsupported_link_cache,
                &mut protection_guard_cache,
            );
        let (can_remove_broken_link, broken_link_blocked_reason) =
            evaluate_inbox_broken_link_removal_eligibility(
                store,
                &target_for_eval,
                &entry,
                &mut protection_guard_cache,
            );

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
            owner_hint: entry.owner_hint,
            link_target: entry.link_target,
            hindsight_diverged,
            first_seen_at: entry.first_seen_at,
            last_seen_at: entry.last_seen_at,
            provenance,
            can_link,
            cannot_link_reason,
            default_binding_mode,
            can_remove_broken_link,
            broken_link_blocked_reason,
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
        broken_link_count: total_broken_links,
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

            if name.eq_ignore_ascii_case(".git") {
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
        TargetRootAccessibility::WslProbeTimedOut { distro, timeout } => {
            return Err(AppError::io(format!(
                "WSL status probe timed out after {}ms while checking distribution '{distro}'; refusing to adopt without confirming it is running",
                timeout.as_millis()
            )));
        }
        TargetRootAccessibility::WslProbeUnavailable { distro, detail } => {
            return Err(AppError::io(format!(
                "Could not verify whether WSL distribution '{distro}' is running ({detail}); refusing to adopt"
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

    // Reject symlink or Windows NTFS junction ancestors between `target_root`
    // and `rel_path` (`AGY-W2-9`).
    target_sync::ensure_no_symlink_ancestors(&target_root, &rel_path)
        .map_err(|err| AppError::invalid_input(format!("{err:#}")))?;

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

    // Require `expected_path` to canonicalize and strictly equal `canon_source` (`AGY-W2-9`).
    let canon_expected = dunce::canonicalize(&expected_path).map_err(|err| {
        AppError::invalid_input(format!(
            "Refusing to adopt {}: expected relative path '{}' cannot be resolved ({err})",
            source_path.display(),
            rel_path
        ))
    })?;
    if canon_expected != canon_source {
        return Err(AppError::invalid_input(format!(
            "Refusing to adopt {}: entry path no longer matches relative path '{}'",
            source_path.display(),
            rel_path
        )));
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

/// Compute authoritative `can_link`, `cannot_link_reason`, and
/// `default_binding_mode` for an inbox entry using the exact same live
/// protection, ownership, WSL, and Antigravity rules enforced by
/// `adopt_target_entry_internal` (`CODEX-W3-9`, `AGY-W3-8`).
///
/// Strictly non-waking: never touches disk on WSL UNC or inaccessible targets.
fn evaluate_inbox_link_eligibility(
    store: &SkillStore,
    target: &DeploymentTargetRecord,
    entry: &TargetEntryRecord,
    unsupported_cache: &mut HashMap<String, Option<String>>,
    guard_cache: &mut HashMap<String, Option<Result<target_sync::TargetProtectionGuard, String>>>,
) -> (bool, Option<String>, String) {
    // Purely lexical containment check against the target's CURRENT root BEFORE
    // touching disk or inspecting `entry.found_path` (`M5`). If a target root was
    // moved/re-registered without rescanning yet, existing rows still carry the
    // previous `found_path` and must be treated as stale pending rescan.
    let expected_rel = validate_relative_path(&entry.relative_path).ok();
    let lexically_in_current_root = expected_rel.as_deref().is_some_and(|rel| {
        target_registry::strip_lexical_prefix(&entry.found_path, &target.skills_dir).is_some_and(
            |stripped| {
                let case_insensitive =
                    target_registry::path_uses_case_insensitive_segments(&target.skills_dir);
                if case_insensitive {
                    stripped.eq_ignore_ascii_case(rel)
                } else {
                    stripped == rel
                }
            },
        )
    });
    if !lexically_in_current_root {
        return (
            false,
            Some("stale_entry_pending_rescan".to_string()),
            "copy".to_string(),
        );
    }

    match entry.ownership_class {
        OwnershipClass::VendorBundled => {
            return (
                false,
                Some(
                    "Cannot link a bundled skill (vendor_bundled): Hermes skills_sync.py \
                     can remove symlinked bundled backups. Adopt in copy mode instead."
                        .to_string(),
                ),
                "copy".to_string(),
            );
        }
        OwnershipClass::VendorBundledEdited => {
            return (
                false,
                Some(
                    "Cannot link a bundled skill (vendor_bundled_edited): Hermes skills_sync.py \
                     can remove symlinked bundled backups. Adopt in copy mode instead."
                        .to_string(),
                ),
                "copy".to_string(),
            );
        }
        OwnershipClass::ThirdParty => {
            return (
                false,
                Some(
                    "Cannot link a third-party or Hub-managed skill; adopt in copy mode instead."
                        .to_string(),
                ),
                "copy".to_string(),
            );
        }
        OwnershipClass::BrokenLink => {
            return (
                false,
                Some(
                    "Cannot link a broken/dangling symlink; remove or repair the broken link instead."
                        .to_string(),
                ),
                "copy".to_string(),
            );
        }
        _ => {}
    }

    let unsupported_reason = unsupported_cache
        .entry(target.id.clone())
        .or_insert_with(|| target_sync::unsupported_symlink_target_reason(store, target))
        .clone();
    if let Some(reason) = unsupported_reason {
        return (false, Some(reason), "copy".to_string());
    }

    // Non-waking lexical WSL guard on both current root and entry path BEFORE
    // constructing `TargetProtectionGuard` or reading frontmatter on disk (`M5`).
    if hermes_profiles::ensure_wsl_path_running(&target.skills_dir).is_err()
        || hermes_profiles::ensure_wsl_path_running(&entry.found_path).is_err()
    {
        return (false, Some("wsl_offline".to_string()), "copy".to_string());
    }

    // Check live `.bundled_manifest` / `.hub/lock.json` on accessible local targets.
    let guard_entry = guard_cache.entry(target.id.clone()).or_insert_with(|| {
        if skill_identity::is_offline_or_stopped_wsl_path(&target.skills_dir).is_none()
            && hermes_profiles::check_target_root_accessibility(&target.skills_dir)
                == TargetRootAccessibility::Accessible
        {
            Some(
                target_sync::TargetProtectionGuard::load(Path::new(&target.skills_dir))
                    .map_err(|err| format!("{err:#}")),
            )
        } else {
            None
        }
    });
    match guard_entry {
        Some(Ok(guard)) => {
            if let Some(reason) = guard.protected_reason(
                &entry.relative_path,
                Path::new(&entry.found_path),
                entry.frontmatter_name.as_deref(),
            ) {
                return (
                    false,
                    Some(format!(
                        "Cannot link protected skill ({reason}); adopt in copy mode instead."
                    )),
                    "copy".to_string(),
                );
            }
        }
        Some(Err(err)) => {
            return (false, Some(err.clone()), "copy".to_string());
        }
        None => {}
    }

    let default_mode = if target.sync_mode_override.as_deref() == Some("copy") {
        "copy"
    } else {
        "symlink"
    };
    (true, None, default_mode.to_string())
}

/// Shared read-only, non-waking eligibility check mirroring
/// [`validate_broken_link_removal_plan`] across Sync Inbox (`list_inbox_items`)
/// and Health (`DeploymentIntegrityReport`) (`CODEX-W8-W3-19`).
pub(crate) fn evaluate_broken_link_removal_eligibility_readonly(
    store: &SkillStore,
    target_id: &str,
    effective_root: &str,
    entry: &TargetEntryRecord,
    protection_guard: Option<Result<&target_sync::TargetProtectionGuard, &str>>,
) -> (bool, Option<String>) {
    if entry.ownership_class != OwnershipClass::BrokenLink {
        return (false, None);
    }

    let root_trimmed = effective_root.trim();
    if root_trimmed.is_empty() {
        return (
            false,
            Some("Target root is empty; rescan target when configured".to_string()),
        );
    }

    let recorded_found = entry.found_path.trim();
    if recorded_found.is_empty() {
        return (
            false,
            Some("Entry has no recorded placement path; rescan target to refresh".to_string()),
        );
    }

    if hermes_profiles::ensure_wsl_path_running(root_trimmed).is_err()
        || hermes_profiles::ensure_wsl_path_running(recorded_found).is_err()
        || skill_identity::is_offline_or_stopped_wsl_path(root_trimmed).is_some()
        || skill_identity::is_offline_or_stopped_wsl_path(recorded_found).is_some()
    {
        return (
            false,
            Some("Target is offline or its WSL distribution is stopped".to_string()),
        );
    }

    let Ok(rel_path) = validate_relative_path(&entry.relative_path) else {
        return (
            false,
            Some("Entry relative path is invalid; rescan target first".to_string()),
        );
    };

    let root_path = Path::new(root_trimmed);
    match skill_identity::resolve_path_non_waking(root_path, true, false) {
        NonWakingPathStatus::Resolved { is_dir: true, .. } => {}
        NonWakingPathStatus::UnavailableOffline { .. } => {
            return (
                false,
                Some("Target is offline or its WSL distribution is stopped".to_string()),
            );
        }
        _ => {
            return (
                false,
                Some("Target root is currently inaccessible; rescan when available".to_string()),
            );
        }
    }

    let entry_path = match target_sync::safety::validated_target_path_under_root(
        target_id,
        "skills_dir",
        root_trimmed,
        &rel_path,
        recorded_found,
    ) {
        Ok(path) => path,
        Err(_) => {
            return (
                false,
                Some(
                    "Entry path is outside the current target root; rescan target first"
                        .to_string(),
                ),
            );
        }
    };

    if deployment_diagnostics::ensure_deploy_destination_outside_central_library(
        &entry_path,
        root_path,
        None,
    )
    .is_err()
        || deployment_diagnostics::ensure_removal_preserves_central_library(&entry_path, None)
            .is_err()
    {
        return (
            false,
            Some("Entry overlaps central library storage; cannot remove automatically".to_string()),
        );
    }

    match protection_guard {
        Some(Ok(guard)) => {
            if let Some(reason) =
                guard.protected_reason(&rel_path, &entry_path, entry.frontmatter_name.as_deref())
            {
                return (
                    false,
                    Some(format!(
                        "Protected entry ({reason}); cannot remove automatically"
                    )),
                );
            }
        }
        Some(Err(err)) => {
            return (
                false,
                Some(format!(
                    "Target protection metadata could not be verified ({err})"
                )),
            );
        }
        None => {
            return (
                false,
                Some("Target root is currently inaccessible; rescan when available".to_string()),
            );
        }
    }

    match skill_identity::list_all_deployments_from_store(store) {
        Ok(all_deployments) => {
            let case_insensitive = target_registry::dir_uses_case_insensitive_fs(root_trimmed);
            for dep in &all_deployments {
                let same_physical = skill_identity::same_physical_entry_non_waking(
                    Path::new(&dep.target_path),
                    &entry_path,
                );
                let same_slot_on_target = dep.target_id == target_id
                    && target_registry::same_target_relative_path(
                        Some(root_path),
                        &dep.relative_path,
                        &rel_path,
                        case_insensitive,
                    );
                if same_physical || same_slot_on_target {
                    return (
                        false,
                        Some(
                            "Slot is owned by a managed deployment; use deployment Re-link, Forget, or Undeploy instead"
                                .to_string(),
                        ),
                    );
                }
            }
        }
        Err(_) => {
            return (
                false,
                Some("Could not verify deployment ownership; refresh and retry".to_string()),
            );
        }
    }

    // Live slot witness: must still exist on disk as a symlink or junction.
    let (leaf_resolved, live_entry_kind) =
        match skill_identity::resolve_path_non_waking(&entry_path, false, true) {
            NonWakingPathStatus::Resolved {
                resolved_path,
                entry_kind,
                ..
            } if is_link_kind(entry_kind) => (resolved_path, entry_kind),
            NonWakingPathStatus::UnavailableOffline { .. } => {
                return (
                    false,
                    Some("Target is offline or its WSL distribution is stopped".to_string()),
                );
            }
            _ => {
                return (
                    false,
                    Some(
                        "Entry changed on disk since last scan; rescan target to refresh"
                            .to_string(),
                    ),
                );
            }
        };

    let Some(parent_dir) = leaf_resolved.parent() else {
        return (
            false,
            Some("Entry changed on disk since last scan; rescan target to refresh".to_string()),
        );
    };
    let recorded_path = Path::new(recorded_found);
    let recorded_parent_matches = recorded_path
        .parent()
        .is_some_and(|rec_parent| {
            skill_identity::same_physical_dir_root_non_waking(rec_parent, parent_dir)
        });
    let recorded_leaf_matches =
        skill_identity::same_physical_entry_non_waking(recorded_path, &entry_path);
    if !recorded_parent_matches || !recorded_leaf_matches {
        return (
            false,
            Some(
                "Entry placement changed since last scan; rescan target to refresh".to_string(),
            ),
        );
    }

    // Live destination witness + paired no-follow leaf observation (`CODEX-SMA9M-1`):
    // link must STILL be dangling non-waking and keep the same leaf across resolution.
    let leaf_obs_before = skill_identity::broken_link_leaf_observation_no_follow(&leaf_resolved);
    let (live_leaf_obs, live_link_target) =
        match skill_identity::resolve_path_non_waking(&leaf_resolved, true, false) {
            NonWakingPathStatus::Broken {
                first_leaf_link_target,
            } => {
                let fallback_target = if first_leaf_link_target.is_none()
                    && leaf_obs_before
                        .as_ref()
                        .and_then(|o| o.raw_link_target.as_ref())
                        .is_none()
                {
                    std::fs::read_link(&leaf_resolved).ok()
                } else {
                    None
                };
                let leaf_obs_after =
                    skill_identity::broken_link_leaf_observation_no_follow(&leaf_resolved);
                let Some(paired) = pair_broken_link_leaf_and_target(
                    leaf_obs_before,
                    leaf_obs_after,
                    first_leaf_link_target
                        .as_deref()
                        .or(fallback_target.as_deref()),
                ) else {
                    return (
                        false,
                        Some(
                            "Could not verify physical link identity on disk; rescan target before removing"
                                .to_string(),
                        ),
                    );
                };
                paired
            }
            NonWakingPathStatus::UnavailableOffline { .. } => {
                return (
                    false,
                    Some(
                        "Link destination is on an offline target or stopped WSL distribution"
                            .to_string(),
                    ),
                );
            }
            _ => {
                return (
                    false,
                    Some(
                        "Entry changed on disk since last scan; rescan target to refresh"
                            .to_string(),
                    ),
                );
            }
        };

    // Recorded link_target must agree with live read_link destination.
    let recorded_link_display = entry
        .link_target
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| ownership_classifier::clean_link_target_display(Path::new(s)));
    if recorded_link_display.as_deref() != Some(live_link_target.as_str()) {
        return (
            false,
            Some(
                "Link destination changed since last scan; rescan target before removing"
                    .to_string(),
            ),
        );
    }

    // Scan-time physical identity must match live parent/leaf/kind/target.
    let stored_identity = match store.get_broken_link_identity(&entry.id) {
        Ok(Some(id)) => id,
        Ok(None) => {
            return (
                false,
                Some(
                    "Entry is missing scan-time physical link identity; rescan target before removing"
                        .to_string(),
                ),
            );
        }
        Err(_) => {
            return (
                false,
                Some(
                    "Could not verify scan-time physical link identity; rescan target before removing"
                        .to_string(),
                ),
            );
        }
    };

    let Some(live_parent_id) = skill_identity::physical_entry_id_no_follow(parent_dir) else {
        return (
            false,
            Some(
                "Could not verify physical link identity on disk; rescan target before removing"
                    .to_string(),
            ),
        );
    };

    let live_parent_id_str = skill_identity::format_physical_entry_id(live_parent_id);
    let live_leaf_id_str = skill_identity::format_physical_entry_id(live_leaf_obs.physical_id);
    let live_kind_str = broken_link_kind_str(live_entry_kind);
    if live_parent_id_str != stored_identity.parent_physical_id
        || live_leaf_id_str != stored_identity.leaf_physical_id
        || !stored_identity
            .matches_leaf_timestamp_fingerprint(Some(live_leaf_obs.leaf_fingerprint.as_str()))
        || live_kind_str != stored_identity.entry_kind
        || entry.found_path != stored_identity.found_path
        || live_link_target != stored_identity.link_target
        || entry.link_target.as_deref() != Some(stored_identity.link_target.as_str())
    {
        return (
            false,
            Some(
                "Link destination changed since last scan; rescan target before removing"
                    .to_string(),
            ),
        );
    }

    (true, None)
}

/// Authoritative non-waking eligibility check for `remove_broken_link_entry`
/// surfaced on `InboxItemDto` (`CODEX-W8-W3-19`).
fn evaluate_inbox_broken_link_removal_eligibility(
    store: &SkillStore,
    target: &DeploymentTargetRecord,
    entry: &TargetEntryRecord,
    guard_cache: &mut HashMap<String, Option<Result<target_sync::TargetProtectionGuard, String>>>,
) -> (bool, Option<String>) {
    if entry.ownership_class != OwnershipClass::BrokenLink {
        return (false, None);
    }

    let guard_entry = guard_cache.entry(target.id.clone()).or_insert_with(|| {
        if skill_identity::is_offline_or_stopped_wsl_path(&target.skills_dir).is_none()
            && hermes_profiles::check_target_root_accessibility(&target.skills_dir)
                == TargetRootAccessibility::Accessible
        {
            Some(
                target_sync::TargetProtectionGuard::load(Path::new(&target.skills_dir))
                    .map_err(|err| format!("{err:#}")),
            )
        } else {
            None
        }
    });
    let guard_ref = match guard_entry.as_ref() {
        Some(Ok(g)) => Some(Ok(g)),
        Some(Err(e)) => Some(Err(e.as_str())),
        None => None,
    };

    evaluate_broken_link_removal_eligibility_readonly(
        store,
        &target.id,
        &target.skills_dir,
        entry,
        guard_ref,
    )
}

/// Evaluate live ownership, disposition, and binding-mode policy using live
/// `.bundled_manifest` / `.hub/lock.json` metadata (`AGY-W2-5`, `CODEX-W2-10`).
///
/// Called identically in `--dry-run` preview and under `TargetMutationLock`
/// after reloading the current `target_entries` row from SQLite.
fn evaluate_live_adopt_policy(
    store: &SkillStore,
    target: &DeploymentTargetRecord,
    entry: &TargetEntryRecord,
    rel_path: &str,
    source_path: &Path,
    skill_name: &str,
    prefer_link: Option<bool>,
) -> Result<(OwnershipClass, &'static str), AppError> {
    if matches!(
        entry.user_disposition,
        UserDisposition::ExternalOwned | UserDisposition::Ignored
    ) {
        return Err(AppError::invalid_input(format!(
            "Refusing to adopt '{}': entry is marked '{}' and cannot be adopted",
            entry.relative_path,
            entry.user_disposition.as_str()
        )));
    }

    let skills_root = Path::new(&target.skills_dir);
    let guard = target_sync::TargetProtectionGuard::load(skills_root)
        .map_err(|err| AppError::io(format!("{err:#}")))?;
    let protected_reason = guard.protected_reason(rel_path, source_path, Some(skill_name));

    // Derive live effective ownership class from on-disk manifests so metadata
    // added after the last scan is enforced immediately.
    let live_class = if let Some(reason) = protected_reason {
        if reason.contains(".bundled_manifest") {
            let manifest = BundledManifest::load(skills_root);
            let parsed_fm = skill_metadata::parse_skill_md(source_path).name;
            let leaf = entry_leaf_name(rel_path);
            let untouched = manifest
                .lookup(parsed_fm.as_deref(), leaf)
                .or_else(|| manifest.lookup(Some(skill_name), leaf))
                .and_then(|hash| hash)
                .is_some_and(|hash| hermes_profiles::hermes_matches_origin_hash(source_path, hash));
            if untouched {
                OwnershipClass::VendorBundled
            } else {
                OwnershipClass::VendorBundledEdited
            }
        } else {
            OwnershipClass::ThirdParty
        }
    } else {
        entry.ownership_class
    };

    let is_bundled_stored_or_live = matches!(
        entry.ownership_class,
        OwnershipClass::VendorBundled | OwnershipClass::VendorBundledEdited
    ) || matches!(
        live_class,
        OwnershipClass::VendorBundled | OwnershipClass::VendorBundledEdited
    );

    if is_bundled_stored_or_live {
        if prefer_link == Some(true) {
            let kind_label = if entry.ownership_class == OwnershipClass::VendorBundledEdited
                || live_class == OwnershipClass::VendorBundledEdited
            {
                "vendor_bundled_edited"
            } else {
                "vendor_bundled"
            };
            return Err(AppError::invalid_input(format!(
                "Cannot link a bundled skill ({kind_label}): Hermes skills_sync.py \
                 can remove symlinked bundled backups. Adopt in copy mode instead."
            )));
        }
        return Ok((live_class, "copy"));
    }

    if let Some(reason) = protected_reason {
        if prefer_link == Some(true) {
            return Err(AppError::invalid_input(format!(
                "Cannot link protected skill ({reason}); adopt in copy mode instead."
            )));
        }
        return Ok((live_class, "copy"));
    }

    if let Some(reason) = target_sync::unsupported_symlink_target_reason(store, target) {
        if prefer_link == Some(true) {
            return Err(AppError::invalid_input(format!(
                "Cannot symlink: {reason}; adopt in copy mode instead."
            )));
        }
        return Ok((live_class, "copy"));
    }

    let default_link = target.sync_mode_override.as_deref() != Some("copy");
    let use_link = prefer_link.unwrap_or(default_link);
    Ok((live_class, if use_link { "symlink" } else { "copy" }))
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

/// Copy a validated skill directory faithfully into an owner-only staging
/// directory, refusing `.git` (case-insensitive), symlinks, Windows junctions,
/// or special files that appear mid-walk, and preserving Unix permissions so
/// `FullInventory` matches identically (`AGY-W2-9`, `CODEX-W2-21`).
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
        if name_str.eq_ignore_ascii_case(".git") {
            return Err(AppError::invalid_input(
                "Source skill directory gained a .git entry while staging",
            ));
        }

        let src_path = entry.path();
        let meta = std::fs::symlink_metadata(&src_path).map_err(AppError::io)?;
        let ft = meta.file_type();
        let kind = sync_engine::entry_kind(&src_path).map_err(AppError::io)?;
        if ft.is_symlink() || is_link_kind(kind) {
            return Err(AppError::invalid_input(format!(
                "Refusing to copy symlink or junction '{}' during adopt staging",
                src_path.display()
            )));
        }

        let dst_path = dst.join(&name);
        if ft.is_dir() {
            std::fs::create_dir_all(&dst_path).map_err(AppError::io)?;
            copy_dir_preserving_exec(&src_path, &dst_path)?;
            #[cfg(unix)]
            {
                std::fs::set_permissions(&dst_path, meta.permissions()).map_err(AppError::io)?;
            }
        } else if ft.is_file() {
            std::fs::copy(&src_path, &dst_path).map_err(AppError::io)?;
            #[cfg(unix)]
            {
                std::fs::set_permissions(&dst_path, meta.permissions()).map_err(AppError::io)?;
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
/// Uses `TargetMutationLock` (`RepoLock` -> per-target lock), single-capture
/// `FullInventory` verification (`.gitignore` + modes + junctions), deferred
/// set-aside symlink replacement (`CommittedSymlinkSwap`), and a single atomic
/// SQLite commit (`commit_adopted_deployment_atomic`) so rollback always
/// restores `source_path` BEFORE removing `central_path` (`AGY-W2-1`,
/// `CODEX-W2-1`, `CODEX-W2-21`, `AGY-W2-5`, `CODEX-W2-10`, `AGY-W2-9`).
///
/// When `dry_run == true`, performs every live safety, containment, ownership,
/// collision, and mode check without writing anything to disk or SQLite.
pub fn adopt_target_entry_internal(
    store: &SkillStore,
    entry_id: &str,
    name_override: Option<String>,
    prefer_link: Option<bool>,
    dry_run: bool,
) -> Result<AdoptResultDto, AppError> {
    hermes_profiles::with_wsl_probe_pass(|| {
        adopt_target_entry_internal_in_pass(store, entry_id, name_override, prefer_link, dry_run)
    })
}

fn adopt_target_entry_internal_in_pass(
    store: &SkillStore,
    entry_id: &str,
    name_override: Option<String>,
    prefer_link: Option<bool>,
    dry_run: bool,
) -> Result<AdoptResultDto, AppError> {
    let initial_entry = store
        .get_target_entry(entry_id)
        .map_err(AppError::db)?
        .ok_or_else(|| AppError::not_found(format!("Inbox entry not found: {entry_id}")))?;
    let initial_target = store
        .get_deployment_target(&initial_entry.target_id)
        .map_err(AppError::db)?
        .ok_or_else(|| {
            AppError::not_found(format!(
                "Deployment target not found: {}",
                initial_entry.target_id
            ))
        })?;

    if dry_run {
        let (source_path, rel_path) = validate_adopt_source(&initial_target, &initial_entry)?;
        let source_obs = target_sync::ObservedSkillDir::capture(&source_path, None)
            .map_err(AppError::io)?;
        source_obs
            .ensure_no_protected("adopt", &source_path)
            .map_err(|err| AppError::invalid_input(format!("{err:#}")))?;

        let slug = resolve_adopt_slug(&rel_path, name_override.as_deref())?;
        let central_path = central_repo::skills_dir().join(&slug);
        check_central_slug_collision(store, &slug, &central_path)?;

        let meta = skill_metadata::parse_skill_md(&source_path);
        let skill_name = meta
            .name
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| slug.clone());
        let (effective_class, desired_binding_mode) = evaluate_live_adopt_policy(
            store,
            &initial_target,
            &initial_entry,
            &rel_path,
            &source_path,
            &skill_name,
            prefer_link,
        )?;

        return Ok(AdoptResultDto {
            skill_id: None,
            deployment_id: None,
            skill_slug: slug,
            skill_name,
            central_path: central_path.to_string_lossy().to_string(),
            target_id: initial_target.id,
            target_path: source_path.to_string_lossy().to_string(),
            relative_path: rel_path,
            binding_mode: desired_binding_mode.to_string(),
            ownership_class: effective_class,
            dry_run: true,
        });
    }

    // Acquire canonical `RepoLock` -> per-target lock for the full adopt transaction.
    let _lock = target_sync::TargetMutationLock::acquire(&initial_target.id, "adopt_target_entry")
        .map_err(AppError::io)?;

    // Reload fresh DB state under lock so concurrent deletion, disposition
    // changes, or target edits are observed before touching disk (`CODEX-W2-10`).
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

    let meta = skill_metadata::parse_skill_md(&source_path);
    let skill_name = meta
        .name
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| slug.clone());
    let (effective_class, desired_binding_mode) = evaluate_live_adopt_policy(
        store,
        &target,
        &entry,
        &rel_path,
        &source_path,
        &skill_name,
        prefer_link,
    )?;

    // Single strict observation covering all regular files, raw `.gitignore`
    // bytes, file types/junctions, and Unix modes (`CODEX-W2-21`).
    let source_obs =
        target_sync::ObservedSkillDir::capture(&source_path, None).map_err(AppError::io)?;
    source_obs
        .ensure_no_protected("adopt", &source_path)
        .map_err(|err| AppError::invalid_input(format!("{err:#}")))?;

    // Mute watcher before staging so neither library nor target writes echo back.
    file_watcher::mute_self_writes(&central_path);
    file_watcher::mute_self_writes(&source_path);

    if let Some(parent) = central_path.parent() {
        std::fs::create_dir_all(parent).map_err(AppError::io)?;
    }

    let staged = skill_placement::staged_sibling(&central_path);
    file_watcher::mute_self_writes(&staged);

    if let Err(err) = stage_copy_for_adopt(&source_path, &staged) {
        let _ = std::fs::remove_dir_all(&staged);
        return Err(err);
    }

    let staged_inv = match target_sync::FullInventory::capture(&staged) {
        Ok(inv) => inv,
        Err(err) => {
            let _ = std::fs::remove_dir_all(&staged);
            return Err(AppError::io(err));
        }
    };
    if staged_inv != source_obs.inventory {
        let _ = std::fs::remove_dir_all(&staged);
        return Err(AppError::io(
            "Source skill directory changed while staging; aborting adopt so no edits are lost",
        ));
    }

    let content_hash = match content_hash::hash_directory(&staged) {
        Ok(h) => h,
        Err(err) => {
            let _ = std::fs::remove_dir_all(&staged);
            return Err(AppError::io(err));
        }
    };

    if central_path.symlink_metadata().is_ok() {
        let _ = std::fs::remove_dir_all(&staged);
        return Err(AppError::invalid_input(format!(
            "Library skill '{slug}' appeared at {} while staging",
            central_path.display()
        )));
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755));
    }

    if let Err(err) = std::fs::rename(&staged, &central_path) {
        let _ = std::fs::remove_dir_all(&staged);
        return Err(AppError::io(err));
    }

    // Safe post-publication cleanup for `central_path` (`R2-01`):
    // Moves `central_path` to a sibling aside path FIRST, then verifies
    // `FullInventory::capture(&aside) == source_obs.inventory` BEFORE deleting.
    // Any edit written through the provisional link or directly to `central_path`
    // is parked durably under `cache_dir()/adopt-recovery/` and its exact path
    // is returned to the caller!
    let remove_or_park_published_central = || -> Option<String> {
        if central_path.symlink_metadata().is_err() {
            return None;
        }
        let aside = skill_placement::staged_sibling(&central_path);
        file_watcher::mute_self_writes(&aside);
        file_watcher::mute_self_writes(&central_path);
        if let Err(err) = sync_engine::rename_with_retry(&central_path, &aside) {
            return Some(format!(
                "could not move published library directory {} aside ({err}); preserved in place",
                central_path.display()
            ));
        }
        let unchanged = target_sync::FullInventory::capture(&aside)
            .ok()
            .is_some_and(|inv| inv == source_obs.inventory);
        if unchanged {
            if let Err(err) = std::fs::remove_dir_all(&aside) {
                log::warn!(
                    "adopt rollback: could not delete unmodified set-aside {}: {err}",
                    aside.display()
                );
            }
            None
        } else {
            let recovery_path =
                target_sync::park_recovery_dir(&slug, &aside, "adopt-recovery", "edits");
            Some(format!(
                "writes made during adoption rollback were preserved at {}",
                recovery_path.display()
            ))
        }
    };

    // Confirm central copy matches the exact pre-stage inventory.
    let central_inv_ok = target_sync::FullInventory::capture(&central_path)
        .ok()
        .is_some_and(|inv| inv == source_obs.inventory);
    if !central_inv_ok {
        let note = remove_or_park_published_central();
        let msg = match note {
            Some(n) => format!(
                "Central library copy did not match source inventory; aborting adopt ({n})"
            ),
            None => "Central library copy did not match source inventory; aborting adopt"
                .to_string(),
        };
        return Err(AppError::io(msg));
    }

    #[cfg(test)]
    invoke_after_adopt_stage_hook(&source_path, &central_path);

    let now = chrono::Utc::now().timestamp_millis();
    let skill_id = uuid::Uuid::new_v4().to_string();
    let deployment_id = uuid::Uuid::new_v4().to_string();

    // Perform binding preparation:
    // - For `symlink`: deferred set-aside swap retaining the real directory
    //   backup on disk until AFTER SQLite commits (`AGY-W2-1`, `CODEX-W2-1`, `R2-01`).
    // - For `copy`: build the deployment base tree strictly from the immutable
    //   `source_obs` verified before publication (NEVER from post-publish live
    //   `central_path`, `R2-11`), re-verify `source_path`, and pin it.
    let mut committed_swap: Option<target_sync::CommittedSymlinkSwap> = None;
    let actual_mode: &'static str;
    let deployed_tree_oid: Option<String>;

    if desired_binding_mode == "symlink" {
        let fallback = sync_engine::link_fallback_for_tool(&target.agent_key);
        let swap = match target_sync::swap_dir_with_symlink_deferred(
            &central_path,
            &source_path,
            &source_obs.inventory,
            fallback,
        ) {
            Ok(swap) => swap,
            Err(err) => {
                let note = remove_or_park_published_central();
                let msg = match note {
                    Some(n) => format!("{err:#} ({n})"),
                    None => format!("{err:#}"),
                };
                return Err(AppError::io(msg));
            }
        };
        actual_mode = swap.link_mode();
        deployed_tree_oid = None;
        committed_swap = Some(swap);

        #[cfg(test)]
        invoke_after_adopt_link_published_hook(&source_path, &central_path);
    } else {
        let source_still_unchanged = target_sync::FullInventory::capture(&source_path)
            .ok()
            .is_some_and(|inv| inv == source_obs.inventory);
        if !source_still_unchanged {
            let note = remove_or_park_published_central();
            let msg = match note {
                Some(n) => format!(
                    "Source skill directory changed while staging; aborting copy adopt so no edits are lost ({n})"
                ),
                None => "Source skill directory changed while staging; aborting copy adopt so no edits are lost"
                    .to_string(),
            };
            return Err(AppError::io(msg));
        }

        let tree_oid = match baseline::write_deployment_tree_from_entries(
            &source_obs.managed_tree_entries(),
        ) {
            Ok(oid) => oid,
            Err(err) => {
                let note = remove_or_park_published_central();
                let msg = match note {
                    Some(n) => format!("{err:#} ({n})"),
                    None => format!("{err:#}"),
                };
                return Err(AppError::io(msg));
            }
        };
        if let Err(err) = baseline::pin_deployment_tree(&deployment_id, &tree_oid) {
            let note = remove_or_park_published_central();
            let msg = match note {
                Some(n) => format!("{err:#} ({n})"),
                None => format!("{err:#}"),
            };
            return Err(AppError::io(msg));
        }
        actual_mode = "copy";
        deployed_tree_oid = Some(tree_oid);
    }

    let rollback_all =
        |swap: &mut Option<target_sync::CommittedSymlinkSwap>,
         pin_created: bool,
         checkpoint_created: bool|
         -> Option<String> {
            let mut notes = Vec::new();
            // 1. FIRST restore the real directory at `source_path` so it is
            //    unlinked from `central_path` before touching `central_path` (`R2-01`).
            let swap_err = swap.take().and_then(|s| s.rollback().err());
            if let Some(ref err) = swap_err {
                notes.push(format!("{err:#}"));
            }
            // 2. Remove pinned deployment ref if created.
            if pin_created {
                baseline::forget_deployment_tree(&deployment_id);
            }
            // 3. Remove Origin::Checkpoint ref if created.
            if checkpoint_created {
                let _ = baseline::forget_unlocked(&skill_id);
            }
            // 4. ONLY handle `central_path` if `source_path` was unlinked/restored:
            //    move `central_path` aside FIRST and delete ONLY if unchanged,
            //    parking any writes made through the provisional link in
            //    `cache_dir()/adopt-recovery/` (`R2-01`).
            if swap_err.is_none() {
                if let Some(recovery_note) = remove_or_park_published_central() {
                    notes.push(recovery_note);
                }
            }
            if notes.is_empty() {
                None
            } else {
                Some(notes.join("; "))
            }
        };

    let checkpoint_note = format!("adopted from {}", target.display_name);
    if let Err(err) =
        baseline::record_checkpoint_unlocked(&skill_id, &central_path, Some(&checkpoint_note))
    {
        let rb_note = rollback_all(&mut committed_swap, deployed_tree_oid.is_some(), false);
        let msg = match rb_note {
            Some(note) => format!("{err:#} (rollback warning: {note})"),
            None => format!("{err:#}"),
        };
        return Err(AppError::io(msg));
    }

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
        deployed_tree_oid: deployed_tree_oid.clone(),
    };

    // Commit `skills` + `deployments` + legacy `skill_targets` + `DELETE target_entries`
    // in ONE atomic SQLite transaction (`AGY-W2-1`, `CODEX-W2-1`).
    let saved_dep = match store.commit_adopted_deployment_atomic(
        Some(&record),
        &deployment,
        &entry.id,
        true,
    ) {
        Ok(saved) => saved,
        Err(err) => {
            let rb_note = rollback_all(&mut committed_swap, deployed_tree_oid.is_some(), true);
            let msg = match rb_note {
                Some(note) => format!("{err:#} (rollback warning: {note})"),
                None => format!("{err:#}"),
            };
            return Err(AppError::db(msg));
        }
    };

    // Only finalize (discard target backup) AFTER SQLite commit succeeded!
    if let Some(swap) = committed_swap.take() {
        swap.finalize();
    }

    if let Err(err) = sync_metadata::write_all_from_db_unlocked(store) {
        log::warn!(
            "Adopted skill {} committed to SQLite, but writing sync metadata failed: {err:#}",
            skill_id
        );
    }

    Ok(AdoptResultDto {
        skill_id: Some(skill_id),
        deployment_id: Some(saved_dep.id),
        skill_slug: slug,
        skill_name,
        central_path: central_path.to_string_lossy().to_string(),
        target_id: target.id,
        target_path: source_path.to_string_lossy().to_string(),
        relative_path: rel_path,
        binding_mode: actual_mode.to_string(),
        ownership_class: effective_class,
        dry_run: false,
    })
}

/// Bind an unmanaged `library_diverged` inbox entry to its matched central
/// library skill as a tracked `copy` deployment (`deployed_tree_oid = None` ->
/// `DivergedNoBase`) while atomically removing the inbox entry under
/// `TargetMutationLock` (`CODEX-W3-5`).
///
/// Callers can immediately follow up with `pull_from_target(id, force=true)` or
/// `push_to_target(id, force=true)` (which stamps `deployed_tree_oid`) to
/// reconcile the matched library skill and target directory.
pub fn bind_diverged_inbox_entry_as_copy_internal(
    store: &SkillStore,
    entry_id: &str,
) -> Result<target_sync::DeploymentSyncStatus, AppError> {
    hermes_profiles::with_wsl_probe_pass(|| {
        bind_diverged_inbox_entry_as_copy_internal_in_pass(store, entry_id)
    })
}

fn bind_diverged_inbox_entry_as_copy_internal_in_pass(
    store: &SkillStore,
    entry_id: &str,
) -> Result<target_sync::DeploymentSyncStatus, AppError> {
    let initial_entry = store
        .get_target_entry(entry_id)
        .map_err(AppError::db)?
        .ok_or_else(|| AppError::not_found(format!("Inbox entry not found: {entry_id}")))?;
    let initial_target = store
        .get_deployment_target(&initial_entry.target_id)
        .map_err(AppError::db)?
        .ok_or_else(|| {
            AppError::not_found(format!(
                "Deployment target not found: {}",
                initial_entry.target_id
            ))
        })?;

    // Non-waking lexical WSL pre-check BEFORE acquiring locks or touching disk.
    hermes_profiles::ensure_wsl_path_running(&initial_target.skills_dir)
        .map_err(|err| AppError::io(format!("{err:#}")))?;
    hermes_profiles::ensure_wsl_path_running(&initial_entry.found_path)
        .map_err(|err| AppError::io(format!("{err:#}")))?;

    let _lock = target_sync::TargetMutationLock::acquire(
        &initial_target.id,
        "bind diverged inbox entry as copy",
    )
    .map_err(|err| AppError::io(format!("{err:#}")))?;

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

    if entry.user_disposition != UserDisposition::Inbox {
        return Err(AppError::invalid_input(format!(
            "Refusing to bind '{}': entry is marked '{}' and cannot be bound",
            entry.relative_path,
            entry.user_disposition.as_str()
        )));
    }
    if entry.ownership_class != OwnershipClass::LibraryDiverged {
        return Err(AppError::invalid_input(format!(
            "Refusing to bind '{}': expected ownership class 'library_diverged', found '{}'",
            entry.relative_path,
            entry.ownership_class.as_str()
        )));
    }

    let matched_skill_id = entry.matched_skill_id.as_deref().ok_or_else(|| {
        AppError::invalid_input(format!(
            "Refusing to bind '{}': entry has no matched library skill",
            entry.relative_path
        ))
    })?;
    let skill = store
        .get_skill_by_id(matched_skill_id)
        .map_err(AppError::db)?
        .ok_or_else(|| {
            AppError::not_found(format!("Matched library skill not found: {matched_skill_id}"))
        })?;

    let (source_path, rel_path) = validate_adopt_source(&target, &entry)?;

    // Preserve bundled/Hub restrictions even if `.bundled_manifest` / `.hub/lock.json`
    // appeared after the last scan (`CODEX-W3-5`).
    let guard = target_sync::TargetProtectionGuard::load(Path::new(&target.skills_dir))
        .map_err(|err| AppError::io(format!("{err:#}")))?;
    if let Some(reason) =
        guard.protected_reason(&rel_path, &source_path, entry.frontmatter_name.as_deref())
    {
        return Err(AppError::invalid_input(format!(
            "Refusing to bind protected skill '{}' ({reason}); adopt as a separate copy instead.",
            entry.relative_path
        )));
    }

    let existing_deps = store
        .list_deployments_for_target(&target.id)
        .map_err(AppError::db)?;
    let source_path_str = source_path.to_string_lossy().to_string();
    if existing_deps.iter().any(|dep| {
        target_registry::normalize_relative_path(&dep.relative_path) == rel_path
            || target_registry::same_platform_path(&dep.target_path, &source_path_str)
    }) {
        return Err(AppError::invalid_input(format!(
            "Target '{}' already has a tracked deployment for '{}'",
            target.display_name, rel_path
        )));
    }

    let now = chrono::Utc::now().timestamp_millis();
    let deployment = DeploymentRecord {
        id: uuid::Uuid::new_v4().to_string(),
        skill_id: skill.id.clone(),
        target_id: target.id.clone(),
        relative_path: rel_path,
        target_path: source_path_str,
        mode: "copy".to_string(),
        enabled: true,
        status: "ok".to_string(),
        synced_at: Some(now),
        last_error: None,
        source_hash: None,
        deployed_tree_oid: None,
    };

    let saved_dep = store
        .commit_adopted_deployment_atomic(None, &deployment, &entry.id, true)
        .map_err(AppError::db)?;

    target_sync::classify_deployment_sync_records_with_store(store, &saved_dep, &target, &skill)
        .map_err(|err| AppError::internal(format!("{err:#}")))
}

// ── Fast global & shared pointer-only reconciliation (F5 / A-5) ──

#[derive(Debug, Clone)]
struct PointerReconcileTargetFence {
    target_id: String,
    kind: TargetKind,
    agent_key: String,
    skills_dir: String,
    effective_skills_dir: String,
    enabled: bool,
    observed_epoch: u64,
    uses_global_placeholder: bool,
    override_skills_dir: Option<String>,
    custom_tool_def: Option<tool_adapters::CustomToolDef>,
    tool_disabled: bool,
}

#[derive(Debug, Clone)]
struct PendingPointerUpdate {
    deployment_id: String,
    skill_id: String,
    target_id: String,
    target_kind: TargetKind,
    agent_key: String,
    target_path: String,
    mode: String,
    observed_status: String,
    observed_reason: Option<String>,
}

struct PointerInspectionPlan {
    report: PointerReconcileReportDto,
    fences: Vec<PointerReconcileTargetFence>,
    updates: Vec<PendingPointerUpdate>,
}

fn build_pointer_target_fence(
    target: &DeploymentTargetRecord,
    observed_epoch: u64,
    effective_skills_dir: &str,
    tool_settings: &tool_adapters::GlobalToolSettingsSnapshot,
) -> PointerReconcileTargetFence {
    let is_global_primary = target.kind == TargetKind::GlobalAgent && target.instance_key.is_none();
    let adapter = is_global_primary
        .then(|| tool_settings.find_adapter(&target.agent_key))
        .flatten();
    PointerReconcileTargetFence {
        target_id: target.id.clone(),
        kind: target.kind,
        agent_key: target.agent_key.clone(),
        skills_dir: target.skills_dir.clone(),
        effective_skills_dir: effective_skills_dir.to_string(),
        enabled: target.enabled,
        observed_epoch,
        uses_global_placeholder: is_global_primary
            && target.skills_dir.trim().starts_with("global://"),
        override_skills_dir: adapter.and_then(|a| a.override_skills_dir),
        custom_tool_def: is_global_primary
            .then(|| tool_settings.custom_tool_def(&target.agent_key).cloned())
            .flatten(),
        tool_disabled: is_global_primary && tool_settings.is_tool_disabled(&target.agent_key),
    }
}

fn verify_pointer_target_fences_in_conn(
    conn: &rusqlite::Connection,
    fences: &[PointerReconcileTargetFence],
) -> rusqlite::Result<Result<(), String>> {
    let current_tool_settings = if fences.iter().any(|f| f.kind == TargetKind::GlobalAgent) {
        Some(tool_adapters::GlobalToolSettingsSnapshot::read_in_conn(conn)?)
    } else {
        None
    };

    for fence in fences {
        let current_epoch =
            target_registry::read_target_mutation_epoch_in_conn(conn, &fence.target_id)?;
        if current_epoch != fence.observed_epoch {
            return Ok(Err(format!(
                "Target '{}' changed concurrently (epoch {} != planned {}); retry",
                fence.target_id, current_epoch, fence.observed_epoch
            )));
        }
        let Some(live_target) = target_registry::get_deployment_target_in_conn(conn, &fence.target_id)?
        else {
            return Ok(Err(format!(
                "Target '{}' was removed concurrently after planning; retry",
                fence.target_id
            )));
        };
        if live_target.skills_dir != fence.skills_dir || live_target.enabled != fence.enabled {
            return Ok(Err(format!(
                "Target '{}' root or enabled status changed concurrently after planning; retry",
                fence.target_id
            )));
        }
        if let Some(ref tool_settings) = current_tool_settings {
            if fence.kind == TargetKind::GlobalAgent && live_target.instance_key.is_none() {
                let current_adapter = tool_settings.find_adapter(&fence.agent_key);
                let current_override = current_adapter.and_then(|a| a.override_skills_dir);
                let current_custom = tool_settings.custom_tool_def(&fence.agent_key);
                let current_disabled = tool_settings.is_tool_disabled(&fence.agent_key);
                let current_effective = skill_identity::effective_target_skills_dir_from_settings(
                    tool_settings,
                    &live_target,
                );
                if current_override != fence.override_skills_dir
                    || current_custom != fence.custom_tool_def.as_ref()
                    || current_disabled != fence.tool_disabled
                    || (fence.uses_global_placeholder
                        && current_effective != fence.effective_skills_dir)
                {
                    return Ok(Err(format!(
                        "Target '{}' global adapter configuration changed concurrently; retry",
                        fence.target_id
                    )));
                }
            }
        }
    }

    Ok(Ok(()))
}

fn has_regular_skill_marker_non_waking(dir: &Path) -> Result<bool, String> {
    for marker in ["SKILL.md", "skill.md"] {
        let candidate = dir.join(marker);
        match skill_identity::resolve_path_non_waking(&candidate, false, true) {
            NonWakingPathStatus::Resolved {
                resolved_path,
                entry_kind: EntryKind::Other,
                is_dir: false,
                ..
            } => {
                let is_regular = std::fs::symlink_metadata(&resolved_path)
                    .map(|meta| meta.file_type().is_file())
                    .unwrap_or(false);
                if is_regular {
                    return Ok(true);
                }
            }
            NonWakingPathStatus::MissingTail { .. }
            | NonWakingPathStatus::Resolved { .. }
            | NonWakingPathStatus::Broken { .. } => {}
            NonWakingPathStatus::UnavailableOffline { reason } => return Err(reason),
            NonWakingPathStatus::HopLimitOrLoop { .. } => {
                return Err("hop_limit_or_loop".to_string());
            }
            NonWakingPathStatus::IoError(msg) => return Err(msg),
        }
    }
    Ok(false)
}

fn inspect_deployment_pointers_plan(
    store: &SkillStore,
    target_id_filter: Option<&str>,
    dry_run: bool,
) -> Result<PointerInspectionPlan, AppError> {
    hermes_profiles::with_wsl_probe_pass(|| {
        inspect_deployment_pointers_plan_in_pass(store, target_id_filter, dry_run)
    })
}

fn inspect_deployment_pointers_plan_in_pass(
    store: &SkillStore,
    target_id_filter: Option<&str>,
    dry_run: bool,
) -> Result<PointerInspectionPlan, AppError> {
    let snapshot_key = target_id_filter.unwrap_or("");
    let snapshot = store
        .snapshot_deployment_targets_with_epochs(snapshot_key)
        .map_err(AppError::db)?;

    let selected_targets: Vec<(DeploymentTargetRecord, u64)> = if let Some(tid) = target_id_filter {
        let matched = snapshot
            .all_targets_with_epochs
            .iter()
            .find(|(t, _)| t.id == tid)
            .cloned()
            .ok_or_else(|| AppError::not_found(format!("Deployment target not found: {tid}")))?;
        vec![matched]
    } else {
        snapshot
            .all_targets_with_epochs
            .iter()
            .filter(|(t, _)| {
                t.enabled && matches!(t.kind, TargetKind::GlobalAgent | TargetKind::SharedDir)
            })
            .cloned()
            .collect()
    };

    let skills = store.get_all_skills().map_err(AppError::db)?;
    let skill_by_id: HashMap<&str, &SkillRecord> =
        skills.iter().map(|s| (s.id.as_str(), s)).collect();
    let effective_home = target_registry::effective_home_dir();
    let central_skills_dir = central_repo::skills_dir();

    let mut targets_checked = 0usize;
    let mut deployments_checked = 0usize;
    let mut updated_count = 0usize;
    let mut ok_count = 0usize;
    let mut foreign_replaced_count = 0usize;
    let mut missing_count = 0usize;
    let mut broken_link_count = 0usize;
    let mut skipped_targets = Vec::new();
    let mut unverified_warnings = Vec::new();
    let mut items = Vec::new();
    let mut fences = Vec::new();
    let mut updates = Vec::new();

    for (target, observed_epoch) in &selected_targets {
        let effective_root = skill_identity::effective_target_skills_dir_from_settings(
            &snapshot.tool_settings,
            target,
        );
        if effective_root.trim().is_empty() {
            skipped_targets.push(SkippedReconcileTargetDto {
                target_id: target.id.clone(),
                display_name: target.display_name.clone(),
                reason: "empty_skills_dir".to_string(),
            });
            continue;
        }

        // Validate target root non-waking BEFORE touching any deployment path.
        if let Some(block) = hermes_profiles::check_wsl_path_block(&effective_root) {
            skipped_targets.push(SkippedReconcileTargetDto {
                target_id: target.id.clone(),
                display_name: target.display_name.clone(),
                reason: block.short_reason(),
            });
            continue;
        }
        match skill_identity::resolve_path_non_waking(Path::new(&effective_root), true, true) {
            NonWakingPathStatus::Resolved { is_dir: true, .. }
            | NonWakingPathStatus::MissingTail { .. } => {}
            NonWakingPathStatus::UnavailableOffline { reason } => {
                skipped_targets.push(SkippedReconcileTargetDto {
                    target_id: target.id.clone(),
                    display_name: target.display_name.clone(),
                    reason,
                });
                continue;
            }
            NonWakingPathStatus::HopLimitOrLoop { .. } => {
                skipped_targets.push(SkippedReconcileTargetDto {
                    target_id: target.id.clone(),
                    display_name: target.display_name.clone(),
                    reason: "hop_limit_or_loop".to_string(),
                });
                continue;
            }
            NonWakingPathStatus::Broken { .. } => {
                skipped_targets.push(SkippedReconcileTargetDto {
                    target_id: target.id.clone(),
                    display_name: target.display_name.clone(),
                    reason: "broken_target_root".to_string(),
                });
                continue;
            }
            NonWakingPathStatus::Resolved { is_dir: false, .. } => {
                skipped_targets.push(SkippedReconcileTargetDto {
                    target_id: target.id.clone(),
                    display_name: target.display_name.clone(),
                    reason: "target_root_not_directory".to_string(),
                });
                continue;
            }
            NonWakingPathStatus::IoError(msg) => {
                skipped_targets.push(SkippedReconcileTargetDto {
                    target_id: target.id.clone(),
                    display_name: target.display_name.clone(),
                    reason: msg,
                });
                continue;
            }
        }

        targets_checked += 1;
        let deployments = store
            .list_deployments_for_target(&target.id)
            .map_err(AppError::db)?;
        let mut target_has_updates = false;

        let mut ownership_ctx = OwnershipContext::new(Path::new(&effective_root))
            .with_central_skills_dir(&central_skills_dir);
        if let Some(ref home) = effective_home {
            ownership_ctx = ownership_ctx.with_effective_home(home);
        }

        for dep in deployments {
            if !dep.enabled {
                continue;
            }
            let Some(skill) = skill_by_id.get(dep.skill_id.as_str()).copied() else {
                continue;
            };
            let dep_path = Path::new(&dep.target_path);

            let (observed_status, is_broken_link, actual_link_target, owner_hint, reason) =
                match skill_identity::resolve_path_non_waking(dep_path, false, true) {
                    NonWakingPathStatus::UnavailableOffline { reason } => {
                        // Temporarily offline (stopped WSL): preserve existing status and surface incomplete warning.
                        unverified_warnings.push(format!(
                            "Skipped deployment '{}' ({}) on {}: {reason}",
                            dep.id, dep.relative_path, target.display_name
                        ));
                        continue;
                    }
                    NonWakingPathStatus::HopLimitOrLoop { .. } => {
                        // >16-hop symlink chain or loop cannot prove absence or brokenness (`CODEX-W8-W2-1`).
                        unverified_warnings.push(format!(
                            "Skipped deployment '{}' ({}) on {}: symlink chain exceeded hop limit or looped",
                            dep.id, dep.relative_path, target.display_name
                        ));
                        continue;
                    }
                    NonWakingPathStatus::IoError(msg) => {
                        unverified_warnings.push(format!(
                            "Skipped deployment '{}' ({}) on {}: {msg}",
                            dep.id, dep.relative_path, target.display_name
                        ));
                        continue;
                    }
                    NonWakingPathStatus::MissingTail { .. } => (
                        "missing".to_string(),
                        false,
                        None,
                        None,
                        Some("Deployment path missing on disk".to_string()),
                    ),
                    NonWakingPathStatus::Broken { .. } => (
                        "missing".to_string(),
                        false,
                        None,
                        None,
                        Some("Deployment ancestor link is broken or non-directory".to_string()),
                    ),
                    NonWakingPathStatus::Resolved {
                        resolved_path,
                        entry_kind,
                        is_dir,
                        ..
                    } => {
                        if is_link_kind(entry_kind) {
                            match skill_identity::resolve_path_non_waking(&resolved_path, true, false)
                            {
                                NonWakingPathStatus::UnavailableOffline { reason } => {
                                    // Link destination is on a stopped WSL distro: never mark missing/foreign.
                                    unverified_warnings.push(format!(
                                        "Skipped deployment '{}' ({}) on {}: link destination is offline ({reason})",
                                        dep.id, dep.relative_path, target.display_name
                                    ));
                                    continue;
                                }
                                NonWakingPathStatus::HopLimitOrLoop { .. } => {
                                    // >16-hop symlink chain or loop: fail closed as unverified (`CODEX-W8-W2-1`).
                                    unverified_warnings.push(format!(
                                        "Skipped deployment '{}' ({}) on {}: link destination exceeded hop limit or looped",
                                        dep.id, dep.relative_path, target.display_name
                                    ));
                                    continue;
                                }
                                NonWakingPathStatus::IoError(msg) => {
                                    unverified_warnings.push(format!(
                                        "Skipped deployment '{}' ({}) on {}: {msg}",
                                        dep.id, dep.relative_path, target.display_name
                                    ));
                                    continue;
                                }
                                NonWakingPathStatus::MissingTail { .. } => {
                                    unverified_warnings.push(format!(
                                        "Skipped deployment '{}' ({}) on {}: link destination status was inconclusive",
                                        dep.id, dep.relative_path, target.display_name
                                    ));
                                    continue;
                                }
                                NonWakingPathStatus::Broken {
                                    first_leaf_link_target,
                                } => {
                                    let status = if dep.mode == "copy" {
                                        "foreign_replaced".to_string()
                                    } else {
                                        "missing".to_string()
                                    };
                                    let reason_text = if dep.mode == "copy" {
                                        "Copy deployment was replaced by a dangling symlink or junction"
                                    } else {
                                        "Dangling symlink or junction target"
                                    };
                                    (
                                        status,
                                        true,
                                        first_leaf_link_target
                                            .as_deref()
                                            .map(ownership_classifier::clean_link_target_display),
                                        Some(OWNER_HINT_BROKEN_LINK.to_string()),
                                        Some(reason_text.to_string()),
                                    )
                                }
                                NonWakingPathStatus::Resolved {
                                    resolved_path: dest_resolved,
                                    is_dir: true,
                                    ..
                                } => {
                                    let display_target =
                                        ownership_classifier::clean_link_target_display(
                                            &dest_resolved,
                                        );
                                    if dep.mode == "copy" {
                                        // Recorded copy deployment replaced on disk by a symlink/junction
                                        // (even pointing at central storage) leaves `dep.mode` out of sync
                                        // (`CODEX-W8-W2-17`).
                                        let points_to_central =
                                            skill_identity::same_physical_dir_root_non_waking(
                                                &dest_resolved,
                                                Path::new(&skill.central_path),
                                            );
                                        let hint = if points_to_central {
                                            None
                                        } else {
                                            ownership_classifier::classify_unmanaged_entry(
                                                &ownership_ctx,
                                                &UnmanagedEntryInput {
                                                    entry_path: dep_path,
                                                    relative_path: &dep.relative_path,
                                                    frontmatter_name: Some(&skill.name),
                                                },
                                            )
                                            .ok()
                                            .and_then(|d| d.classification.map(|c| c.owner_hint))
                                        };
                                        (
                                            "foreign_replaced".to_string(),
                                            false,
                                            Some(display_target),
                                            hint,
                                            Some(
                                                "Recorded copy deployment was replaced by a symlink or junction"
                                                    .to_string(),
                                            ),
                                        )
                                    } else {
                                        let points_to_central =
                                            skill_identity::same_physical_dir_root_non_waking(
                                                &dest_resolved,
                                                Path::new(&skill.central_path),
                                            );
                                        if points_to_central {
                                            (
                                                "ok".to_string(),
                                                false,
                                                Some(display_target),
                                                None,
                                                None,
                                            )
                                        } else {
                                            let hint =
                                                ownership_classifier::classify_unmanaged_entry(
                                                    &ownership_ctx,
                                                    &UnmanagedEntryInput {
                                                        entry_path: dep_path,
                                                        relative_path: &dep.relative_path,
                                                        frontmatter_name: Some(&skill.name),
                                                    },
                                                )
                                                .ok()
                                                .and_then(|d| {
                                                    d.classification.map(|c| c.owner_hint)
                                                });
                                            (
                                                "foreign_replaced".to_string(),
                                                false,
                                                Some(display_target),
                                                hint,
                                                Some(
                                                    "Symlink target no longer points to bound library skill"
                                                        .to_string(),
                                                ),
                                            )
                                        }
                                    }
                                }
                                NonWakingPathStatus::Resolved {
                                    resolved_path: dest_resolved,
                                    is_dir: false,
                                    ..
                                } => (
                                    "foreign_replaced".to_string(),
                                    false,
                                    Some(ownership_classifier::clean_link_target_display(
                                        &dest_resolved,
                                    )),
                                    None,
                                    Some("Symlink target is not a directory".to_string()),
                                ),
                            }
                        } else if is_dir {
                            if dep.mode == "copy" {
                                match has_regular_skill_marker_non_waking(&resolved_path) {
                                    Err(err_reason) => {
                                        unverified_warnings.push(format!(
                                            "Skipped deployment '{}' ({}) on {}: could not inspect skill marker ({err_reason})",
                                            dep.id, dep.relative_path, target.display_name
                                        ));
                                        continue;
                                    }
                                    Ok(false) => (
                                        "foreign_replaced".to_string(),
                                        false,
                                        None,
                                        None,
                                        Some(
                                            "Copy deployment directory is missing a regular SKILL.md marker"
                                                .to_string(),
                                        ),
                                    ),
                                    Ok(true) => {
                                        // Pointer-only inspection does not hash copy contents: preserve
                                        // existing status and never auto-heal non-`"ok"` copy rows
                                        // (`CODEX-W8-W2-17`).
                                        (dep.status.clone(), false, None, None, None)
                                    }
                                }
                            } else {
                                (
                                    "foreign_replaced".to_string(),
                                    false,
                                    None,
                                    None,
                                    Some(
                                        "Symlink deployment was replaced by a real directory"
                                            .to_string(),
                                    ),
                                )
                            }
                        } else {
                            (
                                "foreign_replaced".to_string(),
                                false,
                                None,
                                None,
                                Some(
                                    "Deployment path was replaced by a non-directory file"
                                        .to_string(),
                                ),
                            )
                        }
                    }
                };

            deployments_checked += 1;
            match observed_status.as_str() {
                "ok" => ok_count += 1,
                "foreign_replaced" => foreign_replaced_count += 1,
                "missing" => missing_count += 1,
                _ => {}
            }
            if is_broken_link {
                broken_link_count += 1;
            }

            let changed = dep.status != observed_status;
            if changed {
                updated_count += 1;
                target_has_updates = true;
                updates.push(PendingPointerUpdate {
                    deployment_id: dep.id.clone(),
                    skill_id: dep.skill_id.clone(),
                    target_id: target.id.clone(),
                    target_kind: target.kind,
                    agent_key: target.agent_key.clone(),
                    target_path: dep.target_path.clone(),
                    mode: dep.mode.clone(),
                    observed_status: observed_status.clone(),
                    observed_reason: reason.clone(),
                });
            }

            items.push(PointerReconcileItemDto {
                deployment_id: dep.id,
                skill_id: dep.skill_id,
                skill_name: skill.name.clone(),
                target_id: target.id.clone(),
                target_display_name: target.display_name.clone(),
                target_path: dep.target_path,
                relative_path: dep.relative_path,
                previous_status: dep.status,
                observed_status,
                changed,
                is_broken_link,
                actual_link_target,
                owner_hint,
                reason,
            });
        }

        if target_has_updates {
            fences.push(build_pointer_target_fence(
                target,
                *observed_epoch,
                &effective_root,
                &snapshot.tool_settings,
            ));
        }
    }

    Ok(PointerInspectionPlan {
        report: PointerReconcileReportDto {
            dry_run,
            targets_checked,
            deployments_checked,
            updated_count,
            ok_count,
            foreign_replaced_count,
            missing_count,
            broken_link_count,
            skipped_targets,
            unverified_warnings,
            items,
        },
        fences,
        updates,
    })
}

/// Strictly read-only pointer inspection used by `HealthReport` (`PRAGMA query_only = ON`
/// safe; zero SQLite writes and zero disk writes).
pub(crate) fn inspect_deployment_pointers_readonly(
    store: &SkillStore,
    target_id_filter: Option<&str>,
) -> Result<PointerReconcileReportDto, AppError> {
    Ok(inspect_deployment_pointers_plan(store, target_id_filter, true)?.report)
}

/// Fast (<20 ms) pointer-only reconciliation across enabled `GlobalAgent` and
/// `SharedDir` targets (or an explicit `target_id_filter`, including `AgentInstance`).
///
/// Never hashes directory trees, never wakes stopped WSL distros, and never
/// deletes files or forgets deployments. In live mode (`dry_run == false`),
/// updates changed `deployments.status` rows and synchronizes `skill_targets.status`
/// only where `skill_targets.target_path` matches the reconciled deployment's
/// `target_path`, inside a CAS-fenced SQLite write transaction.
pub fn reconcile_global_deployment_pointers_internal(
    store: &SkillStore,
    target_id_filter: Option<&str>,
    dry_run: bool,
) -> Result<PointerReconcileReportDto, AppError> {
    hermes_profiles::with_wsl_probe_pass(|| {
        reconcile_global_deployment_pointers_internal_in_pass(store, target_id_filter, dry_run)
    })
}

fn reconcile_global_deployment_pointers_internal_in_pass(
    store: &SkillStore,
    target_id_filter: Option<&str>,
    dry_run: bool,
) -> Result<PointerReconcileReportDto, AppError> {
    let plan = inspect_deployment_pointers_plan(store, target_id_filter, dry_run)?;
    if dry_run || plan.updates.is_empty() {
        return Ok(plan.report);
    }

    enum ReconcileTxResult {
        Committed,
        Conflict(String),
    }

    let tx_res = store
        .in_write_transaction(|conn| {
            if let Err(reason) = verify_pointer_target_fences_in_conn(conn, &plan.fences)? {
                return Ok(ReconcileTxResult::Conflict(reason));
            }

            let mut bumped_targets: BTreeSet<&str> = BTreeSet::new();
            for upd in &plan.updates {
                let current_row: Option<(String, String, i32)> = conn
                    .query_row(
                        "SELECT target_path, mode, enabled FROM deployments WHERE id = ?1",
                        params![upd.deployment_id],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    )
                    .optional()?;
                let Some((live_path, live_mode, live_enabled)) = current_row else {
                    continue;
                };
                let live_same_placement = live_path == upd.target_path
                    || skill_identity::same_physical_entry_non_waking(
                        Path::new(&live_path),
                        Path::new(&upd.target_path),
                    );
                if live_enabled == 0 || live_mode != upd.mode || !live_same_placement {
                    continue;
                }

                conn.execute(
                    "UPDATE deployments SET status = ?1, last_error = ?2 WHERE id = ?3",
                    params![upd.observed_status, upd.observed_reason, upd.deployment_id],
                )?;
                bumped_targets.insert(upd.target_id.as_str());

                if upd.target_kind == TargetKind::GlobalAgent {
                    let legacy_row: Option<(String, String)> = conn
                        .query_row(
                            "SELECT id, target_path FROM skill_targets WHERE skill_id = ?1 AND tool = ?2",
                            params![upd.skill_id, upd.agent_key],
                            |row| Ok((row.get(0)?, row.get(1)?)),
                        )
                        .optional()?;
                    if let Some((legacy_id, legacy_path)) = legacy_row {
                        let legacy_same_placement = legacy_path == upd.target_path
                            || skill_identity::same_physical_entry_non_waking(
                                Path::new(&legacy_path),
                                Path::new(&upd.target_path),
                            );
                        if legacy_same_placement {
                            conn.execute(
                                "UPDATE skill_targets SET status = ?1, last_error = ?2 WHERE id = ?3",
                                params![upd.observed_status, upd.observed_reason, legacy_id],
                            )?;
                        }
                    }
                }
            }

            for tid in bumped_targets {
                target_registry::bump_target_mutation_epoch_in_conn(conn, tid)?;
            }

            Ok(ReconcileTxResult::Committed)
        })
        .map_err(AppError::db)?;

    match tx_res {
        ReconcileTxResult::Committed => Ok(plan.report),
        ReconcileTxResult::Conflict(reason) => Err(AppError::target_conflict(
            reason.clone(),
            vec![TargetConflictDetail {
                path: target_id_filter.unwrap_or("global_targets").to_string(),
                reason,
            }],
        )),
    }
}

// ── Fail-closed broken-link removal (Decision 3 / Plan §4.5) ──

fn collect_root_sharing_target_ids(
    tool_settings: &tool_adapters::GlobalToolSettingsSnapshot,
    target: &DeploymentTargetRecord,
    all_targets: &[(DeploymentTargetRecord, u64)],
) -> Vec<String> {
    let effective_root =
        skill_identity::effective_target_skills_dir_from_settings(tool_settings, target);
    let mut ids = vec![target.id.clone()];
    if !effective_root.trim().is_empty() {
        let root_path = Path::new(&effective_root);
        for (other, _) in all_targets {
            if other.id == target.id {
                continue;
            }
            let other_root =
                skill_identity::effective_target_skills_dir_from_settings(tool_settings, other);
            if !other_root.trim().is_empty()
                && skill_identity::same_physical_dir_root_non_waking(
                    Path::new(&other_root),
                    root_path,
                )
            {
                ids.push(other.id.clone());
            }
        }
    }
    ids.sort();
    ids.dedup();
    ids
}

/// Reconcile paired pre/post-resolution leaf observations (`CODEX-SMA9M-1`)
/// with the resolved broken link target so an in-flight replacement cannot mix
/// a physical ID from symlink A with a target or fingerprint from symlink B.
fn pair_broken_link_leaf_and_target(
    obs_before: Option<skill_identity::BrokenLinkLeafObservation>,
    obs_after: Option<skill_identity::BrokenLinkLeafObservation>,
    resolved_target: Option<&Path>,
) -> Option<(skill_identity::BrokenLinkLeafObservation, String)> {
    let (before, after) = (obs_before?, obs_after?);
    if !before.same_leaf(&after) {
        return None;
    }
    let t1 = skill_identity::reconcile_broken_link_target_display(
        resolved_target,
        before.raw_link_target.as_deref(),
    )?;
    let t2 = skill_identity::reconcile_broken_link_target_display(
        resolved_target,
        after.raw_link_target.as_deref(),
    )?;
    if t1 != t2 {
        return None;
    }
    Some((before, t1))
}

struct VerifiedBrokenLinkPlan {
    entry: TargetEntryRecord,
    target: DeploymentTargetRecord,
    effective_root: String,
    rel_path: String,
    entry_path: PathBuf,
    parent_dir: PathBuf,
    planned_parent_id: PhysicalEntryId,
    planned_leaf_id: PhysicalEntryId,
    planned_leaf_fingerprint: String,
    planned_entry_kind: EntryKind,
    live_link_target: String,
    stored_identity: StoredBrokenLinkIdentity,
    fence: PointerReconcileTargetFence,
}

fn validate_broken_link_removal_plan(
    store: &SkillStore,
    entry_id: &str,
) -> Result<VerifiedBrokenLinkPlan, AppError> {
    let entry = store
        .get_target_entry(entry_id)
        .map_err(AppError::db)?
        .ok_or_else(|| AppError::not_found(format!("Inbox entry not found: {entry_id}")))?;

    if entry.ownership_class != OwnershipClass::BrokenLink {
        return Err(AppError::invalid_input(format!(
            "Refusing to remove '{}': expected ownership class 'broken_link', found '{}'",
            entry.relative_path,
            entry.ownership_class.as_str()
        )));
    }

    let snapshot = store
        .snapshot_deployment_targets_with_epochs(&entry.target_id)
        .map_err(AppError::db)?;
    let (target, observed_epoch) = snapshot.primary.ok_or_else(|| {
        AppError::not_found(format!("Deployment target not found: {}", entry.target_id))
    })?;

    let effective_root = skill_identity::effective_target_skills_dir_from_settings(
        &snapshot.tool_settings,
        &target,
    );
    if effective_root.trim().is_empty() {
        return Err(AppError::invalid_input(format!(
            "Target '{}' has an empty skills_dir",
            target.id
        )));
    }

    // Positive evidence requirement 1: target root must be reachable and an existing
    // directory (`CODEX-W8-W2-1`: refuse missing/unmounted roots rather than cleaning DB-only).
    skill_identity::ensure_path_not_offline(&effective_root)
        .map_err(|err| AppError::invalid_input(format!("{err:#}")))?;
    match skill_identity::resolve_path_non_waking(Path::new(&effective_root), true, true) {
        NonWakingPathStatus::Resolved { is_dir: true, .. } => {}
        NonWakingPathStatus::MissingTail { .. } => {
            return Err(AppError::not_found(format!(
                "Target root '{effective_root}' does not exist on disk; run `targets scan` to reconcile stale entries"
            )));
        }
        NonWakingPathStatus::UnavailableOffline { reason } => {
            return Err(AppError::invalid_input(reason));
        }
        NonWakingPathStatus::HopLimitOrLoop { .. } => {
            return Err(AppError::target_conflict(
                format!(
                    "Target root '{effective_root}' exceeds symlink traversal limit or contains a loop"
                ),
                vec![TargetConflictDetail {
                    path: effective_root.clone(),
                    reason: "hop limit or loop".to_string(),
                }],
            ));
        }
        NonWakingPathStatus::Broken { .. } => {
            return Err(AppError::target_conflict(
                format!(
                    "Target root '{effective_root}' traverses a broken link or non-directory ancestor"
                ),
                vec![TargetConflictDetail {
                    path: effective_root.clone(),
                    reason: "broken target root".to_string(),
                }],
            ));
        }
        NonWakingPathStatus::Resolved { is_dir: false, .. } => {
            return Err(AppError::invalid_input(format!(
                "Target root '{effective_root}' is not a directory"
            )));
        }
        NonWakingPathStatus::IoError(msg) => {
            return Err(AppError::io(format!(
                "Target root '{effective_root}' could not be inspected: {msg}"
            )));
        }
    }

    let rel_path = target_sync::safety::validate_relative_path(&entry.relative_path)
        .map_err(|err| AppError::invalid_input(format!("{err:#}")))?;
    let root_path = Path::new(&effective_root);
    let raw_entry_path = target_sync::safety::join_rel_segments(root_path, &rel_path);

    skill_identity::ensure_path_not_offline(&raw_entry_path.to_string_lossy())
        .map_err(|err| AppError::invalid_input(format!("{err:#}")))?;
    match skill_identity::resolve_path_non_waking(&raw_entry_path, false, true) {
        NonWakingPathStatus::Resolved { .. } | NonWakingPathStatus::MissingTail { .. } => {}
        NonWakingPathStatus::UnavailableOffline { reason } => {
            return Err(AppError::invalid_input(reason));
        }
        NonWakingPathStatus::HopLimitOrLoop { .. } => {
            return Err(AppError::target_conflict(
                format!(
                    "Path '{}' exceeds symlink traversal limit or contains a loop",
                    raw_entry_path.display()
                ),
                vec![TargetConflictDetail {
                    path: raw_entry_path.to_string_lossy().to_string(),
                    reason: "hop limit or loop".to_string(),
                }],
            ));
        }
        NonWakingPathStatus::Broken { .. } => {
            return Err(AppError::target_conflict(
                format!(
                    "Path '{}' traverses a broken link or non-directory ancestor; run `targets scan` to reconcile",
                    raw_entry_path.display()
                ),
                vec![TargetConflictDetail {
                    path: raw_entry_path.to_string_lossy().to_string(),
                    reason: "broken ancestor".to_string(),
                }],
            ));
        }
        NonWakingPathStatus::IoError(msg) => {
            return Err(AppError::io(format!(
                "Path '{}' could not be inspected: {msg}",
                raw_entry_path.display()
            )));
        }
    }

    let entry_path = target_sync::safety::validated_target_path_under_root(
        &target.id,
        "skills_dir",
        &effective_root,
        &rel_path,
        &raw_entry_path.to_string_lossy(),
    )
    .map_err(|err| AppError::invalid_input(format!("{err:#}")))?;

    // Strict central-library exclusion before any disk action.
    deployment_diagnostics::ensure_deploy_destination_outside_central_library(
        &entry_path,
        root_path,
        None,
    )
    .map_err(|err| {
        AppError::target_conflict(
            format!("{err:#}"),
            vec![TargetConflictDetail {
                path: entry_path.to_string_lossy().to_string(),
                reason: "overlaps central library storage".to_string(),
            }],
        )
    })?;

    let guard = target_sync::TargetProtectionGuard::load(root_path).map_err(|err| {
        AppError::target_conflict(
            format!(
                "Refusing to remove '{}': target protection metadata could not be verified ({err:#})",
                entry.relative_path
            ),
            vec![TargetConflictDetail {
                path: entry_path.to_string_lossy().to_string(),
                reason: format!("{err:#}"),
            }],
        )
    })?;
    if let Some(reason) =
        guard.protected_reason(&rel_path, &entry_path, entry.frontmatter_name.as_deref())
    {
        return Err(AppError::target_conflict(
            format!(
                "Refusing to remove protected entry '{}' ({reason})",
                entry.relative_path
            ),
            vec![TargetConflictDetail {
                path: entry_path.to_string_lossy().to_string(),
                reason: reason.to_string(),
            }],
        ));
    }

    // Refuse if ANY active deployment across all targets claims this physical entry.
    let case_insensitive = target_registry::dir_uses_case_insensitive_fs(&effective_root);
    let all_deployments = skill_identity::list_all_deployments_from_store(store)?;
    for dep in &all_deployments {
        let same_physical = skill_identity::same_physical_entry_non_waking(
            Path::new(&dep.target_path),
            &entry_path,
        );
        let same_slot_on_target = dep.target_id == target.id
            && target_registry::same_target_relative_path(
                Some(root_path),
                &dep.relative_path,
                &rel_path,
                case_insensitive,
            );
        if same_physical || same_slot_on_target {
            return Err(AppError::target_conflict(
                format!(
                    "Refusing to remove '{}': slot is owned by managed deployment '{}' on target '{}'; use deployment Re-link, Forget, or Undeploy instead",
                    entry.relative_path, dep.id, dep.target_id
                ),
                vec![TargetConflictDetail {
                    path: entry_path.to_string_lossy().to_string(),
                    reason: format!("owned by managed deployment '{}'", dep.id),
                }],
            ));
        }
    }

    // Positive evidence requirement 2: leaf entry MUST be present on disk as a
    // symlink or Windows junction (never missing, regular file, or real dir).
    let (leaf_resolved, planned_entry_kind) =
        match skill_identity::resolve_path_non_waking(&entry_path, false, true) {
            NonWakingPathStatus::MissingTail { .. } => {
                return Err(AppError::not_found(format!(
                    "Broken link '{}' is no longer present on disk at '{}'; run `targets scan` to reconcile stale entries",
                    entry.relative_path,
                    entry_path.display()
                )));
            }
            NonWakingPathStatus::UnavailableOffline { reason } => {
                return Err(AppError::invalid_input(reason));
            }
            NonWakingPathStatus::Resolved {
                resolved_path,
                entry_kind,
                ..
            } => {
                if !is_link_kind(entry_kind) {
                    return Err(AppError::target_conflict(
                        format!(
                            "Refusing to remove '{}': path is no longer a symlink or junction",
                            entry_path.display()
                        ),
                        vec![TargetConflictDetail {
                            path: entry_path.to_string_lossy().to_string(),
                            reason: "path is a real directory or regular file, not a link"
                                .to_string(),
                        }],
                    ));
                }

                deployment_diagnostics::ensure_removal_preserves_central_library(&entry_path, None)
                    .map_err(|err| {
                        AppError::target_conflict(
                            format!("{err:#}"),
                            vec![TargetConflictDetail {
                                path: entry_path.to_string_lossy().to_string(),
                                reason: "overlaps central library storage".to_string(),
                            }],
                        )
                    })?;

                (resolved_path, entry_kind)
            }
            NonWakingPathStatus::Broken { .. } | NonWakingPathStatus::HopLimitOrLoop { .. } => {
                return Err(AppError::target_conflict(
                    format!(
                        "Path '{}' traverses a broken link or loop",
                        entry_path.display()
                    ),
                    vec![TargetConflictDetail {
                        path: entry_path.to_string_lossy().to_string(),
                        reason: "broken link or loop in ancestor".to_string(),
                    }],
                ));
            }
            NonWakingPathStatus::IoError(msg) => {
                return Err(AppError::io(format!(
                    "Could not inspect '{}': {msg}",
                    entry_path.display()
                )));
            }
        };

    // Row-to-disk placement binding (`CODEX-W8-W2-2`): recorded `entry.found_path`
    // MUST still resolve to the exact same physical parent directory and physical
    // leaf entry as `<effective_root>/<relative_path>`.
    let parent_dir = leaf_resolved.parent().map(Path::to_path_buf).ok_or_else(|| {
        AppError::invalid_input(format!(
            "Path '{}' has no parent directory",
            leaf_resolved.display()
        ))
    })?;
    let recorded_found = entry.found_path.trim();
    if recorded_found.is_empty() {
        return Err(AppError::target_conflict(
            format!(
                "Refusing to remove '{}': entry has no recorded placement path; run `targets scan` first",
                entry.relative_path
            ),
            vec![TargetConflictDetail {
                path: entry_path.to_string_lossy().to_string(),
                reason: "missing recorded found_path".to_string(),
            }],
        ));
    }
    skill_identity::ensure_path_not_offline(recorded_found)
        .map_err(|err| AppError::invalid_input(format!("{err:#}")))?;
    let recorded_path = Path::new(recorded_found);
    let recorded_parent_matches = recorded_path
        .parent()
        .is_some_and(|rec_parent| {
            skill_identity::same_physical_dir_root_non_waking(rec_parent, &parent_dir)
        });
    let recorded_leaf_matches =
        skill_identity::same_physical_entry_non_waking(recorded_path, &entry_path);
    if !recorded_parent_matches || !recorded_leaf_matches {
        return Err(AppError::target_conflict(
            format!(
                "Refusing to remove '{}': target root or entry placement changed since entry was scanned ('{}' != '{}'); run `targets scan` first",
                entry.relative_path,
                recorded_found,
                entry_path.display()
            ),
            vec![TargetConflictDetail {
                path: entry_path.to_string_lossy().to_string(),
                reason: "target root or recorded placement changed since scan".to_string(),
            }],
        ));
    }

    // Positive evidence requirement 3: following the leaf link non-waking MUST
    // return `NonWakingPathStatus::Broken` specifically (`CODEX-W8-W2-1`,
    // `AGY-W8-W2-6`) while holding a consistent paired leaf observation across
    // resolution (`CODEX-SMA9M-1`, `CODEX-SMA9M-2`). Reject `HopLimitOrLoop`,
    // `UnavailableOffline`, `Resolved`, `IoError`, and `MissingTail`.
    let leaf_obs_before = skill_identity::broken_link_leaf_observation_no_follow(&leaf_resolved);
    let (planned_leaf_obs, live_link_target) =
        match skill_identity::resolve_path_non_waking(&leaf_resolved, true, false) {
            NonWakingPathStatus::UnavailableOffline { reason } => {
                return Err(AppError::invalid_input(format!(
                    "Refusing to remove '{}': link target is on a stopped WSL distro or offline root ({reason})",
                    entry_path.display()
                )));
            }
            NonWakingPathStatus::Resolved { .. } => {
                return Err(AppError::target_conflict(
                    format!(
                        "Refusing to remove '{}': link target now resolves on disk and is no longer broken",
                        entry_path.display()
                    ),
                    vec![TargetConflictDetail {
                        path: entry_path.to_string_lossy().to_string(),
                        reason: "link target now exists".to_string(),
                    }],
                ));
            }
            NonWakingPathStatus::HopLimitOrLoop { .. } => {
                return Err(AppError::target_conflict(
                    format!(
                        "Refusing to remove '{}': symlink chain exceeded traversal limit or contains a loop and cannot be verified as dangling",
                        entry_path.display()
                    ),
                    vec![TargetConflictDetail {
                        path: entry_path.to_string_lossy().to_string(),
                        reason: "hop limit exceeded or symlink loop".to_string(),
                    }],
                ));
            }
            NonWakingPathStatus::IoError(msg) => {
                return Err(AppError::io(format!(
                    "Could not verify link destination for '{}': {msg}",
                    entry_path.display()
                )));
            }
            NonWakingPathStatus::MissingTail { .. } => {
                return Err(AppError::target_conflict(
                    format!(
                        "Refusing to remove '{}': link destination status could not be confirmed as dangling",
                        entry_path.display()
                    ),
                    vec![TargetConflictDetail {
                        path: entry_path.to_string_lossy().to_string(),
                        reason: "inconclusive link destination".to_string(),
                    }],
                ));
            }
            NonWakingPathStatus::Broken {
                first_leaf_link_target,
            } => {
                let fallback_target = if first_leaf_link_target.is_none()
                    && leaf_obs_before
                        .as_ref()
                        .and_then(|o| o.raw_link_target.as_ref())
                        .is_none()
                {
                    Some(std::fs::read_link(&leaf_resolved).map_err(|err| {
                        AppError::io(format!(
                            "Could not read link destination for '{}': {err}",
                            leaf_resolved.display()
                        ))
                    })?)
                } else {
                    None
                };
                let leaf_obs_after =
                    skill_identity::broken_link_leaf_observation_no_follow(&leaf_resolved);
                pair_broken_link_leaf_and_target(
                    leaf_obs_before,
                    leaf_obs_after,
                    first_leaf_link_target
                        .as_deref()
                        .or(fallback_target.as_deref()),
                )
                .ok_or_else(|| {
                    AppError::target_conflict(
                        format!(
                            "Refusing to remove '{}': could not verify stable physical identity of broken link '{}'",
                            entry.relative_path,
                            leaf_resolved.display()
                        ),
                        vec![TargetConflictDetail {
                            path: entry_path.to_string_lossy().to_string(),
                            reason: "leaf physical identity unavailable or changed during inspection"
                                .to_string(),
                        }],
                    )
                })?
            }
        };

    // Row-to-disk link_target binding (`CODEX-W8-W2-2`): recorded `entry.link_target`
    // MUST be present and match the current on-disk raw/cleaned link destination.
    let recorded_link_display = entry
        .link_target
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| ownership_classifier::clean_link_target_display(Path::new(s)));
    if recorded_link_display.as_deref() != Some(live_link_target.as_str()) {
        return Err(AppError::target_conflict(
            format!(
                "Refusing to remove '{}': on-disk link destination changed since entry was scanned; run `targets scan` first",
                entry.relative_path
            ),
            vec![TargetConflictDetail {
                path: entry_path.to_string_lossy().to_string(),
                reason: "link target changed since scan".to_string(),
            }],
        ));
    }

    // Row-to-disk scan-time physical identity binding (`CODEX-W8-W2-2`):
    // require a persisted `StoredBrokenLinkIdentity` AND mandatory (`Some`)
    // live OS physical identities for BOTH parent dir and leaf link, matching
    // every recorded field so a replacement link at the same path and same
    // destination cannot satisfy cleanup.
    let stored_identity = store
        .get_broken_link_identity(&entry.id)
        .map_err(AppError::db)?
        .ok_or_else(|| {
            AppError::target_conflict(
                format!(
                    "Refusing to remove '{}': entry is missing scan-time physical link identity; run `targets scan` first",
                    entry.relative_path
                ),
                vec![TargetConflictDetail {
                    path: entry_path.to_string_lossy().to_string(),
                    reason: "missing scan-time broken-link identity".to_string(),
                }],
            )
        })?;

    let Some(planned_parent_id) = skill_identity::physical_entry_id_no_follow(&parent_dir) else {
        return Err(AppError::target_conflict(
            format!(
                "Refusing to remove '{}': could not verify physical identity of parent directory '{}'",
                entry.relative_path,
                parent_dir.display()
            ),
            vec![TargetConflictDetail {
                path: entry_path.to_string_lossy().to_string(),
                reason: "parent physical identity unavailable".to_string(),
            }],
        ));
    };

    let planned_leaf_id = planned_leaf_obs.physical_id;
    let planned_leaf_fingerprint = planned_leaf_obs.leaf_fingerprint;
    let live_parent_id_str = skill_identity::format_physical_entry_id(planned_parent_id);
    let live_leaf_id_str = skill_identity::format_physical_entry_id(planned_leaf_id);
    let live_kind_str = broken_link_kind_str(planned_entry_kind);

    if live_parent_id_str != stored_identity.parent_physical_id
        || live_leaf_id_str != stored_identity.leaf_physical_id
        || !stored_identity
            .matches_leaf_timestamp_fingerprint(Some(planned_leaf_fingerprint.as_str()))
        || live_kind_str != stored_identity.entry_kind
        || entry.found_path != stored_identity.found_path
        || live_link_target != stored_identity.link_target
        || entry.link_target.as_deref() != Some(stored_identity.link_target.as_str())
    {
        return Err(AppError::target_conflict(
            format!(
                "Refusing to remove '{}': on-disk link identity no longer matches scanned entry; run `targets scan` first",
                entry.relative_path
            ),
            vec![TargetConflictDetail {
                path: entry_path.to_string_lossy().to_string(),
                reason: "broken link physical identity changed since scan".to_string(),
            }],
        ));
    }

    let fence = build_pointer_target_fence(
        &target,
        observed_epoch,
        &effective_root,
        &snapshot.tool_settings,
    );

    Ok(VerifiedBrokenLinkPlan {
        entry,
        target,
        effective_root,
        rel_path,
        entry_path,
        parent_dir,
        planned_parent_id,
        planned_leaf_id,
        planned_leaf_fingerprint,
        planned_entry_kind,
        live_link_target,
        stored_identity,
        fence,
    })
}

fn verify_quarantined_broken_link(
    quarantine_path: &Path,
    plan: &VerifiedBrokenLinkPlan,
) -> Result<(), String> {
    let Some(actual_parent) = quarantine_path
        .parent()
        .and_then(skill_identity::physical_entry_id_no_follow)
    else {
        return Err("parent directory identity unavailable during quarantine".to_string());
    };
    if actual_parent != plan.planned_parent_id {
        return Err("parent directory identity changed during quarantine".to_string());
    }

    let (q_resolved, q_kind) =
        match skill_identity::resolve_path_non_waking(quarantine_path, false, false) {
            NonWakingPathStatus::Resolved {
                resolved_path,
                entry_kind,
                ..
            } => (resolved_path, entry_kind),
            other => {
                return Err(format!("quarantined entry could not be inspected ({other:?})"));
            }
        };

    if !is_link_kind(q_kind) || q_kind != plan.planned_entry_kind {
        return Err(format!(
            "quarantined entry is no longer the expected link kind (expected {:?}, found {:?})",
            plan.planned_entry_kind, q_kind
        ));
    }

    let q_obs_before = skill_identity::broken_link_leaf_observation_no_follow(&q_resolved)
        .ok_or_else(|| "quarantined leaf identity unavailable after quarantine".to_string())?;
    if q_obs_before.physical_id != plan.planned_leaf_id {
        return Err("quarantined leaf identity no longer matches planned link".to_string());
    }
    if q_obs_before.leaf_fingerprint != plan.planned_leaf_fingerprint {
        return Err(
            "quarantined leaf timestamp/generation fingerprint no longer matches planned link"
                .to_string(),
        );
    }

    // Re-verify the quarantined link is STILL positively broken (relative targets
    // resolve identically because `quarantine_path` sits in the exact same parent dir)
    // and bracket the resolution with a second paired leaf observation (`CODEX-SMA9M-1`).
    let first_leaf_link_target =
        match skill_identity::resolve_path_non_waking(&q_resolved, true, false) {
            NonWakingPathStatus::Broken {
                first_leaf_link_target,
            } => first_leaf_link_target,
            NonWakingPathStatus::Resolved { .. } => {
                return Err("link destination was restored on disk before removal".to_string());
            }
            NonWakingPathStatus::UnavailableOffline { reason } => {
                return Err(format!("link destination became offline ({reason})"));
            }
            NonWakingPathStatus::HopLimitOrLoop { .. } => {
                return Err("link destination exceeded hop limit or looped".to_string());
            }
            NonWakingPathStatus::MissingTail { .. } => {
                return Err("link destination status became inconclusive".to_string());
            }
            NonWakingPathStatus::IoError(msg) => {
                return Err(format!(
                    "failed to re-verify quarantined link destination: {msg}"
                ));
            }
        };

    let fallback_target = if first_leaf_link_target.is_none()
        && q_obs_before.raw_link_target.is_none()
    {
        Some(
            std::fs::read_link(&q_resolved)
                .map_err(|err| format!("failed to read quarantined link target: {err}"))?,
        )
    } else {
        None
    };
    let q_obs_after = skill_identity::broken_link_leaf_observation_no_follow(&q_resolved);
    let Some((_, actual_link_display)) = pair_broken_link_leaf_and_target(
        Some(q_obs_before),
        q_obs_after,
        first_leaf_link_target
            .as_deref()
            .or(fallback_target.as_deref()),
    ) else {
        return Err("quarantined leaf identity or target changed during verification".to_string());
    };
    if actual_link_display != plan.live_link_target {
        return Err(format!(
            "quarantined link destination changed ('{}' != '{}')",
            actual_link_display, plan.live_link_target
        ));
    }

    Ok(())
}

fn rollback_quarantined_entry(quarantine_path: &Path, original_path: &Path) -> Result<(), String> {
    match sync_engine::rename_noreplace(quarantine_path, original_path) {
        Ok(()) => Ok(()),
        Err(err) => Err(format!(
            "original path '{}' could not be restored ({err}); quarantined entry preserved at '{}'",
            original_path.display(),
            quarantine_path.display()
        )),
    }
}

fn unlink_verified_quarantined_link(
    quarantine_path: &Path,
    verified_kind: EntryKind,
) -> Result<(), AppError> {
    if !is_link_kind(verified_kind) {
        return Err(AppError::target_conflict(
            format!(
                "Refusing to unlink '{}': entry is not a symlink or junction",
                quarantine_path.display()
            ),
            vec![TargetConflictDetail {
                path: quarantine_path.to_string_lossy().to_string(),
                reason: "not a link".to_string(),
            }],
        ));
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

        let meta = std::fs::symlink_metadata(quarantine_path).map_err(|err| {
            AppError::io(format!(
                "Failed to inspect quarantined link '{}': {err}",
                quarantine_path.display()
            ))
        })?;
        let attrs = meta.file_attributes();
        if (attrs & FILE_ATTRIBUTE_REPARSE_POINT) == 0 {
            return Err(AppError::target_conflict(
                format!(
                    "Refusing to unlink '{}': quarantined entry is not a reparse point",
                    quarantine_path.display()
                ),
                vec![TargetConflictDetail {
                    path: quarantine_path.to_string_lossy().to_string(),
                    reason: "quarantined entry is not a reparse point".to_string(),
                }],
            ));
        }
        let is_dir_reparse = (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0;
        let remove_res = if verified_kind == EntryKind::Junction || is_dir_reparse {
            std::fs::remove_dir(quarantine_path)
        } else {
            std::fs::remove_file(quarantine_path)
        };
        remove_res.map_err(|err| {
            AppError::io(format!(
                "Failed to unlink quarantined broken link '{}': {err}",
                quarantine_path.display()
            ))
        })
    }
    #[cfg(not(windows))]
    {
        let meta = std::fs::symlink_metadata(quarantine_path).map_err(|err| {
            AppError::io(format!(
                "Failed to inspect quarantined link '{}': {err}",
                quarantine_path.display()
            ))
        })?;
        if !meta.file_type().is_symlink() {
            return Err(AppError::target_conflict(
                format!(
                    "Refusing to unlink '{}': quarantined entry is not a symlink",
                    quarantine_path.display()
                ),
                vec![TargetConflictDetail {
                    path: quarantine_path.to_string_lossy().to_string(),
                    reason: "quarantined entry is not a symlink".to_string(),
                }],
            ));
        }
        std::fs::remove_file(quarantine_path).map_err(|err| {
            AppError::io(format!(
                "Failed to unlink quarantined broken link '{}': {err}",
                quarantine_path.display()
            ))
        })
    }
}

fn prune_empty_category_parents(root: &Path, removed_entry: &Path) -> Vec<String> {
    let Some(canon_root) = skill_identity::canonicalize_dir_non_waking(root) else {
        return Vec::new();
    };
    let mut pruned = Vec::new();
    let mut cursor = removed_entry.parent();
    while let Some(dir) = cursor {
        let Some(canon_dir) = skill_identity::canonicalize_dir_non_waking(dir) else {
            break;
        };
        if canon_dir == canon_root || !canon_dir.starts_with(&canon_root) {
            break;
        }
        if !matches!(
            skill_identity::resolve_path_non_waking(dir, false, false),
            NonWakingPathStatus::Resolved {
                entry_kind: EntryKind::Other,
                is_dir: true,
                ..
            }
        ) {
            break;
        }
        if std::fs::remove_dir(dir).is_ok() {
            pruned.push(dir.to_string_lossy().to_string());
            cursor = dir.parent();
        } else {
            break;
        }
    }
    pruned
}

/// Fail-closed removal of one verified unmanaged dangling symlink or junction
/// (`OwnershipClass::BrokenLink`, Decision 3 / Plan §4.5).
///
/// Re-verifies under `TargetMutationLock` (`RepoLock` -> sorted target leases),
/// row-to-disk placement + link-target identity checks, atomic same-parent
/// quarantine (`rename_noreplace`) + post-quarantine re-verification + rollback,
/// and CAS-fenced SQLite deletion before unlinking the quarantined link using
/// kind-exact removal (`CODEX-W8-W2-1`, `CODEX-W8-W2-2`, `AGY-W8-W2-6`).
pub fn remove_broken_link_entry_internal(
    store: &SkillStore,
    entry_id: &str,
    dry_run: bool,
) -> Result<RemoveBrokenLinkOutcomeDto, AppError> {
    hermes_profiles::with_wsl_probe_pass(|| {
        remove_broken_link_entry_internal_in_pass(store, entry_id, dry_run)
    })
}

fn remove_broken_link_entry_internal_in_pass(
    store: &SkillStore,
    entry_id: &str,
    dry_run: bool,
) -> Result<RemoveBrokenLinkOutcomeDto, AppError> {
    if dry_run {
        let plan = skill_identity::with_physical_path_cache(|| {
            validate_broken_link_removal_plan(store, entry_id)
        })?;
        return Ok(RemoveBrokenLinkOutcomeDto {
            ok: true,
            dry_run: true,
            entry_id: plan.entry.id,
            target_id: plan.target.id,
            target_display_name: plan.target.display_name,
            relative_path: plan.rel_path,
            path: plan.entry_path.to_string_lossy().to_string(),
            link_target: Some(plan.live_link_target),
            removed_from_disk: true,
            db_entry_removed: true,
            pruned_parent_dirs: Vec::new(),
        });
    }

    // Acquire `TargetMutationLock` covering the target and all physical-root siblings,
    // reloading inside the lock if the sharing set changed concurrently.
    let (_lock, plan) = {
        let mut acquired = None;
        for _ in 0..4 {
            let preview_entry = store
                .get_target_entry(entry_id)
                .map_err(AppError::db)?
                .ok_or_else(|| AppError::not_found(format!("Inbox entry not found: {entry_id}")))?;
            let preview_snap = store
                .snapshot_deployment_targets_with_epochs(&preview_entry.target_id)
                .map_err(AppError::db)?;
            let (preview_target, _) = preview_snap.primary.ok_or_else(|| {
                AppError::not_found(format!(
                    "Deployment target not found: {}",
                    preview_entry.target_id
                ))
            })?;
            let lock_ids = collect_root_sharing_target_ids(
                &preview_snap.tool_settings,
                &preview_target,
                &preview_snap.all_targets_with_epochs,
            );
            let lock = target_sync::TargetMutationLock::acquire_many(
                lock_ids.clone(),
                "remove broken link entry",
            )
            .map_err(|err| AppError::io(format!("{err:#}")))?;

            let (plan, reload_ids) = skill_identity::with_fresh_physical_path_cache(|| {
                let plan = validate_broken_link_removal_plan(store, entry_id)?;
                let reload_snap = store
                    .snapshot_deployment_targets_with_epochs(&plan.target.id)
                    .map_err(AppError::db)?;
                let reload_ids = collect_root_sharing_target_ids(
                    &reload_snap.tool_settings,
                    &plan.target,
                    &reload_snap.all_targets_with_epochs,
                );
                Ok::<_, AppError>((plan, reload_ids))
            })?;
            let held: HashSet<&str> = lock_ids.iter().map(String::as_str).collect();
            if reload_ids.iter().all(|id| held.contains(id.as_str())) {
                acquired = Some((lock, plan));
                break;
            }
            drop(lock);
        }
        acquired.ok_or_else(|| {
            AppError::io(format!(
                "Target for entry '{entry_id}' changed concurrently too many times while acquiring lock; retry"
            ))
        })?
    };

    // Pre-disk CAS check: ensure target epoch and entry row didn't drift before quarantine.
    let pre_cas = store
        .in_read_transaction(|conn| verify_pointer_target_fences_in_conn(conn, &[plan.fence.clone()]))
        .map_err(AppError::db)?;
    if let Err(reason) = pre_cas {
        return Err(AppError::target_conflict(
            reason.clone(),
            vec![TargetConflictDetail {
                path: plan.entry_path.to_string_lossy().to_string(),
                reason,
            }],
        ));
    }

    // 1. Atomic sibling quarantine in the same validated parent directory (`CODEX-W8-W2-2`).
    file_watcher::mute_self_writes(&plan.entry_path);
    #[cfg(test)]
    invoke_before_broken_link_quarantine_hook(&plan.entry_path);

    let quarantine_name = format!(".sm-broken-unlink-{}", uuid::Uuid::new_v4());
    let quarantine_path = plan.parent_dir.join(quarantine_name);
    file_watcher::mute_self_writes(&quarantine_path);
    sync_engine::rename_noreplace(&plan.entry_path, &quarantine_path).map_err(|err| {
        AppError::target_conflict(
            format!(
                "Could not quarantine broken link '{}': {err}",
                plan.entry_path.display()
            ),
            vec![TargetConflictDetail {
                path: plan.entry_path.to_string_lossy().to_string(),
                reason: err.to_string(),
            }],
        )
    })?;

    // 2. Re-inspect the quarantined sibling BEFORE touching SQLite or deleting anything.
    if let Err(mismatch_reason) = verify_quarantined_broken_link(&quarantine_path, &plan) {
        let full_reason = match rollback_quarantined_entry(&quarantine_path, &plan.entry_path) {
            Ok(()) => format!(
                "Refusing to remove '{}': {mismatch_reason}; restored entry on disk",
                plan.entry.relative_path
            ),
            Err(rollback_note) => format!(
                "Refusing to remove '{}': {mismatch_reason}; {rollback_note}",
                plan.entry.relative_path
            ),
        };
        return Err(AppError::target_conflict(
            full_reason.clone(),
            vec![TargetConflictDetail {
                path: plan.entry_path.to_string_lossy().to_string(),
                reason: full_reason,
            }],
        ));
    }

    // 3. Commit SQLite deletion with fence + row-identity + scan-time identity
    //    re-verification; rollback quarantine on failure.
    enum DeleteTxOutcome {
        Deleted {
            removed: bool,
            prev_explicit_disposition: Option<UserDisposition>,
        },
        Conflict(String),
    }
    let tx_res = store.in_write_transaction(|conn| {
        if let Err(reason) = verify_pointer_target_fences_in_conn(conn, &[plan.fence.clone()])? {
            return Ok(DeleteTxOutcome::Conflict(reason));
        }
        let current_row: Option<(String, String, Option<String>)> = conn
            .query_row(
                "SELECT found_path, ownership_class, link_target FROM target_entries WHERE id = ?1",
                params![plan.entry.id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let Some((live_found_path, live_class, live_link_target)) = current_row else {
            return Ok(DeleteTxOutcome::Conflict(format!(
                "Entry '{}' was removed concurrently before commit",
                plan.entry.id
            )));
        };
        if live_found_path != plan.entry.found_path
            || live_class != OwnershipClass::BrokenLink.as_str()
            || live_link_target != plan.entry.link_target
        {
            return Ok(DeleteTxOutcome::Conflict(format!(
                "Entry '{}' changed concurrently before commit; re-scan target",
                plan.entry.id
            )));
        }
        let stored_identities = target_registry::read_broken_link_identities_in_conn(conn)?;
        if stored_identities.get(&plan.entry.id) != Some(&plan.stored_identity) {
            return Ok(DeleteTxOutcome::Conflict(format!(
                "Scan-time identity for '{}' changed concurrently before commit; re-scan target",
                plan.entry.id
            )));
        }
        let prev_explicit_disposition =
            target_registry::read_explicit_entry_dispositions_in_conn(conn)?
                .get(&plan.entry.id)
                .and_then(|raw| UserDisposition::parse(raw).ok());
        let deleted = target_registry::delete_target_entry_in_conn(conn, &plan.entry.id)?;
        Ok(DeleteTxOutcome::Deleted {
            removed: deleted,
            prev_explicit_disposition,
        })
    });

    let (db_entry_removed, prev_explicit_disposition) = match tx_res {
        Ok(DeleteTxOutcome::Deleted {
            removed,
            prev_explicit_disposition,
        }) => (removed, prev_explicit_disposition),
        Ok(DeleteTxOutcome::Conflict(reason)) => {
            let full_reason = match rollback_quarantined_entry(&quarantine_path, &plan.entry_path) {
                Ok(()) => format!("{reason}; restored entry on disk"),
                Err(rollback_note) => format!("{reason}; {rollback_note}"),
            };
            return Err(AppError::target_conflict(
                full_reason.clone(),
                vec![TargetConflictDetail {
                    path: plan.entry_path.to_string_lossy().to_string(),
                    reason: full_reason,
                }],
            ));
        }
        Err(db_err) => {
            let rollback_note = rollback_quarantined_entry(&quarantine_path, &plan.entry_path)
                .err()
                .map(|note| format!(" ({note})"))
                .unwrap_or_default();
            return Err(AppError::db(anyhow::anyhow!("{db_err}{rollback_note}")));
        }
    };

    // 4. Only AFTER SQLite commits, unlink the quarantined link using kind-exact
    //    removal, restoring disk + DB (or reporting preserved quarantine path) on failure.
    finalize_broken_link_unlink_with_recovery(
        store,
        &plan,
        &quarantine_path,
        prev_explicit_disposition,
        unlink_verified_quarantined_link,
    )?;
    let pruned_parent_dirs =
        prune_empty_category_parents(Path::new(&plan.effective_root), &plan.entry_path);

    Ok(RemoveBrokenLinkOutcomeDto {
        ok: true,
        dry_run: false,
        entry_id: plan.entry.id,
        target_id: plan.target.id,
        target_display_name: plan.target.display_name,
        relative_path: plan.rel_path,
        path: plan.entry_path.to_string_lossy().to_string(),
        link_target: Some(plan.live_link_target),
        removed_from_disk: true,
        db_entry_removed,
        pruned_parent_dirs,
    })
}

fn restore_deleted_broken_link_record_in_db(
    store: &SkillStore,
    entry: &TargetEntryRecord,
    stored_identity: &StoredBrokenLinkIdentity,
    prev_explicit_disposition: Option<UserDisposition>,
) -> anyhow::Result<()> {
    store.in_write_transaction(|conn| {
        let normalized_rel = target_registry::normalize_relative_path(&entry.relative_path);
        conn.execute(
            "INSERT INTO target_entries (
                id, target_id, relative_path, found_path, frontmatter_name, fingerprint,
                ownership_class, matched_skill_id, user_disposition, owner_hint, link_target,
                first_seen_at, last_seen_at
             )
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
             ON CONFLICT(id) DO UPDATE SET
                found_path = excluded.found_path,
                ownership_class = excluded.ownership_class,
                user_disposition = excluded.user_disposition,
                owner_hint = excluded.owner_hint,
                link_target = excluded.link_target,
                last_seen_at = excluded.last_seen_at",
            params![
                entry.id,
                entry.target_id,
                normalized_rel,
                entry.found_path,
                entry.frontmatter_name,
                entry.fingerprint,
                entry.ownership_class.as_str(),
                entry.matched_skill_id,
                entry.user_disposition.as_str(),
                entry.owner_hint,
                entry.link_target,
                entry.first_seen_at,
                entry.last_seen_at,
            ],
        )?;
        target_registry::upsert_broken_link_identity_in_conn(conn, &entry.id, stored_identity)?;
        if let Some(disposition) = prev_explicit_disposition {
            target_registry::record_explicit_entry_disposition_in_conn(
                conn,
                &entry.id,
                disposition,
            )?;
        }
        target_registry::bump_target_mutation_epoch_in_conn(conn, &entry.target_id)?;
        Ok(())
    })
}

fn finalize_broken_link_unlink_with_recovery<F>(
    store: &SkillStore,
    plan: &VerifiedBrokenLinkPlan,
    quarantine_path: &Path,
    prev_explicit_disposition: Option<UserDisposition>,
    unlink_fn: F,
) -> Result<(), AppError>
where
    F: FnOnce(&Path, EntryKind) -> Result<(), AppError>,
{
    match unlink_fn(quarantine_path, plan.planned_entry_kind) {
        Ok(()) => Ok(()),
        Err(unlink_err) => {
            match sync_engine::rename_noreplace(quarantine_path, &plan.entry_path) {
                Ok(()) => {
                    let db_note = match restore_deleted_broken_link_record_in_db(
                        store,
                        &plan.entry,
                        &plan.stored_identity,
                        prev_explicit_disposition,
                    ) {
                        Ok(()) => "restored link on disk and rolled back database record".to_string(),
                        Err(db_err) => format!(
                            "restored link on disk, but failed to restore database record ({db_err}); run `targets scan`"
                        ),
                    };
                    Err(AppError::io(format!(
                        "unlink failed ({unlink_err}); {db_note}"
                    )))
                }
                Err(rename_err) => Err(AppError::io(format!(
                    "unlink failed ({unlink_err}); could not restore '{}' ({rename_err}); quarantined link preserved for recovery at {}",
                    plan.entry_path.display(),
                    quarantine_path.display()
                ))),
            }
        }
    }
}

// ── deterministic test hooks for scan & adopt races ──

#[cfg(test)]
type AfterRootCheckHookFn = Box<dyn FnMut(&Path)>;
#[cfg(test)]
type AfterScanWalkHookFn = Box<dyn FnMut(&str)>;
#[cfg(test)]
type AfterAdoptStageHookFn = Box<dyn FnMut(&Path, &Path)>;

#[cfg(test)]
thread_local! {
    static AFTER_ROOT_CHECK_HOOK: std::cell::RefCell<Option<AfterRootCheckHookFn>> =
        const { std::cell::RefCell::new(None) };
    static AFTER_SCAN_WALK_HOOK: std::cell::RefCell<Option<AfterScanWalkHookFn>> =
        const { std::cell::RefCell::new(None) };
    static BEFORE_POST_SCAN_RECONCILE_HOOK: std::cell::RefCell<Option<AfterScanWalkHookFn>> =
        const { std::cell::RefCell::new(None) };
    static BEFORE_BROKEN_LINK_QUARANTINE_HOOK: std::cell::RefCell<Option<AfterRootCheckHookFn>> =
        const { std::cell::RefCell::new(None) };
    static AFTER_ADOPT_STAGE_HOOK: std::cell::RefCell<Option<AfterAdoptStageHookFn>> =
        const { std::cell::RefCell::new(None) };
    static AFTER_ADOPT_LINK_PUBLISHED_HOOK: std::cell::RefCell<Option<AfterAdoptStageHookFn>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
struct AfterRootCheckHookGuard(());

#[cfg(test)]
fn on_after_root_check(hook: impl FnMut(&Path) + 'static) -> AfterRootCheckHookGuard {
    AFTER_ROOT_CHECK_HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    AfterRootCheckHookGuard(())
}

#[cfg(test)]
impl Drop for AfterRootCheckHookGuard {
    fn drop(&mut self) {
        AFTER_ROOT_CHECK_HOOK.with(|slot| *slot.borrow_mut() = None);
    }
}

#[cfg(test)]
fn invoke_after_root_check_hook(skills_root: &Path) {
    AFTER_ROOT_CHECK_HOOK.with(|slot| {
        if let Some(hook) = slot.borrow_mut().as_mut() {
            hook(skills_root);
        }
    });
}

#[cfg(test)]
struct AfterScanWalkHookGuard(());

#[cfg(test)]
fn on_after_scan_walk(hook: impl FnMut(&str) + 'static) -> AfterScanWalkHookGuard {
    AFTER_SCAN_WALK_HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    AfterScanWalkHookGuard(())
}

#[cfg(test)]
impl Drop for AfterScanWalkHookGuard {
    fn drop(&mut self) {
        AFTER_SCAN_WALK_HOOK.with(|slot| *slot.borrow_mut() = None);
    }
}

#[cfg(test)]
fn invoke_after_scan_walk_hook(target_id: &str) {
    let maybe_hook = AFTER_SCAN_WALK_HOOK.with(|slot| slot.borrow_mut().take());
    if let Some(mut hook) = maybe_hook {
        hook(target_id);
        AFTER_SCAN_WALK_HOOK.with(|slot| *slot.borrow_mut() = Some(hook));
    }
}

#[cfg(test)]
struct BeforePostScanReconcileHookGuard(());

#[cfg(test)]
fn on_before_post_scan_reconcile(
    hook: impl FnMut(&str) + 'static,
) -> BeforePostScanReconcileHookGuard {
    BEFORE_POST_SCAN_RECONCILE_HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    BeforePostScanReconcileHookGuard(())
}

#[cfg(test)]
impl Drop for BeforePostScanReconcileHookGuard {
    fn drop(&mut self) {
        BEFORE_POST_SCAN_RECONCILE_HOOK.with(|slot| *slot.borrow_mut() = None);
    }
}

#[cfg(test)]
fn invoke_before_post_scan_reconcile_hook(target_id: &str) {
    let maybe_hook = BEFORE_POST_SCAN_RECONCILE_HOOK.with(|slot| slot.borrow_mut().take());
    if let Some(mut hook) = maybe_hook {
        hook(target_id);
        BEFORE_POST_SCAN_RECONCILE_HOOK.with(|slot| *slot.borrow_mut() = Some(hook));
    }
}

#[cfg(test)]
struct BeforeBrokenLinkQuarantineHookGuard(());

#[cfg(test)]
fn on_before_broken_link_quarantine(
    hook: impl FnMut(&Path) + 'static,
) -> BeforeBrokenLinkQuarantineHookGuard {
    BEFORE_BROKEN_LINK_QUARANTINE_HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    BeforeBrokenLinkQuarantineHookGuard(())
}

#[cfg(test)]
impl Drop for BeforeBrokenLinkQuarantineHookGuard {
    fn drop(&mut self) {
        BEFORE_BROKEN_LINK_QUARANTINE_HOOK.with(|slot| *slot.borrow_mut() = None);
    }
}

#[cfg(test)]
fn invoke_before_broken_link_quarantine_hook(entry_path: &Path) {
    let maybe_hook = BEFORE_BROKEN_LINK_QUARANTINE_HOOK.with(|slot| slot.borrow_mut().take());
    if let Some(mut hook) = maybe_hook {
        hook(entry_path);
        BEFORE_BROKEN_LINK_QUARANTINE_HOOK.with(|slot| *slot.borrow_mut() = Some(hook));
    }
}

#[cfg(test)]
struct AfterAdoptStageHookGuard(());

#[cfg(test)]
fn on_after_adopt_stage(hook: impl FnMut(&Path, &Path) + 'static) -> AfterAdoptStageHookGuard {
    AFTER_ADOPT_STAGE_HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    AfterAdoptStageHookGuard(())
}

#[cfg(test)]
impl Drop for AfterAdoptStageHookGuard {
    fn drop(&mut self) {
        AFTER_ADOPT_STAGE_HOOK.with(|slot| *slot.borrow_mut() = None);
    }
}

#[cfg(test)]
fn invoke_after_adopt_stage_hook(source_path: &Path, central_path: &Path) {
    AFTER_ADOPT_STAGE_HOOK.with(|slot| {
        if let Some(hook) = slot.borrow_mut().as_mut() {
            hook(source_path, central_path);
        }
    });
}

#[cfg(test)]
struct AfterAdoptLinkPublishedHookGuard(());

#[cfg(test)]
fn on_after_adopt_link_published(
    hook: impl FnMut(&Path, &Path) + 'static,
) -> AfterAdoptLinkPublishedHookGuard {
    AFTER_ADOPT_LINK_PUBLISHED_HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    AfterAdoptLinkPublishedHookGuard(())
}

#[cfg(test)]
impl Drop for AfterAdoptLinkPublishedHookGuard {
    fn drop(&mut self) {
        AFTER_ADOPT_LINK_PUBLISHED_HOOK.with(|slot| *slot.borrow_mut() = None);
    }
}

#[cfg(test)]
fn invoke_after_adopt_link_published_hook(source_path: &Path, central_path: &Path) {
    AFTER_ADOPT_LINK_PUBLISHED_HOOK.with(|slot| {
        if let Some(hook) = slot.borrow_mut().as_mut() {
            hook(source_path, central_path);
        }
    });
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
pub async fn bind_diverged_inbox_entry_as_copy(
    entry_id: String,
    store: State<'_, Arc<SkillStore>>,
) -> Result<target_sync::DeploymentSyncStatus, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        bind_diverged_inbox_entry_as_copy_internal(&store, &entry_id)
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

#[tauri::command]
pub async fn reconcile_global_deployment_pointers(
    target_id: Option<String>,
    dry_run: Option<bool>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<PointerReconcileReportDto, AppError> {
    let store = store.inner().clone();
    let dry_run = dry_run.unwrap_or(false);
    tauri::async_runtime::spawn_blocking(move || {
        reconcile_global_deployment_pointers_internal(&store, target_id.as_deref(), dry_run)
    })
    .await?
}

#[tauri::command]
pub async fn remove_broken_link_entry(
    entry_id: String,
    dry_run: Option<bool>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<RemoveBrokenLinkOutcomeDto, AppError> {
    let store = store.inner().clone();
    let dry_run = dry_run.unwrap_or(false);
    tauri::async_runtime::spawn_blocking(move || {
        remove_broken_link_entry_internal(&store, &entry_id, dry_run)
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
                owner_hint: None,
                link_target: None,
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
                owner_hint: None,
                link_target: None,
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

        let merged = crate::core::target_sync::merge_with_target(
            &store,
            &deployment_id,
            None,
            None,
            false,
        )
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

    // ── Stage 1B Round 1 Regression Tests ──

    #[test]
    fn r1b_linked_adopt_sqlite_failure_on_deployments_and_target_entries_restores_disk_and_retries() {
        let scratch = Scratch::new();
        central_repo::ensure_central_repo(false).unwrap();
        let db_path = scratch.path().join("adopt-rollback.db");
        let store = SkillStore::new(&db_path).unwrap();

        let hermes_root = scratch.path().join("hermes-skills");
        let skill_dir = hermes_root.join("ops/safe-skill");
        write_skill(&skill_dir, "safe-skill", "# precious user instructions");
        fs::write(skill_dir.join(".gitignore"), "*.local\nsecret.txt\n").unwrap();
        let orig_skill_md = fs::read_to_string(skill_dir.join("SKILL.md")).unwrap();
        let orig_gitignore = fs::read_to_string(skill_dir.join(".gitignore")).unwrap();

        let target = register_agent_instance_target_internal(
            &store,
            "hermes",
            "profile:rollback",
            "Hermes (rollback)",
            &hermes_root.to_string_lossy(),
            true,
            Some("symlink".to_string()),
        )
        .unwrap();
        scan_deployment_target_internal(&store, &target.id).unwrap();
        let entry = store
            .list_target_entries(Some(&target.id))
            .unwrap()
            .into_iter()
            .find(|e| e.relative_path == "ops/safe-skill")
            .unwrap();

        // 1. Fail on `BEFORE INSERT ON deployments` (`AGY-W2-1`, `CODEX-W2-1`).
        store
            .in_write_transaction(|conn| {
                conn.execute_batch(
                    "CREATE TRIGGER fail_dep_insert
                     BEFORE INSERT ON deployments
                     BEGIN
                         SELECT RAISE(ABORT, 'injected deployments insert failure');
                     END;",
                )
            })
            .unwrap();

        let err1 = adopt_target_entry_internal(&store, &entry.id, None, Some(true), false)
            .expect_err("adopt must fail when deployments insert aborts");
        assert!(err1.message.contains("injected deployments insert failure"));
        assert_eq!(
            sync_engine::entry_kind(&skill_dir).unwrap(),
            EntryKind::Other,
            "source_path must be restored as a real directory, not a dangling symlink"
        );
        assert_eq!(fs::read_to_string(skill_dir.join("SKILL.md")).unwrap(), orig_skill_md);
        assert_eq!(fs::read_to_string(skill_dir.join(".gitignore")).unwrap(), orig_gitignore);
        assert!(!central_repo::skills_dir().join("safe-skill").exists());
        assert!(store.get_all_skills().unwrap().is_empty());
        assert!(store.list_deployments_for_target(&target.id).unwrap().is_empty());
        assert!(store.get_target_entry(&entry.id).unwrap().is_some());

        store
            .in_write_transaction(|conn| conn.execute_batch("DROP TRIGGER fail_dep_insert;"))
            .unwrap();

        // 2. Fail on `BEFORE DELETE ON target_entries` (`CODEX-W2-1`).
        store
            .in_write_transaction(|conn| {
                conn.execute_batch(
                    "CREATE TRIGGER fail_entry_delete
                     BEFORE DELETE ON target_entries
                     BEGIN
                         SELECT RAISE(ABORT, 'injected target_entries delete failure');
                     END;",
                )
            })
            .unwrap();

        let err2 = adopt_target_entry_internal(&store, &entry.id, None, Some(true), false)
            .expect_err("adopt must fail when target_entries delete aborts");
        assert!(err2.message.contains("injected target_entries delete failure"));
        assert_eq!(
            sync_engine::entry_kind(&skill_dir).unwrap(),
            EntryKind::Other,
            "source_path must be restored as a real directory on target_entries delete failure"
        );
        assert_eq!(fs::read_to_string(skill_dir.join("SKILL.md")).unwrap(), orig_skill_md);
        assert_eq!(fs::read_to_string(skill_dir.join(".gitignore")).unwrap(), orig_gitignore);
        assert!(!central_repo::skills_dir().join("safe-skill").exists());
        assert!(store.get_all_skills().unwrap().is_empty());
        assert!(store.list_deployments_for_target(&target.id).unwrap().is_empty());
        assert!(store.get_target_entry(&entry.id).unwrap().is_some());

        // 3. Drop trigger -> immediate retry succeeds cleanly!
        store
            .in_write_transaction(|conn| conn.execute_batch("DROP TRIGGER fail_entry_delete;"))
            .unwrap();

        let ok = adopt_target_entry_internal(&store, &entry.id, None, Some(true), false).unwrap();
        assert!(matches!(ok.binding_mode.as_str(), "symlink" | "junction"));
        assert!(matches!(
            sync_engine::entry_kind(&skill_dir).unwrap(),
            EntryKind::Symlink | EntryKind::Junction
        ));
        assert_eq!(fs::read_to_string(skill_dir.join("SKILL.md")).unwrap(), orig_skill_md);
        assert_eq!(fs::read_to_string(skill_dir.join(".gitignore")).unwrap(), orig_gitignore);
        assert!(store.get_target_entry(&entry.id).unwrap().is_none());
        assert_eq!(store.list_deployments_for_target(&target.id).unwrap().len(), 1);
    }

    #[test]
    fn r1b_adopt_concurrent_gitignore_edit_aborts_cleanly_for_both_link_and_copy() {
        let scratch = Scratch::new();
        central_repo::ensure_central_repo(false).unwrap();
        let db_path = scratch.path().join("adopt-gitignore-race.db");
        let store = SkillStore::new(&db_path).unwrap();

        let hermes_root = scratch.path().join("hermes-skills");
        let link_skill = hermes_root.join("race-link");
        write_skill(&link_skill, "race-link", "# body");
        fs::write(link_skill.join(".gitignore"), "a.tmp\n").unwrap();

        let copy_skill = hermes_root.join("race-copy");
        write_skill(&copy_skill, "race-copy", "# body");
        fs::write(copy_skill.join(".gitignore"), "b.tmp\n").unwrap();

        let target = register_agent_instance_target_internal(
            &store,
            "hermes",
            "profile:race",
            "Hermes (race)",
            &hermes_root.to_string_lossy(),
            true,
            Some("copy".to_string()),
        )
        .unwrap();
        scan_deployment_target_internal(&store, &target.id).unwrap();
        let entries = store.list_target_entries(Some(&target.id)).unwrap();
        let link_entry = entries
            .iter()
            .find(|e| e.relative_path == "race-link")
            .unwrap();
        let copy_entry = entries
            .iter()
            .find(|e| e.relative_path == "race-copy")
            .unwrap();

        // 1. Linked adopt: concurrent `.gitignore`-only edit caught by set-aside FullInventory check.
        {
            let _hook = on_after_adopt_stage(|src, _central| {
                fs::write(src.join(".gitignore"), "a.tmp\nnew-secret.env\n").unwrap();
            });
            let err = adopt_target_entry_internal(&store, &link_entry.id, None, Some(true), false)
                .expect_err("linked adopt must abort on concurrent .gitignore edit");
            assert!(err.message.contains("changed externally"));
        }
        assert_eq!(sync_engine::entry_kind(&link_skill).unwrap(), EntryKind::Other);
        assert_eq!(
            fs::read_to_string(link_skill.join(".gitignore")).unwrap(),
            "a.tmp\nnew-secret.env\n"
        );
        assert!(!central_repo::skills_dir().join("race-link").exists());

        // 2. Copy adopt: concurrent `.gitignore`-only edit caught before pinning base tree.
        {
            let _hook = on_after_adopt_stage(|src, _central| {
                fs::write(src.join(".gitignore"), "b.tmp\nadded-rule.env\n").unwrap();
            });
            let err = adopt_target_entry_internal(&store, &copy_entry.id, None, Some(false), false)
                .expect_err("copy adopt must abort on concurrent .gitignore edit");
            assert!(err.message.contains("changed while staging"));
        }
        assert_eq!(
            fs::read_to_string(copy_skill.join(".gitignore")).unwrap(),
            "b.tmp\nadded-rule.env\n"
        );
        assert!(!central_repo::skills_dir().join("race-copy").exists());
        assert!(store.get_all_skills().unwrap().is_empty());
    }

    #[test]
    fn r1b_adopt_rejects_case_insensitive_git_junction_ancestor_and_missing_expected_path() {
        let scratch = Scratch::new();
        central_repo::ensure_central_repo(false).unwrap();
        let db_path = scratch.path().join("adopt-containment.db");
        let store = SkillStore::new(&db_path).unwrap();

        let root = scratch.path().join("hermes-skills");
        // 1. Uppercase `.GIT` directory inside source skill (`AGY-W2-9`).
        let upper_git = root.join("upper-git-skill");
        write_skill(&upper_git, "upper-git-skill", "# body");
        fs::create_dir_all(upper_git.join(".GIT")).unwrap();

        // 2. Intermediate symlink/junction ancestor (`AGY-W2-9`).
        let real_cat = scratch.path().join("external-cat");
        let aliased_skill = real_cat.join("aliased-skill");
        write_skill(&aliased_skill, "aliased-skill", "# aliased");
        fs::create_dir_all(&root).unwrap();
        let link_cat = root.join("linked-cat");
        create_link_dir(&real_cat, &link_cat);

        // 3. Mismatched `expected_path` vs `found_path` where `expected_path` does not exist.
        let real_other = root.join("real-other");
        write_skill(&real_other, "real-other", "# real other");

        let target = register_agent_instance_target_internal(
            &store,
            "hermes",
            "profile:contain",
            "Hermes (contain)",
            &root.to_string_lossy(),
            true,
            Some("copy".to_string()),
        )
        .unwrap();
        scan_deployment_target_internal(&store, &target.id).unwrap();

        let git_entry = store
            .list_target_entries(Some(&target.id))
            .unwrap()
            .into_iter()
            .find(|e| e.relative_path == "upper-git-skill")
            .unwrap();
        assert!(adopt_target_entry_internal(&store, &git_entry.id, None, None, true).is_err());
        assert!(adopt_target_entry_internal(&store, &git_entry.id, None, None, false).is_err());

        // Manually insert an entry pointing beneath the symlink/junction ancestor.
        let anc_entry = store
            .upsert_target_entry(&TargetEntryRecord {
                id: "entry-anc-1".to_string(),
                target_id: target.id.clone(),
                relative_path: "linked-cat/aliased-skill".to_string(),
                found_path: link_cat.join("aliased-skill").to_string_lossy().to_string(),
                frontmatter_name: Some("aliased-skill".to_string()),
                fingerprint: None,
                ownership_class: OwnershipClass::AgentAuthored,
                matched_skill_id: None,
                user_disposition: UserDisposition::Inbox,
                owner_hint: None,
                link_target: None,
                first_seen_at: 1,
                last_seen_at: 1,
            })
            .unwrap();
        let anc_err = adopt_target_entry_internal(&store, &anc_entry.id, None, None, true)
            .expect_err("symlink/junction ancestor must be rejected");
        assert!(
            anc_err.message.contains("symlink or junction"),
            "unexpected error: {}",
            anc_err.message
        );

        // Manually insert an entry whose `relative_path` does not exist at `expected_path`
        // while `found_path` points at a different real directory inside `root`.
        let mismatch_entry = store
            .upsert_target_entry(&TargetEntryRecord {
                id: "entry-mismatch-1".to_string(),
                target_id: target.id.clone(),
                relative_path: "nonexistent-rel".to_string(),
                found_path: real_other.to_string_lossy().to_string(),
                frontmatter_name: Some("real-other".to_string()),
                fingerprint: None,
                ownership_class: OwnershipClass::AgentAuthored,
                matched_skill_id: None,
                user_disposition: UserDisposition::Inbox,
                owner_hint: None,
                link_target: None,
                first_seen_at: 1,
                last_seen_at: 1,
            })
            .unwrap();
        let mis_err = adopt_target_entry_internal(&store, &mismatch_entry.id, None, None, true)
            .expect_err("unresolvable expected_path must NOT be soft-skipped");
        assert!(
            mis_err.message.contains("cannot be resolved"),
            "unexpected error: {}",
            mis_err.message
        );
    }

    #[test]
    fn r1b_adopt_enforces_live_bundled_hub_and_disposition_guards_in_dry_run_and_apply() {
        let scratch = Scratch::new();
        central_repo::ensure_central_repo(false).unwrap();
        let db_path = scratch.path().join("adopt-live-guards.db");
        let store = SkillStore::new(&db_path).unwrap();

        let root = scratch.path().join("hermes-skills");
        // (a) Stock unmodified VendorBundled skill.
        let stock_dir = root.join("stock-bundled");
        write_skill(&stock_dir, "stock-bundled", "# stock");
        let stock_md5 = hermes_profiles::hermes_dir_hash(&stock_dir, "/", false).unwrap();
        fs::write(
            root.join(".bundled_manifest"),
            format!("\u{feff}stock-bundled:{stock_md5}\n"),
        )
        .unwrap();

        // (b) Hub-managed skill listed in `.hub/lock.json`.
        let hub_dir = root.join("community/hub-skill");
        write_skill(&hub_dir, "hub-skill", "# from hub");
        fs::create_dir_all(root.join(".hub")).unwrap();
        fs::write(
            root.join(".hub/lock.json"),
            r#"{"installed":{"acme/hub-skill":{"install_path":"community/hub-skill"}}}"#,
        )
        .unwrap();

        // (c) Initially AgentAuthored skills that become bundled/Hub AFTER scan.
        let late_bundled = root.join("late-bundled");
        write_skill(&late_bundled, "late-bundled", "# became bundled later");
        let late_hub = root.join("late-hub");
        write_skill(&late_hub, "late-hub", "# became hub later");

        // (d) Entry marked ExternalOwned before adopt.
        let ext_dir = root.join("ext-owned-skill");
        write_skill(&ext_dir, "ext-owned-skill", "# external");

        let target = register_agent_instance_target_internal(
            &store,
            "hermes",
            "profile:liveguard",
            "Hermes (liveguard)",
            &root.to_string_lossy(),
            true,
            Some("symlink".to_string()),
        )
        .unwrap();
        scan_deployment_target_internal(&store, &target.id).unwrap();

        let entries = store.list_target_entries(Some(&target.id)).unwrap();
        let stock_entry = entries
            .iter()
            .find(|e| e.relative_path == "stock-bundled")
            .unwrap();
        let hub_entry = entries
            .iter()
            .find(|e| e.relative_path == "community/hub-skill")
            .unwrap();
        let late_bundled_entry = entries
            .iter()
            .find(|e| e.relative_path == "late-bundled")
            .unwrap();
        let late_hub_entry = entries
            .iter()
            .find(|e| e.relative_path == "late-hub")
            .unwrap();
        let ext_entry = entries
            .iter()
            .find(|e| e.relative_path == "ext-owned-skill")
            .unwrap();

        assert_eq!(stock_entry.ownership_class, OwnershipClass::VendorBundled);
        assert_eq!(stock_entry.user_disposition, UserDisposition::ExternalOwned);
        assert_eq!(hub_entry.ownership_class, OwnershipClass::ThirdParty);
        assert_eq!(hub_entry.user_disposition, UserDisposition::ExternalOwned);
        assert_eq!(late_bundled_entry.ownership_class, OwnershipClass::AgentAuthored);
        assert_eq!(late_hub_entry.ownership_class, OwnershipClass::AgentAuthored);

        // Auto-classified ExternalOwned entries refuse direct adopt until explicitly moved to Inbox.
        assert!(adopt_target_entry_internal(&store, &stock_entry.id, None, None, true).is_err());
        assert!(adopt_target_entry_internal(&store, &hub_entry.id, None, None, true).is_err());
        set_inbox_entry_disposition_internal(&store, &stock_entry.id, UserDisposition::Inbox)
            .unwrap();
        set_inbox_entry_disposition_internal(&store, &hub_entry.id, UserDisposition::Inbox)
            .unwrap();

        // (a) Unmodified VendorBundled refuses `--link` and defaults to `copy` even on symlink target.
        assert!(adopt_target_entry_internal(&store, &stock_entry.id, None, Some(true), true).is_err());
        assert!(adopt_target_entry_internal(&store, &stock_entry.id, None, Some(true), false).is_err());
        let stock_dry = adopt_target_entry_internal(&store, &stock_entry.id, None, None, true).unwrap();
        assert_eq!(stock_dry.binding_mode, "copy");

        // (b) Hub-managed refuses `--link` and defaults to `copy`.
        assert!(adopt_target_entry_internal(&store, &hub_entry.id, None, Some(true), true).is_err());
        assert!(adopt_target_entry_internal(&store, &hub_entry.id, None, Some(true), false).is_err());
        let hub_dry = adopt_target_entry_internal(&store, &hub_entry.id, None, None, true).unwrap();
        assert_eq!(hub_dry.binding_mode, "copy");

        // (c) Mutate `.bundled_manifest` & `.hub/lock.json` AFTER scan without re-scanning!
        let late_md5 = hermes_profiles::hermes_dir_hash(&late_bundled, "/", false).unwrap();
        fs::write(
            root.join(".bundled_manifest"),
            format!("\u{feff}stock-bundled:{stock_md5}\nlate-bundled:{late_md5}\n"),
        )
        .unwrap();
        fs::write(
            root.join(".hub/lock.json"),
            r#"{"installed":{"acme/hub-skill":{"install_path":"community/hub-skill"},"acme/late-hub":{"install_path":"late-hub"}}}"#,
        )
        .unwrap();

        // Caught in BOTH `--dry-run` and apply under lock, leaving target dirs untouched.
        assert!(
            adopt_target_entry_internal(&store, &late_bundled_entry.id, None, Some(true), true)
                .is_err()
        );
        assert!(
            adopt_target_entry_internal(&store, &late_bundled_entry.id, None, Some(true), false)
                .is_err()
        );
        assert_eq!(sync_engine::entry_kind(&late_bundled).unwrap(), EntryKind::Other);
        let late_bundled_dry =
            adopt_target_entry_internal(&store, &late_bundled_entry.id, None, None, true).unwrap();
        assert_eq!(late_bundled_dry.binding_mode, "copy");
        assert_eq!(late_bundled_dry.ownership_class, OwnershipClass::VendorBundled);

        assert!(
            adopt_target_entry_internal(&store, &late_hub_entry.id, None, Some(true), true)
                .is_err()
        );
        assert!(
            adopt_target_entry_internal(&store, &late_hub_entry.id, None, Some(true), false)
                .is_err()
        );
        assert_eq!(sync_engine::entry_kind(&late_hub).unwrap(), EntryKind::Other);
        let late_hub_dry =
            adopt_target_entry_internal(&store, &late_hub_entry.id, None, None, true).unwrap();
        assert_eq!(late_hub_dry.binding_mode, "copy");
        assert_eq!(late_hub_dry.ownership_class, OwnershipClass::ThirdParty);

        // (d) Entry marked ExternalOwned refuses adoption cleanly.
        set_inbox_entry_disposition_internal(&store, &ext_entry.id, UserDisposition::ExternalOwned)
            .unwrap();
        assert!(adopt_target_entry_internal(&store, &ext_entry.id, None, None, true).is_err());
        assert!(adopt_target_entry_internal(&store, &ext_entry.id, None, None, false).is_err());
        assert_eq!(sync_engine::entry_kind(&ext_dir).unwrap(), EntryKind::Other);
    }

    #[test]
    fn r1b_scan_skips_disabled_deployments_and_fences_stale_cross_process_scans() {
        let scratch = Scratch::new();
        central_repo::ensure_central_repo(false).unwrap();
        let db_path = scratch.path().join("scan-epoch.db");
        let store_a = SkillStore::new(&db_path).unwrap();
        let store_b = SkillStore::new(&db_path).unwrap();

        let skill = insert_managed_skill(&store_a, "disabled-skill", "# body");
        let skills_root = scratch.path().join("proj-skills");
        let active_dir = skills_root.join("evolving-skill");
        write_skill(&active_dir, "evolving-skill", "# v1");
        let vanished_dir = skills_root.join("will-be-pruned");
        write_skill(&vanished_dir, "will-be-pruned", "# temp");

        let target = register_agent_instance_target_internal(
            &store_a,
            "hermes",
            "profile:epoch",
            "Hermes (epoch)",
            &skills_root.to_string_lossy(),
            true,
            Some("symlink".to_string()),
        )
        .unwrap();

        // 1. Disabled deployment (`enabled = false`, e.g. moved to `skills-disabled`)
        //    must NEVER be marked `missing` on scan (`AGY-W2-6`).
        let disabled_dep = store_a
            .upsert_deployment(&DeploymentRecord {
                id: "dep-disabled-1".to_string(),
                skill_id: skill.id.clone(),
                target_id: target.id.clone(),
                relative_path: "disabled-skill".to_string(),
                target_path: skills_root.join("disabled-skill").to_string_lossy().to_string(),
                mode: "copy".to_string(),
                enabled: false,
                status: "ok".to_string(),
                synced_at: Some(100),
                last_error: None,
                source_hash: skill.content_hash.clone(),
                deployed_tree_oid: None,
            })
            .unwrap();

        scan_deployment_target_internal(&store_a, &target.id).unwrap();
        let disabled_after = store_a.get_deployment(&disabled_dep.id).unwrap().unwrap();
        assert_eq!(disabled_after.status, "ok", "disabled deployment must not be marked missing");
        assert!(!disabled_after.enabled);

        // 2. Cross-process durable scan epoch fencing (`AGY-W2-6`, `CODEX-W2-11`):
        //    Scan A walks older state (`v1` + `will-be-pruned` present). Before Scan A
        //    commits, an independent Store B handle (simulating another process / restart)
        //    mutates disk (`v2`, deletes `will-be-pruned`), marks `evolving-skill` Ignored,
        //    and commits Scan B.
        let db_for_hook = db_path.clone();
        let active_for_hook = active_dir.clone();
        let vanished_for_hook = vanished_dir.clone();
        let target_id_for_hook = target.id.clone();

        // First test single-attempt stale abort (`max_attempts = 1`): Scan A must abort
        // without overwriting Store B's newer fingerprint or resurrecting `will-be-pruned`.
        {
            let mut fired = false;
            let _hook = on_after_scan_walk(move |_tid| {
                if fired {
                    return;
                }
                fired = true;
                // Simulate a separate process opening the DB fresh (separate process-local mutex).
                let fresh_b = SkillStore::new(&db_for_hook).unwrap();
                write_skill(&active_for_hook, "evolving-skill", "# v2 newer from B");
                fs::remove_dir_all(&vanished_for_hook).unwrap();
                scan_deployment_target_unlocked(&fresh_b, &target_id_for_hook, 1).unwrap();
                let ev = fresh_b
                    .list_target_entries(Some(&target_id_for_hook))
                    .unwrap()
                    .into_iter()
                    .find(|e| e.relative_path == "evolving-skill")
                    .unwrap();
                set_inbox_entry_disposition_internal(&fresh_b, &ev.id, UserDisposition::Ignored)
                    .unwrap();
            });

            let res_a = scan_deployment_target_unlocked(&store_a, &target.id, 1).unwrap();
            assert!(!res_a.complete);
            assert_eq!(res_a.skip_reason.as_deref(), Some("stale_scan_epoch"));
        }

        // Verify Store B's newer state survived completely intact:
        let entries_after = store_b.list_target_entries(Some(&target.id)).unwrap();
        assert_eq!(
            entries_after.len(),
            1,
            "pruned row `will-be-pruned` must NOT be resurrected by stale Scan A"
        );
        assert_eq!(entries_after[0].relative_path, "evolving-skill");
        assert_eq!(entries_after[0].user_disposition, UserDisposition::Ignored);
        let expected_v2_fp = content_hash::hash_directory_eol_insensitive(&active_dir).unwrap();
        assert_eq!(
            entries_after[0].fingerprint.as_deref(),
            Some(expected_v2_fp.as_str()),
            "newer v2 fingerprint from Scan B must not be overwritten by stale v1 Scan A"
        );

        // Now verify default retry (`max_attempts = 2`): Scan A sees stale epoch on attempt 1,
        // retries fresh walk on attempt 2, and preserves a concurrent linked adopt from Store B!
        let adopt_dir = skills_root.join("race-adopt");
        write_skill(&adopt_dir, "race-adopt", "# adoptable");
        scan_deployment_target_internal(&store_b, &target.id).unwrap();
        let adopt_entry_id = store_b
            .list_target_entries(Some(&target.id))
            .unwrap()
            .into_iter()
            .find(|e| e.relative_path == "race-adopt")
            .unwrap()
            .id;

        let db_for_hook2 = db_path.clone();
        {
            let mut fired = false;
            let _hook = on_after_scan_walk(move |_tid| {
                if fired {
                    return;
                }
                fired = true;
                let fresh_b = SkillStore::new(&db_for_hook2).unwrap();
                adopt_target_entry_internal(&fresh_b, &adopt_entry_id, None, Some(true), false)
                    .unwrap();
            });

            let res = scan_deployment_target_internal(&store_a, &target.id).unwrap();
            assert!(res.complete);
        }

        let deps_after = store_b.list_deployments_for_target(&target.id).unwrap();
        let adopted_dep = deps_after
            .iter()
            .find(|d| d.relative_path == "race-adopt")
            .expect("adopted symlink deployment must survive overlapping scan");
        assert_eq!(
            adopted_dep.status, "ok",
            "stale real-dir observation must NOT mark concurrent symlink adopt as foreign_replaced"
        );
    }

    #[test]
    fn r1b_scan_incomplete_root_disappearance_never_prunes_rows() {
        let scratch = Scratch::new();
        let db_path = scratch.path().join("incomplete-walk.db");
        let store = SkillStore::new(&db_path).unwrap();

        let skill = insert_managed_skill(&store, "kept-dep", "# kept");
        let skills_root = scratch.path().join("vanishing-root");
        write_skill(&skills_root.join("kept-entry"), "kept-entry", "# entry");
        write_skill(&skills_root.join("kept-dep"), "kept-dep", "# kept");

        let target = register_agent_instance_target_internal(
            &store,
            "hermes",
            "profile:vanish",
            "Hermes (vanish)",
            &skills_root.to_string_lossy(),
            true,
            Some("copy".to_string()),
        )
        .unwrap();
        let dep = store
            .upsert_deployment(&DeploymentRecord {
                id: "dep-kept-1".to_string(),
                skill_id: skill.id.clone(),
                target_id: target.id.clone(),
                relative_path: "kept-dep".to_string(),
                target_path: skills_root.join("kept-dep").to_string_lossy().to_string(),
                mode: "copy".to_string(),
                enabled: true,
                status: "ok".to_string(),
                synced_at: Some(100),
                last_error: None,
                source_hash: skill.content_hash.clone(),
                deployed_tree_oid: None,
            })
            .unwrap();
        scan_deployment_target_internal(&store, &target.id).unwrap();
        assert_eq!(store.list_target_entries(Some(&target.id)).unwrap().len(), 1);

        // Simulate target root disappearing AFTER accessibility check and BEFORE walk (`CODEX-W2-12`).
        {
            let _hook = on_after_root_check(|root| {
                fs::remove_dir_all(root).unwrap();
            });
            let summary = scan_deployment_target_internal(&store, &target.id).unwrap();
            assert!(
                !summary.complete,
                "disappeared root mid-scan must report complete = false"
            );
            assert_eq!(summary.pruned_entries, 0);
        }

        // Valid deployment and inbox entry must NOT be marked missing or deleted!
        let dep_after = store.get_deployment(&dep.id).unwrap().unwrap();
        assert_eq!(dep_after.status, "ok");
        assert_eq!(store.list_target_entries(Some(&target.id)).unwrap().len(), 1);
    }

    #[test]
    fn r1b_scan_windows_case_only_rename_updates_in_place_preserving_disposition() {
        let scratch = Scratch::new();
        let db_path = scratch.path().join("case-rename.db");
        let store = SkillStore::new(&db_path).unwrap();

        let root = scratch.path().join("hermes-skills");
        write_skill(&root.join("Manual"), "Manual", "# manual body");
        write_skill(&root.join("Sibling"), "Sibling", "# sibling body");

        let target = register_agent_instance_target_internal(
            &store,
            "hermes",
            "profile:caserename",
            "Hermes (caserename)",
            &root.to_string_lossy(),
            true,
            Some("copy".to_string()),
        )
        .unwrap();

        scan_deployment_target_internal(&store, &target.id).unwrap();
        let before = store
            .list_target_entries(Some(&target.id))
            .unwrap()
            .into_iter()
            .find(|e| e.relative_path == "Manual")
            .unwrap();
        set_inbox_entry_disposition_internal(&store, &before.id, UserDisposition::Ignored).unwrap();

        // Two-step case-only rename (`Manual` -> temp -> `manual`) works on both Windows and POSIX.
        let tmp_name = root.join("Manual_tmp_rename");
        fs::rename(root.join("Manual"), &tmp_name).unwrap();
        fs::rename(&tmp_name, root.join("manual")).unwrap();

        // Re-scan on same store, then reopen a fresh store and scan again (`CODEX-W2-13`).
        let summary1 = scan_deployment_target_internal(&store, &target.id).unwrap();
        assert!(summary1.complete);

        let fresh_store = SkillStore::new(&db_path).unwrap();
        let summary2 = scan_deployment_target_internal(&fresh_store, &target.id).unwrap();
        assert!(summary2.complete);

        let entries = fresh_store.list_target_entries(Some(&target.id)).unwrap();
        let renamed = entries
            .iter()
            .find(|e| e.relative_path == "manual")
            .expect("renamed entry must have updated relative_path = 'manual'");
        if target_registry::dir_uses_case_insensitive_fs(&target.skills_dir) {
            assert_eq!(entries.len(), 2);
            assert_eq!(
                renamed.id, before.id,
                "stable id must be preserved across case-only rename on case-insensitive volumes"
            );
            assert_eq!(renamed.first_seen_at, before.first_seen_at);
            assert_eq!(renamed.user_disposition, UserDisposition::Ignored);
        } else {
            assert_eq!(entries.len(), 3);
            assert_eq!(renamed.user_disposition, UserDisposition::Inbox);
            let old_ignored = entries
                .iter()
                .find(|e| e.relative_path == "Manual")
                .expect("case-sensitive root must preserve old ignored spelling 'Manual'");
            assert_eq!(old_ignored.id, before.id);
            assert_eq!(old_ignored.user_disposition, UserDisposition::Ignored);
        }
    }

    #[test]
    fn r1b_scan_exact_library_match_catches_gitignore_and_stale_central_hash_divergence() {
        let scratch = Scratch::new();
        let db_path = scratch.path().join("exact-match.db");
        let store = SkillStore::new(&db_path).unwrap();

        let lib_ign = insert_managed_skill(&store, "ign-skill", "# same body");
        fs::write(Path::new(&lib_ign.central_path).join(".gitignore"), "*.log\n").unwrap();

        let lib_stale = insert_managed_skill(&store, "stale-skill", "# v1 body");
        // Externally edit central library WITHOUT updating `skills.content_hash` in SQLite!
        write_skill(Path::new(&lib_stale.central_path), "stale-skill", "# v2 live central edit");

        let root = scratch.path().join("hermes-skills");
        // (a) Same SKILL.md bytes as `ign-skill`, but modified `.gitignore`.
        write_skill(&root.join("ign-skill"), "ign-skill", "# same body");
        fs::write(root.join("ign-skill/.gitignore"), "*.log\nsecret.env\n").unwrap();

        // (b) Matches stale SQLite `content_hash` of `stale-skill`, but differs from live central files.
        write_skill(&root.join("stale-skill"), "stale-skill", "# v1 body");

        let target = register_agent_instance_target_internal(
            &store,
            "hermes",
            "profile:exactmatch",
            "Hermes (exactmatch)",
            &root.to_string_lossy(),
            true,
            Some("copy".to_string()),
        )
        .unwrap();

        let summary = scan_deployment_target_internal(&store, &target.id).unwrap();
        assert_eq!(summary.library_match_count, 0);
        assert_eq!(summary.library_diverged_count, 2);

        let entries = store.list_target_entries(Some(&target.id)).unwrap();
        let ign_entry = entries
            .iter()
            .find(|e| e.relative_path == "ign-skill")
            .unwrap();
        assert_eq!(ign_entry.ownership_class, OwnershipClass::LibraryDiverged);
        assert_eq!(ign_entry.matched_skill_id.as_deref(), Some(lib_ign.id.as_str()));

        let stale_entry = entries
            .iter()
            .find(|e| e.relative_path == "stale-skill")
            .unwrap();
        assert_eq!(stale_entry.ownership_class, OwnershipClass::LibraryDiverged);
        assert_eq!(stale_entry.matched_skill_id.as_deref(), Some(lib_stale.id.as_str()));

        // Both must surface in the default Inbox!
        let inbox = list_inbox_items_internal(&store, Some(&target.id), false, false).unwrap();
        assert_eq!(inbox.total_items, 2);
    }

    #[test]
    fn r1b_scan_auto_heals_equal_legacy_copy_base_and_preview_stays_readonly() {
        let scratch = Scratch::new();
        central_repo::ensure_central_repo(false).unwrap();
        let db_path = scratch.path().join("auto-heal.db");
        let store = SkillStore::new(&db_path).unwrap();

        let skill = insert_managed_skill(&store, "legacy-copy", "# v1 body");
        let root = scratch.path().join("hermes-skills");
        let target_copy = root.join("legacy-copy");
        write_skill(&target_copy, "legacy-copy", "# v1 body");

        let target = register_agent_instance_target_internal(
            &store,
            "hermes",
            "profile:autoheal",
            "Hermes (autoheal)",
            &root.to_string_lossy(),
            true,
            Some("copy".to_string()),
        )
        .unwrap();

        // Legacy migrated copy deployment with `deployed_tree_oid = None`.
        let dep = store
            .upsert_deployment(&DeploymentRecord {
                id: "dep-legacy-1".to_string(),
                skill_id: skill.id.clone(),
                target_id: target.id.clone(),
                relative_path: "legacy-copy".to_string(),
                target_path: target_copy.to_string_lossy().to_string(),
                mode: "copy".to_string(),
                enabled: true,
                status: "ok".to_string(),
                synced_at: Some(100),
                last_error: None,
                source_hash: skill.content_hash.clone(),
                deployed_tree_oid: None,
            })
            .unwrap();

        // 1. Read-only preview scan MUST NOT write `deployed_tree_oid` or git refs.
        let preview = scan_deployment_target_preview_internal(&store, &target).unwrap();
        assert!(preview.complete);
        assert!(
            store
                .get_deployment(&dep.id)
                .unwrap()
                .unwrap()
                .deployed_tree_oid
                .is_none(),
            "preview scan must remain 100% side-effect-free"
        );

        // 2. Authorized scan heals `deployed_tree_oid` on equal legacy copy (`CODEX-W2-27`).
        let summary = scan_deployment_target_internal(&store, &target.id).unwrap();
        assert!(summary.complete);
        let healed = store.get_deployment(&dep.id).unwrap().unwrap();
        let healed_oid = healed
            .deployed_tree_oid
            .as_deref()
            .expect("equal legacy copy must acquire deployed_tree_oid on authorized scan");
        assert!(
            baseline::read_verified_deployment_tree(&dep.id, healed_oid)
                .unwrap()
                .is_some(),
            "healed ref must be verified in baselines.git"
        );

        // 3. Edit ONLY the target copy -> classify returns `TargetEdited` (`has_base_tree = true`),
        //    and unforced `pull_from_target` succeeds cleanly!
        write_skill(&target_copy, "legacy-copy", "# v2 target edit");
        let status = target_sync::classify_deployment_sync(&store, &dep.id).unwrap();
        assert_eq!(status.state, target_sync::TargetSyncState::TargetEdited);
        assert!(status.has_base_tree);

        let pulled = target_sync::pull_from_target(&store, &dep.id, false, false).unwrap();
        assert!(pulled.ok && !pulled.dry_run);
        assert!(fs::read_to_string(Path::new(&skill.central_path).join("SKILL.md"))
            .unwrap()
            .contains("# v2 target edit"));
    }

    #[test]
    fn r1b_register_instance_normalizes_relative_path_across_cwd_changes() {
        let scratch = Scratch::new();
        let db_path = scratch.path().join("rel-path.db");
        let store = SkillStore::new(&db_path).unwrap();

        let dir_a = scratch.path().join("cwd-a");
        let dir_b = scratch.path().join("cwd-b");
        let rel_skills = dir_a.join("rel-profile").join("skills");
        write_skill(&rel_skills.join("cwd-skill"), "cwd-skill", "# from cwd-a");
        fs::create_dir_all(&dir_b).unwrap();

        struct RestoreCwd(PathBuf);
        impl Drop for RestoreCwd {
            fn drop(&mut self) {
                let _ = std::env::set_current_dir(&self.0);
            }
        }
        let _restore = RestoreCwd(std::env::current_dir().unwrap());

        std::env::set_current_dir(&dir_a).unwrap();
        let target = register_agent_instance_target_internal(
            &store,
            "hermes",
            "profile:relcwd",
            "Hermes (relcwd)",
            "./rel-profile/skills",
            true,
            Some("copy".to_string()),
        )
        .unwrap();
        assert!(
            Path::new(&target.skills_dir).is_absolute(),
            "registered skills_dir must be normalized to an absolute path: {}",
            target.skills_dir
        );

        // Drive-relative Windows path like `C:foo` must be rejected explicitly (`CODEX-W2-15`).
        assert!(register_agent_instance_target_internal(
            &store,
            "hermes",
            "profile:driverel",
            "Bad Drive Rel",
            "C:relative\\skills",
            true,
            Some("copy".to_string()),
        )
        .is_err());

        // WSL UNC path stays purely lexical without waking stopped distros.
        set_test_running_wsl_distros(Some(vec![]));
        let wsl = register_agent_instance_target_internal(
            &store,
            "hermes",
            "wsl:stopped",
            "Hermes (WSL stopped)",
            r"\\wsl.localhost\stopped\home\u\.hermes\skills",
            true,
            None,
        )
        .unwrap();
        assert_eq!(
            wsl.skills_dir,
            r"\\wsl.localhost\stopped\home\u\.hermes\skills"
        );
        set_test_running_wsl_distros(None);

        // Switch to an unrelated working directory B and scan: must still find `cwd-skill`!
        std::env::set_current_dir(&dir_b).unwrap();
        let summary = scan_deployment_target_internal(&store, &target.id).unwrap();
        assert!(summary.complete);
        assert_eq!(summary.agent_authored_count, 1);
        let entries = store.list_target_entries(Some(&target.id)).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].relative_path, "cwd-skill");
    }

    // ── Post-Round-2 closed-list regression tests (R2-01, R2-08, R2-09, R2-11, R2-13) ──

    #[test]
    fn review_r2_failed_adopt_preserves_write_through_published_link() {
        let scratch = Scratch::new();
        central_repo::ensure_central_repo(false).unwrap();
        let db_path = scratch.path().join("r201-adopt-rollback.db");
        let store = SkillStore::new(&db_path).unwrap();

        let root = scratch.path().join("hermes-r201");
        let target = register_agent_instance_target_internal(
            &store,
            "hermes",
            "profile:r201",
            "Hermes (r201)",
            &root.to_string_lossy(),
            true,
            None,
        )
        .unwrap();

        let cases = [
            (
                "fail_deployments_insert",
                "CREATE TRIGGER fail_deployments_insert
                 BEFORE INSERT ON deployments
                 BEGIN
                     SELECT RAISE(ABORT, 'injected deployments insert failure');
                 END;",
                "DROP TRIGGER fail_deployments_insert;",
                "r201-skill-a",
                "injected deployments insert failure",
            ),
            (
                "fail_target_entries_delete",
                "CREATE TRIGGER fail_target_entries_delete
                 BEFORE DELETE ON target_entries
                 BEGIN
                     SELECT RAISE(ABORT, 'injected target_entries delete failure');
                 END;",
                "DROP TRIGGER fail_target_entries_delete;",
                "r201-skill-b",
                "injected target_entries delete failure",
            ),
        ];

        for (_name, create_trigger, drop_trigger, slug, expected_err) in cases {
            let source_dir = root.join(slug);
            write_skill(&source_dir, slug, "# original pre-adopt content");
            scan_deployment_target_internal(&store, &target.id).unwrap();
            let entry = store
                .list_target_entries(Some(&target.id))
                .unwrap()
                .into_iter()
                .find(|e| e.relative_path == slug)
                .unwrap();

            store
                .in_write_transaction(|conn| conn.execute_batch(create_trigger))
                .unwrap();

            // Write a brand-new user note THROUGH the live provisional symlink at
            // `source_path` before SQLite commits (`R2-01`)!
            let note_payload = format!("USER NOTE VIA PROVISIONAL LINK for {slug}\n");
            let note_for_hook = note_payload.clone();
            let err = {
                let _hook = on_after_adopt_link_published(move |src, _central| {
                    assert!(
                        matches!(
                            sync_engine::entry_kind(src).unwrap(),
                            sync_engine::EntryKind::Symlink | sync_engine::EntryKind::Junction
                        ),
                        "source_path must be a live provisional link at this hook"
                    );
                    fs::write(src.join("note.txt"), &note_for_hook).unwrap();
                });
                adopt_target_entry_internal(&store, &entry.id, None, Some(true), false)
                    .expect_err("SQL trigger must fail adoption")
            };

            store
                .in_write_transaction(|conn| conn.execute_batch(drop_trigger))
                .unwrap();

            assert!(
                err.message.contains(expected_err),
                "missing SQL failure reason: {}",
                err.message
            );
            assert!(
                err.message.contains("adopt-recovery"),
                "error must name exact adopt-recovery path for preserved edits: {}",
                err.message
            );

            // 1. Original target directory restored cleanly as a real directory.
            assert_eq!(
                sync_engine::entry_kind(&source_dir).unwrap(),
                sync_engine::EntryKind::Other
            );
            assert!(
                fs::read_to_string(source_dir.join("SKILL.md"))
                    .unwrap()
                    .contains("# original pre-adopt content")
            );
            assert!(!source_dir.join("note.txt").exists());

            // 2. `central_path` was moved aside and is gone from library skills dir.
            assert!(
                !central_repo::skills_dir().join(slug).exists(),
                "central_path must not remain after rollback"
            );

            // 3. The note written through the provisional link survived intact at
            //    the reported recovery path under `cache_dir()/adopt-recovery/`!
            let recovery_root = central_repo::cache_dir().join("adopt-recovery");
            let recovered = fs::read_dir(&recovery_root)
                .unwrap()
                .map(|e| e.unwrap().path())
                .find(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with(slug))
                })
                .expect("expected preserved adopt-recovery directory for slug");
            assert!(
                err.message.contains(&recovered.to_string_lossy().to_string()),
                "error must report exact recovery path {}: {}",
                recovered.display(),
                err.message
            );
            assert_eq!(
                fs::read_to_string(recovered.join("note.txt")).unwrap(),
                note_payload
            );

            // 4. DB is clean (0 skills, 0 deployments, inbox entry intact) and
            //    BOTH Git ref namespaces (`refs/baselines/*` & `refs/deployments/*`)
            //    have zero leaked refs!
            assert!(store.get_all_skills().unwrap().is_empty());
            assert!(store.list_deployments_for_target(&target.id).unwrap().is_empty());
            assert!(store
                .list_target_entries(Some(&target.id))
                .unwrap()
                .iter()
                .any(|e| e.id == entry.id));

            let base_git = central_repo::cache_dir().join("baselines.git");
            if base_git.join("HEAD").exists() {
                let repo = git2::Repository::open_bare(&base_git).unwrap();
                let base_refs = repo.references_glob("refs/baselines/*").unwrap().count();
                let dep_refs = repo.references_glob("refs/deployments/*").unwrap().count();
                assert_eq!(base_refs, 0, "refs/baselines/* must have zero leaked refs");
                assert_eq!(dep_refs, 0, "refs/deployments/* must have zero leaked refs");
            }
        }
    }

    #[test]
    fn review_r2_scan_discards_walk_of_relocated_target() {
        let scratch = Scratch::new();
        let db_path = scratch.path().join("r208-relocate.db");
        let store = SkillStore::new(&db_path).unwrap();

        let old_root = scratch.path().join("hermes-old");
        let new_root = scratch.path().join("hermes-new");
        write_skill(&old_root.join("old-skill"), "old-skill", "# from old root");
        write_skill(&new_root.join("new-skill"), "new-skill", "# from new root");

        let target = register_agent_instance_target_internal(
            &store,
            "hermes",
            "profile:relocate",
            "Hermes (relocate)",
            &old_root.to_string_lossy(),
            true,
            Some("copy".to_string()),
        )
        .unwrap();

        // Between walk and commit on the first scan attempt, re-register the same
        // target ID at `new_root` via a second `SkillStore` connection (`R2-08`)!
        let db_for_hook = db_path.clone();
        let new_root_str = new_root.to_string_lossy().to_string();
        let relocated_once = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let relocated_flag = relocated_once.clone();
        let summary = {
            let _hook = on_after_scan_walk(move |_tid| {
                if !relocated_flag.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    let second = SkillStore::new(&db_for_hook).unwrap();
                    register_agent_instance_target_internal(
                        &second,
                        "hermes",
                        "profile:relocate",
                        "Hermes (relocate)",
                        &new_root_str,
                        true,
                        Some("copy".to_string()),
                    )
                    .unwrap();
                }
            });
            scan_deployment_target_internal(&store, &target.id).unwrap()
        };
        assert!(summary.complete, "re-walk after relocation must complete cleanly");

        // Reopen a fresh store: ONLY `new-skill` from `new_root` may exist!
        let fresh_store = SkillStore::new(&db_path).unwrap();
        let entries = fresh_store.list_target_entries(Some(&target.id)).unwrap();
        assert_eq!(entries.len(), 1, "stale old-root entry must not survive: {entries:?}");
        assert_eq!(entries[0].relative_path, "new-skill");
        assert!(
            entries[0]
                .found_path
                .contains("hermes-new"),
            "found_path must point inside new_root, got {}",
            entries[0].found_path
        );
    }

    #[test]
    fn review_r2_ambiguous_exact_match_requires_review() {
        let scratch = Scratch::new();
        central_repo::ensure_central_repo(false).unwrap();
        let db_path = scratch.path().join("r209-ambiguous.db");
        let store = SkillStore::new(&db_path).unwrap();

        // Two central library skills with identical content (`alpha` and `beta`).
        let shared_body = "---\nname: shared-doc\ndescription: shared\n---\n# identical body\n";
        for (slug, id) in [("alpha", "skill-alpha"), ("beta", "skill-beta")] {
            let dir = central_repo::skills_dir().join(slug);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("SKILL.md"), shared_body).unwrap();
            let hash = content_hash::hash_directory(&dir).unwrap();
            store
                .insert_skill(&SkillRecord {
                    id: id.to_string(),
                    name: slug.to_string(),
                    description: Some("shared".to_string()),
                    source_type: "local".to_string(),
                    source_ref: None,
                    source_ref_resolved: None,
                    source_subpath: None,
                    source_branch: None,
                    source_revision: None,
                    remote_revision: None,
                    central_path: dir.to_string_lossy().to_string(),
                    content_hash: Some(hash),
                    enabled: true,
                    created_at: 100,
                    updated_at: 100,
                    status: "ok".to_string(),
                    update_status: "local_only".to_string(),
                    last_checked_at: None,
                    last_check_error: None,
                })
                .unwrap();
        }

        let root = scratch.path().join("hermes-r209");
        // Unrelated folder `manual` matches BOTH `alpha` and `beta` equally -> ambiguous!
        let manual_dir = root.join("manual");
        fs::create_dir_all(&manual_dir).unwrap();
        fs::write(manual_dir.join("SKILL.md"), shared_body).unwrap();

        // Folder `alpha` uniquely matches `skill-alpha` by name -> unambiguous!
        let named_dir = root.join("alpha");
        fs::create_dir_all(&named_dir).unwrap();
        fs::write(named_dir.join("SKILL.md"), shared_body).unwrap();

        let target = register_agent_instance_target_internal(
            &store,
            "hermes",
            "profile:r209",
            "Hermes (r209)",
            &root.to_string_lossy(),
            true,
            Some("copy".to_string()),
        )
        .unwrap();

        scan_deployment_target_internal(&store, &target.id).unwrap();
        let entries = store.list_target_entries(Some(&target.id)).unwrap();
        let manual = entries
            .iter()
            .find(|e| e.relative_path == "manual")
            .expect("manual entry must exist");
        assert_eq!(
            manual.ownership_class,
            OwnershipClass::LibraryDiverged,
            "ambiguous exact match must NOT be classified LibraryMatch"
        );
        assert!(
            manual.matched_skill_id.is_none(),
            "ambiguous exact match must leave matched_skill_id = None, got {:?}",
            manual.matched_skill_id
        );

        let named = entries
            .iter()
            .find(|e| e.relative_path == "alpha")
            .expect("alpha entry must exist");
        assert_eq!(named.ownership_class, OwnershipClass::LibraryMatch);
        assert_eq!(named.matched_skill_id.as_deref(), Some("skill-alpha"));

        // `manual` stays visible in the default Inbox for human choice!
        let inbox = list_inbox_items_internal(&store, Some(&target.id), false, false).unwrap();
        assert!(
            inbox.items.iter().any(|i| i.relative_path == "manual"),
            "ambiguous match must remain visible in default Inbox"
        );

        // Bulk `link_identical_for_target` converts ONLY `alpha` and leaves `manual`
        // untouched as an independent real directory!
        let report = target_sync::link_identical_for_target(&store, Some(&target.id), false).unwrap();
        assert_eq!(report.linked.len(), 1);
        assert_eq!(report.linked[0].relative_path, "alpha");
        assert_eq!(
            sync_engine::entry_kind(&manual_dir).unwrap(),
            sync_engine::EntryKind::Other,
            "ambiguous folder must remain an independent real directory"
        );
    }

    #[test]
    fn review_binding_copy_pins_only_observed_common_bytes() {
        let scratch = Scratch::new();
        central_repo::ensure_central_repo(false).unwrap();
        let db_path = scratch.path().join("r211-copy-adopt.db");
        let store = SkillStore::new(&db_path).unwrap();

        let root = scratch.path().join("hermes-r211");
        let source_dir = root.join("copy-skill");
        write_skill(&source_dir, "copy-skill", "# original common bytes");

        let target = register_agent_instance_target_internal(
            &store,
            "hermes",
            "profile:r211",
            "Hermes (r211)",
            &root.to_string_lossy(),
            true,
            Some("copy".to_string()),
        )
        .unwrap();

        scan_deployment_target_internal(&store, &target.id).unwrap();
        let entry = store.list_target_entries(Some(&target.id)).unwrap().pop().unwrap();

        // Inject a library-only post-publish edit to `central_path` BEFORE copy
        // adoption pins `deployed_tree_oid` (`R2-11`)!
        let adopted = {
            let _hook = on_after_adopt_stage(move |_src, central| {
                fs::write(
                    central.join("SKILL.md"),
                    "---\nname: copy-skill\ndescription: copy-skill desc\n---\n# library-only post-publish edit\n",
                )
                .unwrap();
            });
            adopt_target_entry_internal(&store, &entry.id, None, Some(false), false).unwrap()
        };

        let dep_id = adopted.deployment_id.expect("copy adoption must create deployment");
        let skill_id = adopted.skill_id.expect("copy adoption must create skill");
        let dep = store.get_deployment(&dep_id).unwrap().unwrap();
        let skill = store.get_skill_by_id(&skill_id).unwrap().unwrap();
        let oid = dep
            .deployed_tree_oid
            .as_deref()
            .expect("copy adoption must pin deployed_tree_oid");

        // Verified Git base tree MUST contain ONLY the original common bytes shared
        // with `source_path` — NEVER the post-publish central-only edit!
        let tree = baseline::read_verified_deployment_tree(&dep.id, oid)
            .unwrap()
            .expect("verified base tree must exist");
        let base_md = std::str::from_utf8(&tree.blobs["SKILL.md"].bytes).unwrap();
        assert!(
            base_md.contains("# original common bytes"),
            "base tree must pin original common bytes, got: {base_md}"
        );
        assert!(
            !base_md.contains("# library-only post-publish edit"),
            "base tree must NEVER bake in library-only post-publish edits"
        );

        // Immediate classification MUST be `LibraryAhead` (NOT `TargetEdited`)!
        let status = target_sync::classify_deployment_sync_records(&dep, &target, &skill).unwrap();
        assert_eq!(
            status.state,
            target_sync::TargetSyncState::LibraryAhead,
            "library-only edit must classify as LibraryAhead, not TargetEdited"
        );

        // Unforced `pull_from_target` MUST refuse so central's edit cannot be overwritten!
        let pull_err = target_sync::pull_from_target(&store, &dep.id, false, false)
            .expect_err("unforced pull must refuse when central is ahead");
        assert!(
            format!("{pull_err:#}").contains("central library is ahead"),
            "unexpected pull error: {pull_err:#}"
        );
    }

    #[test]
    fn review_boundary_case_sensitive_store_preserves_ignored_old_spelling() {
        let scratch = Scratch::new();
        let db_path = scratch.path().join("r213-case-sensitive.db");
        let store = SkillStore::new(&db_path).unwrap();

        let root = scratch.path().join("hermes-r213");
        write_skill(&root.join("Manual"), "Manual", "# manual body");
        write_skill(&root.join("Sibling"), "Sibling", "# sibling body");

        let target = register_agent_instance_target_internal(
            &store,
            "hermes",
            "profile:r213cs",
            "Hermes (r213cs)",
            &root.to_string_lossy(),
            true,
            Some("copy".to_string()),
        )
        .unwrap();

        // Force case-sensitive filesystem policy so the Linux ext4 branch is
        // exercised deterministically on Windows/macOS as well as Linux CI (`R2-13`).
        let _cs_guard = target_registry::set_test_case_insensitive_override(|_| Some(false));

        scan_deployment_target_internal(&store, &target.id).unwrap();
        let before = store
            .list_target_entries(Some(&target.id))
            .unwrap()
            .into_iter()
            .find(|e| e.relative_path == "Manual")
            .unwrap();
        set_inbox_entry_disposition_internal(&store, &before.id, UserDisposition::Ignored).unwrap();

        let tmp_name = root.join("Manual_tmp_rename");
        fs::rename(root.join("Manual"), &tmp_name).unwrap();
        fs::rename(&tmp_name, root.join("manual")).unwrap();

        assert!(scan_deployment_target_internal(&store, &target.id).unwrap().complete);
        let fresh_store = SkillStore::new(&db_path).unwrap();
        assert!(scan_deployment_target_internal(&fresh_store, &target.id).unwrap().complete);

        let entries = fresh_store.list_target_entries(Some(&target.id)).unwrap();
        assert_eq!(entries.len(), 3, "case-sensitive scan must keep ignored 'Manual' + track 'manual' + 'Sibling'");
        let old = entries.iter().find(|e| e.relative_path == "Manual").unwrap();
        assert_eq!(old.id, before.id);
        assert_eq!(old.first_seen_at, before.first_seen_at);
        assert_eq!(old.user_disposition, UserDisposition::Ignored);
        let new_lower = entries.iter().find(|e| e.relative_path == "manual").unwrap();
        assert_eq!(new_lower.user_disposition, UserDisposition::Inbox);
        let sib = entries.iter().find(|e| e.relative_path == "Sibling").unwrap();
        assert_eq!(sib.user_disposition, UserDisposition::Inbox);
    }

    #[test]
    fn signoff_nfc_nfd_rename_preserves_ignored_disposition() {
        let scratch = Scratch::new();
        let db_path = scratch.path().join("signoff-nfc-nfd.db");
        let store = SkillStore::new(&db_path).unwrap();

        let nfc_name = "caf\u{00e9}";
        let nfd_name = "cafe\u{0301}";
        let root = scratch.path().join("hermes-nfc-nfd");
        write_skill(&root.join(nfc_name), "cafe", "# cafe body");

        let target = register_agent_instance_target_internal(
            &store,
            "hermes",
            "profile:nfcnfd",
            "Hermes (nfcnfd)",
            &root.to_string_lossy(),
            true,
            Some("copy".to_string()),
        )
        .unwrap();

        // Force case-insensitive / normalizing volume policy (`R2-03`).
        let _ci_guard = target_registry::set_test_case_insensitive_override(|_| Some(true));

        scan_deployment_target_internal(&store, &target.id).unwrap();
        let entries_before = store.list_target_entries(Some(&target.id)).unwrap();
        assert_eq!(entries_before.len(), 1);
        let before = entries_before[0].clone();
        set_inbox_entry_disposition_internal(&store, &before.id, UserDisposition::Ignored).unwrap();

        let tmp_name = root.join("cafe_tmp_rename");
        fs::rename(root.join(&before.relative_path), &tmp_name).unwrap();
        fs::rename(&tmp_name, root.join(nfd_name)).unwrap();

        assert!(scan_deployment_target_internal(&store, &target.id).unwrap().complete);
        let fresh_store = SkillStore::new(&db_path).unwrap();
        assert!(scan_deployment_target_internal(&fresh_store, &target.id).unwrap().complete);

        let entries_after = fresh_store.list_target_entries(Some(&target.id)).unwrap();
        assert_eq!(
            entries_after.len(),
            1,
            "NFC -> NFD rename on an insensitive volume must update the single row in place, got: {:?}",
            entries_after
                .iter()
                .map(|e| (&e.relative_path, e.user_disposition))
                .collect::<Vec<_>>()
        );
        let after = &entries_after[0];
        assert_eq!(after.id, before.id);
        assert_eq!(after.first_seen_at, before.first_seen_at);
        assert_eq!(after.user_disposition, UserDisposition::Ignored);
        assert_eq!(
            target_registry::fold_relative_path_for_fs(&after.relative_path, true),
            target_registry::fold_relative_path_for_fs(nfc_name, true)
        );
        #[cfg(not(target_os = "macos"))]
        assert_eq!(after.relative_path, nfd_name);
    }

    #[test]
    fn signoff_coexisting_nfc_and_nfd_dirs_preserve_both_ids_and_dispositions() {
        let scratch = Scratch::new();
        let db_path = scratch.path().join("signoff-coexist-nfc-nfd.db");
        let store = SkillStore::new(&db_path).unwrap();

        let nfc_name = "caf\u{00e9}";
        let nfd_name = "cafe\u{0301}";
        let root = scratch.path().join("hermes-coexist-nfc-nfd");
        write_skill(&root.join(nfc_name), "cafe-nfc", "# nfc body");
        write_skill(&root.join(nfd_name), "cafe-nfd", "# nfd body");

        let target = register_agent_instance_target_internal(
            &store,
            "hermes",
            "profile:coexist-nfcnfd",
            "Hermes (coexist-nfcnfd)",
            &root.to_string_lossy(),
            true,
            Some("copy".to_string()),
        )
        .unwrap();

        // On Windows NTFS, `dir_uses_case_insensitive_fs` is naturally `true`; on
        // non-Windows, force `true` so Linux CI exercises the same folded-collision branch.
        #[cfg(not(windows))]
        let _ci_guard = target_registry::set_test_case_insensitive_override(|_| Some(true));
        #[cfg(windows)]
        assert!(target_registry::dir_uses_case_insensitive_fs(
            &target.skills_dir
        ));

        let initial = scan_deployment_target_internal(&store, &target.id).unwrap();
        assert!(initial.complete);
        let entries_before = store.list_target_entries(Some(&target.id)).unwrap();
        #[cfg(target_os = "macos")]
        if entries_before.len() < 2 {
            // APFS normalizes NFC and NFD onto one directory entry, so coexistence is impossible.
            return;
        }
        assert_eq!(
            entries_before.len(),
            2,
            "both NFC and NFD directories must coexist as separate target_entries"
        );
        let nfc_before = entries_before
            .iter()
            .find(|e| e.relative_path == nfc_name)
            .expect("NFC entry must exist")
            .clone();
        let nfd_before = entries_before
            .iter()
            .find(|e| e.relative_path == nfd_name)
            .expect("NFD entry must exist")
            .clone();
        assert_ne!(nfc_before.id, nfd_before.id);

        set_inbox_entry_disposition_internal(&store, &nfc_before.id, UserDisposition::Ignored)
            .unwrap();
        set_inbox_entry_disposition_internal(
            &store,
            &nfd_before.id,
            UserDisposition::ExternalOwned,
        )
        .unwrap();

        // Preview and unchanged rescan must preserve both rows without pruning either.
        let preview = scan_deployment_target_preview_internal(&store, &target).unwrap();
        assert!(preview.complete);
        assert_eq!(preview.pruned_entries, 0);

        let rescan = scan_deployment_target_internal(&store, &target.id).unwrap();
        assert!(rescan.complete);
        assert_eq!(rescan.pruned_entries, 0);

        // Reopen SQLite and verify both original IDs and dispositions survive intact.
        let fresh_store = SkillStore::new(&db_path).unwrap();
        let entries_after = fresh_store.list_target_entries(Some(&target.id)).unwrap();
        assert_eq!(entries_after.len(), 2);
        let nfc_after = entries_after
            .iter()
            .find(|e| e.relative_path == nfc_name)
            .expect("NFC entry must survive rescan");
        let nfd_after = entries_after
            .iter()
            .find(|e| e.relative_path == nfd_name)
            .expect("NFD entry must survive rescan");
        assert_eq!(nfc_after.id, nfc_before.id);
        assert_eq!(nfc_after.first_seen_at, nfc_before.first_seen_at);
        assert_eq!(nfc_after.user_disposition, UserDisposition::Ignored);
        assert_eq!(nfd_after.id, nfd_before.id);
        assert_eq!(nfd_after.first_seen_at, nfd_before.first_seen_at);
        assert_eq!(nfd_after.user_disposition, UserDisposition::ExternalOwned);
    }

    /// Returns `true` when the host filesystem keeps `a` and `b` under `root` as distinct
    /// directory entries rather than aliasing both spellings onto one physical inode
    /// (e.g. macOS case-insensitive APFS folds `ß` to `ss` and normalizes NFC/NFD).
    fn host_fs_supports_distinct_siblings(root: &Path, a: &str, b: &str) -> bool {
        assert!(
            fs::symlink_metadata(root.join(a)).is_ok(),
            "distinct-sibling probe requires `{a}` to exist under {}",
            root.display()
        );
        let distinct = !target_registry::paths_are_physical_aliases_on_disk(root, a, b);
        #[cfg(any(windows, target_os = "linux"))]
        assert!(
            distinct,
            "expected Windows/Linux host filesystem to keep `{a}` and `{b}` distinct under {}",
            root.display()
        );
        distinct
    }

    #[test]
    fn signoff_eszett_to_ss_rename_preserves_ignored_disposition() {
        let scratch = Scratch::new();
        let db_path = scratch.path().join("signoff-eszett-rename.db");
        let store = SkillStore::new(&db_path).unwrap();

        let eszett = "Stra\u{00df}e";
        let ss_upper = "STRASSE";
        let root = scratch.path().join("hermes-eszett-rename");
        write_skill(&root.join(eszett), "strasse-eszett", "# eszett body");

        let target = register_agent_instance_target_internal(
            &store,
            "hermes",
            "profile:eszett-rename",
            "Hermes (eszett-rename)",
            &root.to_string_lossy(),
            true,
            Some("copy".to_string()),
        )
        .unwrap();

        #[cfg(not(windows))]
        let _ci_guard = target_registry::set_test_case_insensitive_override(|_| Some(true));
        #[cfg(windows)]
        assert!(target_registry::dir_uses_case_insensitive_fs(
            &target.skills_dir
        ));

        assert!(scan_deployment_target_internal(&store, &target.id).unwrap().complete);
        let entries_before = store.list_target_entries(Some(&target.id)).unwrap();
        assert_eq!(entries_before.len(), 1);
        let before = entries_before[0].clone();
        assert_eq!(before.relative_path, eszett);
        set_inbox_entry_disposition_internal(&store, &before.id, UserDisposition::Ignored).unwrap();

        // Single-inode replacement: remove `Straße` completely before creating `STRASSE`,
        // exercising Pass B folded-rename matching on Windows NTFS, Linux ext4, and macOS APFS.
        fs::remove_dir_all(root.join(eszett)).unwrap();
        write_skill(&root.join(ss_upper), "strasse-upper", "# upper body");

        let preview = scan_deployment_target_preview_internal(&store, &target).unwrap();
        assert!(preview.complete);
        assert_eq!(preview.pruned_entries, 0);

        let rescan = scan_deployment_target_internal(&store, &target.id).unwrap();
        assert!(rescan.complete);
        assert_eq!(rescan.pruned_entries, 0);

        let fresh_store = SkillStore::new(&db_path).unwrap();
        assert!(scan_deployment_target_internal(&fresh_store, &target.id).unwrap().complete);
        let entries_after = fresh_store.list_target_entries(Some(&target.id)).unwrap();
        assert_eq!(
            entries_after.len(),
            1,
            "Straße -> STRASSE replacement on a case-insensitive volume must update the single row in place, got: {:?}",
            entries_after
                .iter()
                .map(|e| (&e.relative_path, e.user_disposition))
                .collect::<Vec<_>>()
        );
        let after = &entries_after[0];
        assert_eq!(after.id, before.id);
        assert_eq!(after.first_seen_at, before.first_seen_at);
        assert_eq!(after.user_disposition, UserDisposition::Ignored);
        assert_eq!(after.relative_path, ss_upper);
    }

    #[test]
    fn signoff_coexisting_eszett_and_ss_dirs_preserve_both_ids_and_dispositions() {
        let scratch = Scratch::new();
        central_repo::ensure_central_repo(false).unwrap();
        let db_path = scratch.path().join("signoff-coexist-eszett.db");
        let store = SkillStore::new(&db_path).unwrap();

        let eszett = "Stra\u{00df}e";
        let ss_upper = "STRASSE";
        let root = scratch.path().join("hermes-coexist-eszett");
        write_skill(&root.join(eszett), "strasse-eszett", "# eszett body");
        write_skill(&root.join(ss_upper), "strasse-upper", "# upper body");
        if !host_fs_supports_distinct_siblings(&root, eszett, ss_upper) {
            return;
        }

        let target = register_agent_instance_target_internal(
            &store,
            "hermes",
            "profile:coexist-eszett",
            "Hermes (coexist-eszett)",
            &root.to_string_lossy(),
            true,
            Some("copy".to_string()),
        )
        .unwrap();

        #[cfg(not(windows))]
        let _ci_guard = target_registry::set_test_case_insensitive_override(|_| Some(true));
        #[cfg(windows)]
        assert!(target_registry::dir_uses_case_insensitive_fs(
            &target.skills_dir
        ));

        let initial = scan_deployment_target_internal(&store, &target.id).unwrap();
        assert!(initial.complete);
        let entries_before = store.list_target_entries(Some(&target.id)).unwrap();
        assert_eq!(
            entries_before.len(),
            2,
            "both Straße and STRASSE directories must coexist as separate target_entries"
        );
        let eszett_before = entries_before
            .iter()
            .find(|e| e.relative_path == eszett)
            .expect("Straße entry must exist")
            .clone();
        let ss_before = entries_before
            .iter()
            .find(|e| e.relative_path == ss_upper)
            .expect("STRASSE entry must exist")
            .clone();
        assert_ne!(eszett_before.id, ss_before.id);

        set_inbox_entry_disposition_internal(&store, &eszett_before.id, UserDisposition::Ignored)
            .unwrap();
        set_inbox_entry_disposition_internal(
            &store,
            &ss_before.id,
            UserDisposition::ExternalOwned,
        )
        .unwrap();

        let preview = scan_deployment_target_preview_internal(&store, &target).unwrap();
        assert!(preview.complete);
        assert_eq!(preview.pruned_entries, 0);

        let rescan = scan_deployment_target_internal(&store, &target.id).unwrap();
        assert!(rescan.complete);
        assert_eq!(rescan.pruned_entries, 0);

        // Reopen SQLite and verify both original IDs and dispositions survive intact.
        {
            let fresh_store = SkillStore::new(&db_path).unwrap();
            let entries_after = fresh_store.list_target_entries(Some(&target.id)).unwrap();
            assert_eq!(entries_after.len(), 2);
            let eszett_after = entries_after
                .iter()
                .find(|e| e.relative_path == eszett)
                .expect("Straße entry must survive rescan");
            let ss_after = entries_after
                .iter()
                .find(|e| e.relative_path == ss_upper)
                .expect("STRASSE entry must survive rescan");
            assert_eq!(eszett_after.id, eszett_before.id);
            assert_eq!(eszett_after.first_seen_at, eszett_before.first_seen_at);
            assert_eq!(eszett_after.user_disposition, UserDisposition::Ignored);
            assert_eq!(ss_after.id, ss_before.id);
            assert_eq!(ss_after.first_seen_at, ss_before.first_seen_at);
            assert_eq!(ss_after.user_disposition, UserDisposition::ExternalOwned);
        }

        // Verify `link_identical_for_target` on coexisting `Straße` + `STRASSE`:
        // 1. Linking library-matched `Straße` respects `STRASSE`'s separate ExternalOwned identity.
        let lib_skill = insert_managed_skill(&store, "strasse-lib", "# shared strasse content");
        let link_root_a = scratch.path().join("hermes-link-a");
        write_skill(&link_root_a.join(eszett), "strasse-lib", "# shared strasse content");
        write_skill(&link_root_a.join(ss_upper), "strasse-lib", "# shared strasse content");
        let target_a = register_agent_instance_target_internal(
            &store,
            "hermes",
            "profile:coexist-link-a",
            "Hermes (coexist-link-a)",
            &link_root_a.to_string_lossy(),
            true,
            Some("copy".to_string()),
        )
        .unwrap();
        assert!(scan_deployment_target_internal(&store, &target_a.id).unwrap().complete);
        let a_entries = store.list_target_entries(Some(&target_a.id)).unwrap();
        assert_eq!(a_entries.len(), 2);
        let a_ss = a_entries
            .iter()
            .find(|e| e.relative_path == ss_upper)
            .unwrap()
            .clone();
        set_inbox_entry_disposition_internal(&store, &a_ss.id, UserDisposition::ExternalOwned)
            .unwrap();

        let report_a = target_sync::link_identical_for_target(&store, Some(&target_a.id), false)
            .unwrap();
        assert!(report_a.ok, "link_identical failed: {:?}", report_a.failed);
        assert_eq!(report_a.linked.len(), 1);
        assert_eq!(report_a.linked[0].relative_path, eszett);
        assert!(matches!(
            sync_engine::entry_kind(&link_root_a.join(eszett)).unwrap(),
            sync_engine::EntryKind::Symlink | sync_engine::EntryKind::Junction
        ));
        assert_eq!(
            sync_engine::entry_kind(&link_root_a.join(ss_upper)).unwrap(),
            sync_engine::EntryKind::Other,
            "STRASSE must remain an untouched real directory"
        );
        let a_entries_after = store.list_target_entries(Some(&target_a.id)).unwrap();
        assert_eq!(a_entries_after.len(), 1);
        assert_eq!(a_entries_after[0].id, a_ss.id);
        assert_eq!(a_entries_after[0].relative_path, ss_upper);
        assert_eq!(
            a_entries_after[0].user_disposition,
            UserDisposition::ExternalOwned
        );

        // Rescanning after linking must keep both the `Straße` deployment and `STRASSE` entry.
        assert!(scan_deployment_target_internal(&store, &target_a.id).unwrap().complete);
        let a_deps_after = store.list_deployments_for_target(&target_a.id).unwrap();
        assert_eq!(a_deps_after.len(), 1);
        assert_eq!(a_deps_after[0].relative_path, eszett);
        assert_eq!(a_deps_after[0].status, "ok");
        let a_entries_rescan = store.list_target_entries(Some(&target_a.id)).unwrap();
        assert_eq!(a_entries_rescan.len(), 1);
        assert_eq!(a_entries_rescan[0].id, a_ss.id);
        assert_eq!(
            a_entries_rescan[0].user_disposition,
            UserDisposition::ExternalOwned
        );

        // 2. Vice versa: tracked copy `STRASSE` converts while coexisting `Straße` stays Ignored,
        //    and an unmanaged Inbox `STRASSE` is not suppressed by a coexisting `Straße` deployment.
        let link_root_b = scratch.path().join("hermes-link-b");
        write_skill(&link_root_b.join(eszett), "strasse-lib", "# shared strasse content");
        write_skill(&link_root_b.join(ss_upper), "strasse-lib", "# shared strasse content");
        let target_b = register_agent_instance_target_internal(
            &store,
            "hermes",
            "profile:coexist-link-b",
            "Hermes (coexist-link-b)",
            &link_root_b.to_string_lossy(),
            true,
            Some("copy".to_string()),
        )
        .unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        store
            .upsert_deployment(&DeploymentRecord {
                id: "dep-coexist-ss".to_string(),
                skill_id: lib_skill.id.clone(),
                target_id: target_b.id.clone(),
                relative_path: ss_upper.to_string(),
                target_path: link_root_b.join(ss_upper).to_string_lossy().to_string(),
                mode: "copy".to_string(),
                enabled: true,
                status: "ok".to_string(),
                synced_at: Some(now),
                last_error: None,
                source_hash: lib_skill.content_hash.clone(),
                deployed_tree_oid: None,
            })
            .unwrap();
        assert!(scan_deployment_target_internal(&store, &target_b.id).unwrap().complete);
        let b_entries = store.list_target_entries(Some(&target_b.id)).unwrap();
        assert_eq!(b_entries.len(), 1);
        assert_eq!(b_entries[0].relative_path, eszett);
        let b_eszett_id = b_entries[0].id.clone();
        set_inbox_entry_disposition_internal(&store, &b_eszett_id, UserDisposition::Ignored)
            .unwrap();

        let report_b = target_sync::link_identical_for_target(&store, Some(&target_b.id), false)
            .unwrap();
        assert!(report_b.ok, "link_identical failed: {:?}", report_b.failed);
        assert_eq!(report_b.linked.len(), 1);
        assert_eq!(report_b.linked[0].relative_path, ss_upper);
        assert!(matches!(
            sync_engine::entry_kind(&link_root_b.join(ss_upper)).unwrap(),
            sync_engine::EntryKind::Symlink | sync_engine::EntryKind::Junction
        ));
        assert_eq!(
            sync_engine::entry_kind(&link_root_b.join(eszett)).unwrap(),
            sync_engine::EntryKind::Other,
            "Ignored Straße must remain untouched when tracked copy STRASSE is linked"
        );
        let b_entries_after = store.list_target_entries(Some(&target_b.id)).unwrap();
        assert_eq!(b_entries_after.len(), 1);
        assert_eq!(b_entries_after[0].id, b_eszett_id);
        assert_eq!(b_entries_after[0].user_disposition, UserDisposition::Ignored);

        // Now flip `Straße` back to Inbox and verify `link_identical_for_target` does not
        // suppress it behind the coexisting `STRASSE` symlink deployment.
        set_inbox_entry_disposition_internal(&store, &b_eszett_id, UserDisposition::Inbox).unwrap();
        let report_b2 = target_sync::link_identical_for_target(&store, Some(&target_b.id), false)
            .unwrap();
        assert!(report_b2.ok, "second link_identical failed: {:?}", report_b2.failed);
        assert_eq!(report_b2.linked.len(), 1);
        assert_eq!(report_b2.linked[0].relative_path, eszett);
        let b_deps_both = store.list_deployments_for_target(&target_b.id).unwrap();
        assert_eq!(
            b_deps_both.len(),
            2,
            "both Straße and STRASSE deployments must coexist in SQLite"
        );
    }

    #[test]
    fn signoff_still_present_non_skill_dir_does_not_transfer_ignored_to_folded_sibling() {
        let scratch = Scratch::new();
        let db_path = scratch.path().join("signoff-non-skill-sibling.db");
        let store = SkillStore::new(&db_path).unwrap();

        let eszett = "Stra\u{00df}e";
        let ss_upper = "STRASSE";
        let root = scratch.path().join("hermes-non-skill-sibling");
        write_skill(&root.join(eszett), "strasse-eszett", "# eszett body");
        if !host_fs_supports_distinct_siblings(&root, eszett, ss_upper) {
            return;
        }

        let target = register_agent_instance_target_internal(
            &store,
            "hermes",
            "profile:non-skill-sibling",
            "Hermes (non-skill-sibling)",
            &root.to_string_lossy(),
            true,
            Some("copy".to_string()),
        )
        .unwrap();

        #[cfg(not(windows))]
        let _ci_guard = target_registry::set_test_case_insensitive_override(|_| Some(true));
        #[cfg(windows)]
        assert!(target_registry::dir_uses_case_insensitive_fs(
            &target.skills_dir
        ));

        assert!(scan_deployment_target_internal(&store, &target.id).unwrap().complete);
        let initial_entries = store.list_target_entries(Some(&target.id)).unwrap();
        assert_eq!(initial_entries.len(), 1);
        let before_eszett = initial_entries[0].clone();
        assert_eq!(before_eszett.relative_path, eszett);
        set_inbox_entry_disposition_internal(&store, &before_eszett.id, UserDisposition::Ignored)
            .unwrap();

        // Rename `Straße/SKILL.md` -> `Straße/SKILL.saved` so `Straße/` stays on disk
        // as a non-skill directory, then add a separate valid `STRASSE/SKILL.md`.
        fs::rename(
            root.join(eszett).join("SKILL.md"),
            root.join(eszett).join("SKILL.saved"),
        )
        .unwrap();
        write_skill(&root.join(ss_upper), "strasse-upper", "# upper body");

        let preview = scan_deployment_target_preview_internal(&store, &target).unwrap();
        assert!(preview.complete);
        assert_eq!(preview.pruned_entries, 0);

        let rescan = scan_deployment_target_internal(&store, &target.id).unwrap();
        assert!(rescan.complete);
        assert_eq!(rescan.pruned_entries, 0);

        let fresh_store = SkillStore::new(&db_path).unwrap();
        let entries_after = fresh_store.list_target_entries(Some(&target.id)).unwrap();
        assert_eq!(
            entries_after.len(),
            2,
            "still-present non-skill Straße must keep its Ignored row while STRASSE gets a new Inbox row, got: {:?}",
            entries_after
                .iter()
                .map(|e| (&e.id, &e.relative_path, e.user_disposition))
                .collect::<Vec<_>>()
        );

        let eszett_after = entries_after
            .iter()
            .find(|e| e.relative_path == eszett)
            .expect("Straße row must survive intact");
        let ss_after = entries_after
            .iter()
            .find(|e| e.relative_path == ss_upper)
            .expect("STRASSE row must be created");
        assert_eq!(eszett_after.id, before_eszett.id);
        assert_eq!(eszett_after.first_seen_at, before_eszett.first_seen_at);
        assert_eq!(eszett_after.user_disposition, UserDisposition::Ignored);
        assert_ne!(ss_after.id, before_eszett.id);
        assert_eq!(ss_after.user_disposition, UserDisposition::Inbox);
    }

    #[test]
    fn signoff_removing_one_folded_deployment_sibling_keeps_survivor_ok_and_marks_removed_missing() {
        let scratch = Scratch::new();
        central_repo::ensure_central_repo(false).unwrap();
        let db_path = scratch.path().join("signoff-folded-dep-remove.db");
        let store = SkillStore::new(&db_path).unwrap();

        let eszett = "Stra\u{00df}e";
        let ss_upper = "STRASSE";
        let lib_skill = insert_managed_skill(&store, "strasse-dep-lib", "# shared dep content");
        let root = scratch.path().join("hermes-folded-dep-remove");
        write_skill(&root.join(eszett), "strasse-dep-lib", "# shared dep content");
        write_skill(&root.join(ss_upper), "strasse-dep-lib", "# shared dep content");
        if !host_fs_supports_distinct_siblings(&root, eszett, ss_upper) {
            return;
        }

        let target = register_agent_instance_target_internal(
            &store,
            "hermes",
            "profile:folded-dep-remove",
            "Hermes (folded-dep-remove)",
            &root.to_string_lossy(),
            true,
            Some("copy".to_string()),
        )
        .unwrap();

        #[cfg(not(windows))]
        let _ci_guard = target_registry::set_test_case_insensitive_override(|_| Some(true));
        #[cfg(windows)]
        assert!(target_registry::dir_uses_case_insensitive_fs(
            &target.skills_dir
        ));

        let now = chrono::Utc::now().timestamp_millis();
        store
            .upsert_deployment(&DeploymentRecord {
                id: "dep-surviving".to_string(),
                skill_id: lib_skill.id.clone(),
                target_id: target.id.clone(),
                relative_path: eszett.to_string(),
                target_path: root.join(eszett).to_string_lossy().to_string(),
                mode: "copy".to_string(),
                enabled: true,
                status: "ok".to_string(),
                synced_at: Some(now),
                last_error: None,
                source_hash: lib_skill.content_hash.clone(),
                deployed_tree_oid: None,
            })
            .unwrap();
        store
            .upsert_deployment(&DeploymentRecord {
                id: "dep-removed".to_string(),
                skill_id: lib_skill.id.clone(),
                target_id: target.id.clone(),
                relative_path: ss_upper.to_string(),
                target_path: root.join(ss_upper).to_string_lossy().to_string(),
                mode: "copy".to_string(),
                enabled: true,
                status: "ok".to_string(),
                synced_at: Some(now),
                last_error: None,
                source_hash: lib_skill.content_hash.clone(),
                deployed_tree_oid: None,
            })
            .unwrap();

        let initial_deps = store.list_deployments_for_target(&target.id).unwrap();
        assert_eq!(initial_deps.len(), 2);

        // Remove only `STRASSE` from disk, leaving `Straße/SKILL.md` intact.
        fs::remove_dir_all(root.join(ss_upper)).unwrap();
        assert!(scan_deployment_target_internal(&store, &target.id).unwrap().complete);

        {
            let fresh_store = SkillStore::new(&db_path).unwrap();
            let deps_after_one = fresh_store.list_deployments_for_target(&target.id).unwrap();
            assert_eq!(
                deps_after_one.len(),
                2,
                "both deployment rows must survive when one folded sibling is removed: {:?}",
                deps_after_one
                    .iter()
                    .map(|d| (&d.id, &d.relative_path, &d.status))
                    .collect::<Vec<_>>()
            );
            let surviving = deps_after_one
                .iter()
                .find(|d| d.relative_path == eszett)
                .expect("Straße deployment must remain");
            let removed = deps_after_one
                .iter()
                .find(|d| d.relative_path == ss_upper)
                .expect("STRASSE deployment must remain");
            assert_eq!(surviving.id, "dep-surviving");
            assert_eq!(surviving.status, "ok");
            assert_eq!(removed.id, "dep-removed");
            assert_eq!(removed.status, "missing");
        }

        // Remove the surviving `Straße` as well; both rows must stay intact and become `missing`.
        fs::remove_dir_all(root.join(eszett)).unwrap();
        assert!(scan_deployment_target_internal(&store, &target.id).unwrap().complete);

        let fresh_store_both = SkillStore::new(&db_path).unwrap();
        let deps_after_both = fresh_store_both
            .list_deployments_for_target(&target.id)
            .unwrap();
        assert_eq!(
            deps_after_both.len(),
            2,
            "removing both folded deployment siblings must not delete either row"
        );
        let surviving_both = deps_after_both
            .iter()
            .find(|d| d.relative_path == eszett)
            .expect("Straße deployment must remain when both are missing");
        let removed_both = deps_after_both
            .iter()
            .find(|d| d.relative_path == ss_upper)
            .expect("STRASSE deployment must remain when both are missing");
        assert_eq!(surviving_both.id, "dep-surviving");
        assert_eq!(surviving_both.status, "missing");
        assert_eq!(removed_both.id, "dep-removed");
        assert_eq!(removed_both.status, "missing");
    }

    #[test]
    fn signoff_vanished_protected_folded_sibling_survives_and_does_not_block_live_link_or_adopt() {
        let scratch = Scratch::new();
        central_repo::ensure_central_repo(false).unwrap();
        let db_path = scratch.path().join("signoff-vanished-protected-sibling.db");
        let store = SkillStore::new(&db_path).unwrap();

        let eszett = "Stra\u{00df}e";
        let ss_upper = "STRASSE";
        let lib_skill = insert_managed_skill(&store, "strasse-vanished-lib", "# vanished test body");

        #[cfg(not(windows))]
        let _ci_guard = target_registry::set_test_case_insensitive_override(|_| Some(true));

        // 1. Unmanaged Inbox `Straße` links cleanly while vanished `ExternalOwned` `STRASSE` survives.
        let root_inbox_link = scratch.path().join("hermes-vanished-inbox-link");
        write_skill(
            &root_inbox_link.join(eszett),
            "strasse-vanished-lib",
            "# vanished test body",
        );
        write_skill(
            &root_inbox_link.join(ss_upper),
            "strasse-vanished-lib",
            "# vanished test body",
        );
        if !host_fs_supports_distinct_siblings(&root_inbox_link, eszett, ss_upper) {
            return;
        }
        let target_inbox_link = register_agent_instance_target_internal(
            &store,
            "hermes",
            "profile:vanished-inbox-link",
            "Hermes (vanished-inbox-link)",
            &root_inbox_link.to_string_lossy(),
            true,
            Some("copy".to_string()),
        )
        .unwrap();
        #[cfg(windows)]
        assert!(target_registry::dir_uses_case_insensitive_fs(
            &target_inbox_link.skills_dir
        ));

        assert!(scan_deployment_target_internal(&store, &target_inbox_link.id).unwrap().complete);
        let ss_entry_1 = store
            .list_target_entries(Some(&target_inbox_link.id))
            .unwrap()
            .into_iter()
            .find(|e| e.relative_path == ss_upper)
            .expect("STRASSE entry must exist");
        set_inbox_entry_disposition_internal(
            &store,
            &ss_entry_1.id,
            UserDisposition::ExternalOwned,
        )
        .unwrap();
        fs::remove_dir_all(root_inbox_link.join(ss_upper)).unwrap();
        assert!(scan_deployment_target_internal(&store, &target_inbox_link.id).unwrap().complete);

        let link_report_1 =
            target_sync::link_identical_for_target(&store, Some(&target_inbox_link.id), false)
                .unwrap();
        assert!(link_report_1.ok, "link_identical failed: {:?}", link_report_1.failed);
        assert_eq!(link_report_1.linked.len(), 1);
        assert_eq!(link_report_1.linked[0].relative_path, eszett);
        assert!(matches!(
            sync_engine::entry_kind(&root_inbox_link.join(eszett)).unwrap(),
            sync_engine::EntryKind::Symlink | sync_engine::EntryKind::Junction
        ));

        // 2. Tracked copy deployment `Straße` converts cleanly while vanished `Ignored` `STRASSE` survives.
        let root_copy_link = scratch.path().join("hermes-vanished-copy-link");
        write_skill(
            &root_copy_link.join(eszett),
            "strasse-vanished-lib",
            "# vanished test body",
        );
        write_skill(
            &root_copy_link.join(ss_upper),
            "strasse-vanished-lib",
            "# vanished test body",
        );
        let target_copy_link = register_agent_instance_target_internal(
            &store,
            "hermes",
            "profile:vanished-copy-link",
            "Hermes (vanished-copy-link)",
            &root_copy_link.to_string_lossy(),
            true,
            Some("copy".to_string()),
        )
        .unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        store
            .upsert_deployment(&DeploymentRecord {
                id: "dep-live-eszett".to_string(),
                skill_id: lib_skill.id.clone(),
                target_id: target_copy_link.id.clone(),
                relative_path: eszett.to_string(),
                target_path: root_copy_link.join(eszett).to_string_lossy().to_string(),
                mode: "copy".to_string(),
                enabled: true,
                status: "ok".to_string(),
                synced_at: Some(now),
                last_error: None,
                source_hash: lib_skill.content_hash.clone(),
                deployed_tree_oid: None,
            })
            .unwrap();
        assert!(scan_deployment_target_internal(&store, &target_copy_link.id).unwrap().complete);
        let ss_entry_2 = store
            .list_target_entries(Some(&target_copy_link.id))
            .unwrap()
            .into_iter()
            .find(|e| e.relative_path == ss_upper)
            .expect("STRASSE entry must exist");
        set_inbox_entry_disposition_internal(&store, &ss_entry_2.id, UserDisposition::Ignored)
            .unwrap();
        fs::remove_dir_all(root_copy_link.join(ss_upper)).unwrap();
        assert!(scan_deployment_target_internal(&store, &target_copy_link.id).unwrap().complete);

        let link_report_2 =
            target_sync::link_identical_for_target(&store, Some(&target_copy_link.id), false)
                .unwrap();
        assert!(link_report_2.ok, "link_identical failed: {:?}", link_report_2.failed);
        assert_eq!(link_report_2.linked.len(), 1);
        assert_eq!(link_report_2.linked[0].relative_path, eszett);
        assert!(link_report_2.skipped_diverged.is_empty());

        // 3. Vanished `missing` deployment `STRASSE` does not suppress live unmanaged Inbox `Straße`.
        let root_vanished_dep = scratch.path().join("hermes-vanished-dep-suppress");
        write_skill(
            &root_vanished_dep.join(eszett),
            "strasse-vanished-lib",
            "# vanished test body",
        );
        write_skill(
            &root_vanished_dep.join(ss_upper),
            "strasse-vanished-lib",
            "# vanished test body",
        );
        let target_vanished_dep = register_agent_instance_target_internal(
            &store,
            "hermes",
            "profile:vanished-dep-suppress",
            "Hermes (vanished-dep-suppress)",
            &root_vanished_dep.to_string_lossy(),
            true,
            Some("copy".to_string()),
        )
        .unwrap();
        store
            .upsert_deployment(&DeploymentRecord {
                id: "dep-vanished-ss".to_string(),
                skill_id: lib_skill.id.clone(),
                target_id: target_vanished_dep.id.clone(),
                relative_path: ss_upper.to_string(),
                target_path: root_vanished_dep
                    .join(ss_upper)
                    .to_string_lossy()
                    .to_string(),
                mode: "copy".to_string(),
                enabled: true,
                status: "ok".to_string(),
                synced_at: Some(now),
                last_error: None,
                source_hash: lib_skill.content_hash.clone(),
                deployed_tree_oid: None,
            })
            .unwrap();
        assert!(scan_deployment_target_internal(&store, &target_vanished_dep.id).unwrap().complete);
        fs::remove_dir_all(root_vanished_dep.join(ss_upper)).unwrap();
        assert!(scan_deployment_target_internal(&store, &target_vanished_dep.id).unwrap().complete);

        let link_report_3 =
            target_sync::link_identical_for_target(&store, Some(&target_vanished_dep.id), false)
                .unwrap();
        assert!(link_report_3.ok, "link_identical failed: {:?}", link_report_3.failed);
        assert_eq!(link_report_3.linked.len(), 1);
        assert_eq!(link_report_3.linked[0].relative_path, eszett);

        // 4. Adopting live `Straße` succeeds while vanished `Ignored` `STRASSE` survives intact.
        let root_adopt = scratch.path().join("hermes-vanished-adopt");
        write_skill(&root_adopt.join(eszett), "adopt-eszett", "# unique adopt body");
        write_skill(&root_adopt.join(ss_upper), "adopt-upper", "# upper adopt body");
        let target_adopt = register_agent_instance_target_internal(
            &store,
            "hermes",
            "profile:vanished-adopt",
            "Hermes (vanished-adopt)",
            &root_adopt.to_string_lossy(),
            true,
            Some("copy".to_string()),
        )
        .unwrap();
        assert!(scan_deployment_target_internal(&store, &target_adopt.id).unwrap().complete);
        let adopt_entries = store.list_target_entries(Some(&target_adopt.id)).unwrap();
        let ss_adopt_entry = adopt_entries
            .iter()
            .find(|e| e.relative_path == ss_upper)
            .expect("STRASSE adopt entry must exist")
            .clone();
        set_inbox_entry_disposition_internal(&store, &ss_adopt_entry.id, UserDisposition::Ignored)
            .unwrap();
        fs::remove_dir_all(root_adopt.join(ss_upper)).unwrap();
        assert!(scan_deployment_target_internal(&store, &target_adopt.id).unwrap().complete);

        let eszett_adopt_entry = store
            .list_target_entries(Some(&target_adopt.id))
            .unwrap()
            .into_iter()
            .find(|e| e.relative_path == eszett)
            .expect("live Straße Inbox entry must exist");
        let adopted = adopt_target_entry_internal(
            &store,
            &eszett_adopt_entry.id,
            Some("adopted-strasse-live".to_string()),
            Some(false),
            false,
        )
        .unwrap();
        assert!(adopted.skill_id.is_some());
        assert!(adopted.deployment_id.is_some());

        // Reopen SQLite and verify every preserved vanished row & live deployment survived intact.
        let fresh_store = SkillStore::new(&db_path).unwrap();

        let entries_1 = fresh_store
            .list_target_entries(Some(&target_inbox_link.id))
            .unwrap();
        assert_eq!(entries_1.len(), 1);
        assert_eq!(entries_1[0].id, ss_entry_1.id);
        assert_eq!(entries_1[0].relative_path, ss_upper);
        assert_eq!(entries_1[0].user_disposition, UserDisposition::ExternalOwned);

        let entries_2 = fresh_store
            .list_target_entries(Some(&target_copy_link.id))
            .unwrap();
        assert_eq!(entries_2.len(), 1);
        assert_eq!(entries_2[0].id, ss_entry_2.id);
        assert_eq!(entries_2[0].relative_path, ss_upper);
        assert_eq!(entries_2[0].user_disposition, UserDisposition::Ignored);
        let deps_2 = fresh_store
            .list_deployments_for_target(&target_copy_link.id)
            .unwrap();
        assert_eq!(deps_2.len(), 1);
        assert_eq!(deps_2[0].id, "dep-live-eszett");
        assert_eq!(deps_2[0].mode, "symlink");

        let deps_3 = fresh_store
            .list_deployments_for_target(&target_vanished_dep.id)
            .unwrap();
        assert_eq!(deps_3.len(), 2);
        assert!(deps_3
            .iter()
            .any(|d| d.id == "dep-vanished-ss" && d.status == "missing"));
        assert!(deps_3
            .iter()
            .any(|d| d.relative_path == eszett && d.mode == "symlink" && d.status == "ok"));

        let entries_4 = fresh_store
            .list_target_entries(Some(&target_adopt.id))
            .unwrap();
        assert_eq!(entries_4.len(), 1);
        assert_eq!(entries_4[0].id, ss_adopt_entry.id);
        assert_eq!(entries_4[0].relative_path, ss_upper);
        assert_eq!(entries_4[0].user_disposition, UserDisposition::Ignored);
        let deps_4 = fresh_store
            .list_deployments_for_target(&target_adopt.id)
            .unwrap();
        assert_eq!(deps_4.len(), 1);
        assert_eq!(deps_4[0].relative_path, eszett);
        assert_eq!(deps_4[0].status, "ok");
    }

    #[test]
    fn inbox_list_exposes_authoritative_link_eligibility_and_bind_diverged_reconciles() {
        let scratch = Scratch::new();
        central_repo::ensure_central_repo(false).unwrap();
        let store = SkillStore::new(&scratch.path().join("elig-bind.db")).unwrap();

        // Install a central library skill.
        let lib_dir = central_repo::skills_dir().join("matched-skill");
        write_skill(&lib_dir, "matched-skill", "# library version\n");
        let lib_hash = content_hash::hash_directory(&lib_dir).unwrap();
        let lib_skill = SkillRecord {
            id: "s-matched".to_string(),
            name: "matched-skill".to_string(),
            description: Some("desc".to_string()),
            source_type: "local".to_string(),
            source_ref: None,
            source_ref_resolved: None,
            source_subpath: None,
            source_branch: None,
            source_revision: None,
            remote_revision: None,
            central_path: lib_dir.to_string_lossy().to_string(),
            content_hash: Some(lib_hash),
            enabled: true,
            created_at: 1,
            updated_at: 1,
            status: "ok".to_string(),
            update_status: "local_only".to_string(),
            last_checked_at: None,
            last_check_error: None,
        };
        store.insert_skill(&lib_skill).unwrap();

        // 1. Copy-default local Windows Hermes profile with:
        //    - ordinary agent-authored skill (`can_link == true`, `default_binding_mode == "copy"`)
        //    - stock bundled (`can_link == false`)
        //    - edited bundled (`can_link == false`)
        //    - Hub lock entry (`can_link == false`)
        //    - unmanaged `library_diverged` entry matching `s-matched`
        let profile_root = scratch.path().join("hermes-profile-copy");
        fs::create_dir_all(&profile_root).unwrap();
        let authored_dir = profile_root.join("my-new-skill");
        write_skill(&authored_dir, "my-new-skill", "# new\n");
        let bundled_dir = profile_root.join("stock-bundled");
        write_skill(&bundled_dir, "stock-bundled", "# stock\n");
        let edited_bundled_dir = profile_root.join("edited-bundled");
        write_skill(&edited_bundled_dir, "edited-bundled", "# edited\n");
        let hub_dir = profile_root.join("hub-skill");
        write_skill(&hub_dir, "hub-skill", "# hub\n");
        let diverged_dir = profile_root.join("matched-skill");
        write_skill(&diverged_dir, "matched-skill", "# profile diverged edit\n");

        fs::create_dir_all(profile_root.join(".hub")).unwrap();
        fs::write(
            profile_root.join(".hub/lock.json"),
            r#"{"skills":{"hub-skill":{"name":"hub-skill"}}}"#,
        )
        .unwrap();

        let profile_target = DeploymentTargetRecord {
            id: "instance:hermes:profile:copy-default".to_string(),
            kind: TargetKind::AgentInstance,
            agent_key: "hermes".to_string(),
            instance_key: Some("profile:copy-default".to_string()),
            project_id: None,
            display_name: "Hermes (CopyDefault)".to_string(),
            skills_dir: profile_root.to_string_lossy().to_string(),
            disabled_dir: None,
            recursive_scan: true,
            sync_mode_override: Some("copy".to_string()),
            auto_link_identical: false,
            discovery_source: "manual".to_string(),
            enabled: true,
            hidden: false,
            created_at: 1,
            updated_at: 1,
        };
        store.upsert_deployment_target(&profile_target).unwrap();

        let mk_entry = |id: &str, rel: &str, path: &Path, cls: OwnershipClass, matched: Option<&str>| {
            TargetEntryRecord {
                id: id.to_string(),
                target_id: profile_target.id.clone(),
                relative_path: rel.to_string(),
                found_path: path.to_string_lossy().to_string(),
                frontmatter_name: Some(rel.to_string()),
                fingerprint: None,
                ownership_class: cls,
                matched_skill_id: matched.map(str::to_string),
                user_disposition: UserDisposition::Inbox,
                owner_hint: None,
                link_target: None,
                first_seen_at: 1,
                last_seen_at: 1,
            }
        };
        store
            .upsert_target_entry(&mk_entry(
                "e-authored",
                "my-new-skill",
                &authored_dir,
                OwnershipClass::AgentAuthored,
                None,
            ))
            .unwrap();
        store
            .upsert_target_entry(&mk_entry(
                "e-bundled",
                "stock-bundled",
                &bundled_dir,
                OwnershipClass::VendorBundled,
                None,
            ))
            .unwrap();
        store
            .upsert_target_entry(&mk_entry(
                "e-edited-bundled",
                "edited-bundled",
                &edited_bundled_dir,
                OwnershipClass::VendorBundledEdited,
                None,
            ))
            .unwrap();
        store
            .upsert_target_entry(&mk_entry(
                "e-hub",
                "hub-skill",
                &hub_dir,
                OwnershipClass::AgentAuthored, // even before rescan, live `.hub/lock.json` blocks!
                None,
            ))
            .unwrap();
        store
            .upsert_target_entry(&mk_entry(
                "e-diverged",
                "matched-skill",
                &diverged_dir,
                OwnershipClass::LibraryDiverged,
                Some(&lib_skill.id),
            ))
            .unwrap();

        // 2. Shared `.agents/skills` project dir grouped under `cline` with Antigravity installed & enabled.
        fs::create_dir_all(scratch.path().join("home").join(".gemini").join("antigravity")).unwrap();
        let proj_skills = scratch.path().join("shared-proj/.agents/skills");
        let shared_skill = proj_skills.join("proj-s");
        write_skill(&shared_skill, "proj-s", "# proj\n");
        let shared_target = DeploymentTargetRecord {
            id: "project:p-shared:.agents/skills".to_string(),
            kind: TargetKind::ProjectDir,
            agent_key: "cline".to_string(),
            instance_key: Some(".agents/skills".to_string()),
            project_id: None,
            display_name: "shared-proj (.agents/skills)".to_string(),
            skills_dir: proj_skills.to_string_lossy().to_string(),
            disabled_dir: None,
            recursive_scan: true,
            sync_mode_override: None,
            auto_link_identical: false,
            discovery_source: "project".to_string(),
            enabled: true,
            hidden: false,
            created_at: 1,
            updated_at: 1,
        };
        store.upsert_deployment_target(&shared_target).unwrap();
        store
            .upsert_target_entry(&TargetEntryRecord {
                id: "e-shared-agy".to_string(),
                target_id: shared_target.id.clone(),
                relative_path: "proj-s".to_string(),
                found_path: shared_skill.to_string_lossy().to_string(),
                frontmatter_name: Some("proj-s".to_string()),
                fingerprint: None,
                ownership_class: OwnershipClass::AgentAuthored,
                matched_skill_id: None,
                user_disposition: UserDisposition::Inbox,
                owner_hint: None,
                link_target: None,
                first_seen_at: 1,
                last_seen_at: 1,
            })
            .unwrap();

        // 3. WSL UNC target (all spellings: `\\wsl.localhost\`, `//wsl$/`, `\\?\UNC\wsl.localhost\`).
        struct ResetWsl;
        impl Drop for ResetWsl {
            fn drop(&mut self) {
                hermes_profiles::set_test_running_wsl_distros(None);
            }
        }
        hermes_profiles::set_test_running_wsl_distros(Some(vec![]));
        let _wsl_guard = ResetWsl;
        for (idx, wsl_root) in [
            r"\\wsl.localhost\ubuntu\home\u\.hermes\skills",
            r"//wsl$/ubuntu/home/u/.hermes/skills",
            r"\\?\UNC\wsl.localhost\ubuntu\home\u\.hermes\skills",
        ]
        .iter()
        .enumerate()
        {
            let tid = format!("instance:hermes:wsl:elig:{idx}");
            store
                .upsert_deployment_target(&DeploymentTargetRecord {
                    id: tid.clone(),
                    kind: TargetKind::AgentInstance,
                    agent_key: "hermes".to_string(),
                    instance_key: Some(format!("wsl:{idx}")),
                    project_id: None,
                    display_name: format!("WSL {idx}"),
                    skills_dir: (*wsl_root).to_string(),
                    disabled_dir: None,
                    recursive_scan: true,
                    sync_mode_override: Some("copy".to_string()),
                    auto_link_identical: false,
                    discovery_source: "manual".to_string(),
                    enabled: true,
                    hidden: false,
                    created_at: 1,
                    updated_at: 1,
                })
                .unwrap();
            store
                .upsert_target_entry(&TargetEntryRecord {
                    id: format!("e-wsl-{idx}"),
                    target_id: tid,
                    relative_path: "wsl-skill".to_string(),
                    found_path: format!("{wsl_root}/wsl-skill"),
                    frontmatter_name: Some("wsl-skill".to_string()),
                    fingerprint: None,
                    ownership_class: OwnershipClass::AgentAuthored,
                    matched_skill_id: None,
                    user_disposition: UserDisposition::Inbox,
                    owner_hint: None,
                    link_target: None,
                    first_seen_at: 1,
                    last_seen_at: 1,
                })
                .unwrap();
        }

        let listed = list_inbox_items_internal(&store, None, true, false).unwrap();
        let by_id = |id: &str| {
            listed
                .items
                .iter()
                .find(|item| item.id == id)
                .unwrap_or_else(|| panic!("missing inbox item {id}"))
        };

        // Copy-default local Hermes profile allows explicit Adopt & Link opt-in!
        let authored = by_id("e-authored");
        assert!(authored.can_link, "local copy-default Hermes profile must allow explicit opt-in link");
        assert!(authored.cannot_link_reason.is_none());
        assert_eq!(authored.default_binding_mode, "copy");

        // Stock bundled, edited bundled, and Hub lock all forbid linking.
        assert!(!by_id("e-bundled").can_link);
        assert!(by_id("e-bundled").cannot_link_reason.is_some());
        assert!(!by_id("e-edited-bundled").can_link);
        assert!(by_id("e-edited-bundled").cannot_link_reason.is_some());
        assert!(!by_id("e-hub").can_link);
        assert!(by_id("e-hub").cannot_link_reason.is_some());

        // Shared `.agents/skills` with Antigravity enabled forbids linking.
        let shared = by_id("e-shared-agy");
        assert!(!shared.can_link);
        assert!(shared
            .cannot_link_reason
            .as_deref()
            .unwrap_or("")
            .contains("Antigravity"));

        // Every WSL UNC spelling forbids linking without waking WSL.
        for idx in 0..3 {
            let item = by_id(&format!("e-wsl-{idx}"));
            assert!(!item.can_link);
            assert!(item
                .cannot_link_reason
                .as_deref()
                .unwrap_or("")
                .contains("WSL"));
        }

        // 4. Bind unmanaged `library_diverged` entry as tracked copy -> DivergedNoBase -> Pull with force stamps `deployed_tree_oid`!
        let bound = bind_diverged_inbox_entry_as_copy_internal(&store, "e-diverged").unwrap();
        assert_eq!(bound.state, target_sync::TargetSyncState::DivergedNoBase);
        assert_eq!(bound.skill_id, lib_skill.id);
        assert_eq!(bound.mode, "copy");
        assert!(bound.deployed_tree_oid.is_none());
        assert!(
            store.get_target_entry("e-diverged").unwrap().is_none(),
            "inbox entry must be atomically deleted when bound"
        );

        let pulled =
            target_sync::pull_from_target(&store, &bound.deployment_id, true, false).unwrap();
        assert!(pulled.ok);
        assert_eq!(pulled.state_after, target_sync::TargetSyncState::InSync);
        assert!(
            pulled.deployed_tree_oid.is_some(),
            "reconciling a bound diverged entry must stamp deployed_tree_oid"
        );
        assert!(fs::read_to_string(lib_dir.join("SKILL.md"))
            .unwrap()
            .contains("profile diverged edit"));
    }

    #[test]
    fn list_inbox_items_marks_moved_root_entries_stale_without_probing_old_root_m5() {
        let scratch = Scratch::new();
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();

        struct ResetWsl;
        impl Drop for ResetWsl {
            fn drop(&mut self) {
                hermes_profiles::set_test_running_wsl_distros(None);
            }
        }
        hermes_profiles::set_test_running_wsl_distros(Some(vec![]));
        let _wsl_guard = ResetWsl;

        // Case A: Target initially registered on a stopped WSL UNC root, then re-registered
        // to an accessible local root B without rescanning yet.
        let root_b = scratch.path().join("local-root-b/skills");
        fs::create_dir_all(&root_b).unwrap();
        let wsl_root_a = r"\\wsl.localhost\stopped-m5\home\u\.hermes\skills";
        let moved_wsl_target = hermes_profiles::register_agent_instance_target(
            &store,
            "hermes",
            "m5-wsl-moved",
            "Hermes WSL Moved",
            wsl_root_a,
            true,
            Some("copy".to_string()),
        )
        .unwrap();
        store
            .upsert_target_entry(&TargetEntryRecord {
                id: "e-m5-wsl-stale".to_string(),
                target_id: moved_wsl_target.id.clone(),
                relative_path: "wsl-only".to_string(),
                found_path: format!("{wsl_root_a}\\wsl-only"),
                frontmatter_name: Some("wsl-only".to_string()),
                fingerprint: None,
                ownership_class: OwnershipClass::AgentAuthored,
                matched_skill_id: None,
                user_disposition: UserDisposition::Inbox,
                owner_hint: None,
                link_target: None,
                first_seen_at: 1,
                last_seen_at: 1,
            })
            .unwrap();
        // Re-register same (agent_key, instance_key) to local Root B without rescanning.
        hermes_profiles::register_agent_instance_target(
            &store,
            "hermes",
            "m5-wsl-moved",
            "Hermes WSL Moved",
            &root_b.to_string_lossy(),
            true,
            Some("copy".to_string()),
        )
        .unwrap();

        // Case B: Target moved from local Root A (whose SKILL.md would match a bundled name
        // in Root B's `.bundled_manifest` if Root A were read on disk!) to local Root B.
        let local_root_a = scratch.path().join("local-root-a/skills");
        let old_skill_a = local_root_a.join("moved-skill");
        write_skill(&old_skill_a, "bundled-trap", "# Root A content\n");
        let local_root_b = scratch.path().join("local-root-b-2/skills");
        fs::create_dir_all(&local_root_b).unwrap();
        fs::write(local_root_b.join(".bundled_manifest"), "bundled-trap\n").unwrap();

        let moved_local_target = hermes_profiles::register_agent_instance_target(
            &store,
            "hermes",
            "m5-local-moved",
            "Hermes Local Moved",
            &local_root_a.to_string_lossy(),
            true,
            Some("copy".to_string()),
        )
        .unwrap();
        store
            .upsert_target_entry(&TargetEntryRecord {
                id: "e-m5-local-stale".to_string(),
                target_id: moved_local_target.id.clone(),
                relative_path: "moved-skill".to_string(),
                found_path: old_skill_a.to_string_lossy().to_string(),
                frontmatter_name: Some("moved-skill".to_string()),
                fingerprint: None,
                ownership_class: OwnershipClass::AgentAuthored,
                matched_skill_id: None,
                user_disposition: UserDisposition::Inbox,
                owner_hint: None,
                link_target: None,
                first_seen_at: 1,
                last_seen_at: 1,
            })
            .unwrap();
        hermes_profiles::register_agent_instance_target(
            &store,
            "hermes",
            "m5-local-moved",
            "Hermes Local Moved",
            &local_root_b.to_string_lossy(),
            true,
            Some("copy".to_string()),
        )
        .unwrap();

        let listed = list_inbox_items_internal(&store, None, true, false).unwrap();
        let wsl_item = listed
            .items
            .iter()
            .find(|item| item.id == "e-m5-wsl-stale")
            .expect("stale WSL entry must still appear in inbox list");
        assert!(!wsl_item.can_link);
        assert_eq!(
            wsl_item.cannot_link_reason.as_deref(),
            Some("stale_entry_pending_rescan")
        );

        let local_item = listed
            .items
            .iter()
            .find(|item| item.id == "e-m5-local-stale")
            .expect("stale moved-local entry must still appear in inbox list");
        assert!(!local_item.can_link);
        assert_eq!(
            local_item.cannot_link_reason.as_deref(),
            Some("stale_entry_pending_rescan"),
            "must fail lexically as stale_entry_pending_rescan without probing old Root A SKILL.md"
        );
    }

    #[test]
    fn broken_link_inbox_entry_matches_pending_badge_target_summary_and_listed_items() {
        let scratch = central_repo::Scratch::new();
        let store = SkillStore::new(&scratch.path().join("db.sqlite")).unwrap();

        let claude_root = scratch.path().join("home/.claude/skills");
        fs::create_dir_all(&claude_root).unwrap();
        let target_id = target_registry::global_target_id("claude_code");
        store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: target_id.clone(),
                kind: TargetKind::GlobalAgent,
                agent_key: "claude_code".to_string(),
                instance_key: None,
                project_id: None,
                display_name: "Claude Code".to_string(),
                skills_dir: claude_root.to_string_lossy().to_string(),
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

        let broken_path = claude_root.join("dangling-skill");
        store
            .upsert_target_entry(&TargetEntryRecord {
                id: "entry-broken-1".to_string(),
                target_id: target_id.clone(),
                relative_path: "dangling-skill".to_string(),
                found_path: broken_path.to_string_lossy().to_string(),
                frontmatter_name: None,
                fingerprint: None,
                ownership_class: OwnershipClass::BrokenLink,
                matched_skill_id: None,
                user_disposition: UserDisposition::Inbox,
                owner_hint: Some("broken_link".to_string()),
                link_target: Some(r"C:\gone\dangling-skill".to_string()),
                first_seen_at: 10,
                last_seen_at: 10,
            })
            .unwrap();

        assert_eq!(store.count_pending_inbox_entries().unwrap(), 1);

        let listed = list_inbox_items_internal(&store, Some(&target_id), false, false).unwrap();
        assert_eq!(listed.targets.len(), 1);
        assert_eq!(listed.targets[0].inbox_count, 1);
        assert_eq!(listed.total_items, 1);
        assert_eq!(listed.items.len(), 1);
        assert_eq!(listed.items[0].id, "entry-broken-1");
        assert_eq!(listed.items[0].ownership_class, OwnershipClass::BrokenLink);
        assert!(!listed.items[0].can_link);
    }

    #[test]
    fn w2b_rich_inbox_ownership_broken_link_scan_overrides_and_state_transitions() {
        let scratch = Scratch::new();
        let store = SkillStore::new(&scratch.path().join("rich-inbox.db")).unwrap();

        let home = target_registry::effective_home_dir().unwrap();
        let target_root = home.join(".claude").join("skills");
        fs::create_dir_all(&target_root).unwrap();

        // 1. Orca link pointing into `~/.agents/skills/orca-cli` -> owner_hint = "orca", auto ExternalOwned.
        let shared_orca = home.join(".agents").join("skills").join("orca-cli");
        write_skill(&shared_orca, "orca-cli", "# orca");
        create_link_dir(&shared_orca, &target_root.join("orca-cli"));

        // 2. Dev-override link pointing to an external git checkout -> owner_hint = "dev_override", auto ExternalOwned.
        let dev_checkout = scratch.path().join("git").join("readable-code");
        write_skill(&dev_checkout, "readable-code", "# dev override");
        create_link_dir(&dev_checkout, &target_root.join("readable-code"));

        // 3. AgentAuthored real directory -> Inbox.
        write_skill(&target_root.join("my-authored"), "my-authored", "# mine");

        // 4. Dangling symlink -> OwnershipClass::BrokenLink, owner_hint = "broken_link", link_target populated, Inbox.
        let gone_src = scratch.path().join("gone-skill-src");
        write_skill(&gone_src, "broken-one", "# gone");
        create_link_dir(&gone_src, &target_root.join("broken-one"));
        fs::remove_dir_all(&gone_src).unwrap();

        // 5. Plain regular file must be skipped cleanly.
        fs::write(target_root.join("README.md"), "# ignore me").unwrap();

        let target = store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: "global:claude_code".to_string(),
                kind: TargetKind::GlobalAgent,
                agent_key: "claude_code".to_string(),
                instance_key: None,
                project_id: None,
                display_name: "Claude Code".to_string(),
                skills_dir: target_root.to_string_lossy().to_string(),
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

        // Dry-run preview reports exact counts with zero DB mutations.
        let preview = scan_deployment_target_preview_internal(&store, &target).unwrap();
        assert!(preview.complete);
        assert_eq!(preview.agent_authored_count, 1);
        assert_eq!(preview.third_party_count, 2);
        assert_eq!(preview.broken_link_count, 1);
        assert!(store.list_target_entries(Some(&target.id)).unwrap().is_empty());

        // Live scan populates owner_hint, link_target, and default dispositions.
        let live = scan_deployment_target_internal(&store, &target.id).unwrap();
        assert!(live.complete);
        assert_eq!(live.agent_authored_count, 1);
        assert_eq!(live.third_party_count, 2);
        assert_eq!(live.broken_link_count, 1);

        let entries = store.list_target_entries(Some(&target.id)).unwrap();
        assert_eq!(entries.len(), 4);

        let orca = entries.iter().find(|e| e.relative_path == "orca-cli").unwrap();
        assert_eq!(orca.ownership_class, OwnershipClass::ThirdParty);
        assert_eq!(orca.owner_hint.as_deref(), Some("orca"));
        assert_eq!(orca.user_disposition, UserDisposition::ExternalOwned);
        assert!(orca.link_target.as_deref().is_some_and(|p| p.contains("orca-cli")));

        let dev = entries.iter().find(|e| e.relative_path == "readable-code").unwrap();
        assert_eq!(dev.ownership_class, OwnershipClass::ThirdParty);
        assert_eq!(dev.owner_hint.as_deref(), Some("dev_override"));
        assert_eq!(dev.user_disposition, UserDisposition::ExternalOwned);
        assert!(dev.link_target.as_deref().is_some_and(|p| p.contains("readable-code")));

        let authored = entries.iter().find(|e| e.relative_path == "my-authored").unwrap();
        assert_eq!(authored.ownership_class, OwnershipClass::AgentAuthored);
        assert_eq!(authored.user_disposition, UserDisposition::Inbox);

        let broken = entries.iter().find(|e| e.relative_path == "broken-one").unwrap();
        assert_eq!(broken.ownership_class, OwnershipClass::BrokenLink);
        assert_eq!(broken.owner_hint.as_deref(), Some("broken_link"));
        assert_eq!(broken.user_disposition, UserDisposition::Inbox);
        assert!(broken.link_target.as_deref().is_some_and(|p| p.contains("gone-skill-src")));

        // Default Inbox shows only actionable Inbox entries (`my-authored` + `broken-one`).
        let inbox = list_inbox_items_internal(&store, Some(&target.id), false, false).unwrap();
        assert_eq!(inbox.total_items, 2);
        assert_eq!(inbox.broken_link_count, 1);
        assert_eq!(inbox.external_owned_count, 2);
        let broken_dto = inbox.items.iter().find(|i| i.relative_path == "broken-one").unwrap();
        assert_eq!(broken_dto.owner_hint.as_deref(), Some("broken_link"));
        assert!(broken_dto.link_target.as_deref().is_some_and(|p| p.contains("gone-skill-src")));

        // include_ignored=true exposes ExternalOwned entries with owner_hint & link_target.
        let all_inbox = list_inbox_items_internal(&store, Some(&target.id), false, true).unwrap();
        assert_eq!(all_inbox.total_items, 4);
        let orca_dto = all_inbox.items.iter().find(|i| i.relative_path == "orca-cli").unwrap();
        assert_eq!(orca_dto.owner_hint.as_deref(), Some("orca"));
        assert!(orca_dto.link_target.is_some());

        // Operator manual disposition overrides survive rescans (`Ignored` on my-authored, `Inbox` on orca-cli).
        set_inbox_entry_disposition_internal(&store, &authored.id, UserDisposition::Ignored)
            .unwrap();
        set_inbox_entry_disposition_internal(&store, &orca.id, UserDisposition::Inbox).unwrap();
        scan_deployment_target_internal(&store, &target.id).unwrap();
        assert_eq!(
            store.get_target_entry(&authored.id).unwrap().unwrap().user_disposition,
            UserDisposition::Ignored
        );
        assert_eq!(
            store.get_target_entry(&orca.id).unwrap().unwrap().user_disposition,
            UserDisposition::Inbox
        );

        // Breaking a healthy external link transitions it to BrokenLink + Inbox so user sees it!
        fs::remove_dir_all(&dev_checkout).unwrap();
        // Fixing a broken link transitions it back to its live class (`dev_override` + ExternalOwned)!
        write_skill(&gone_src, "broken-one", "# fixed");

        scan_deployment_target_internal(&store, &target.id).unwrap();
        let dev_after = store.get_target_entry(&dev.id).unwrap().unwrap();
        assert_eq!(dev_after.ownership_class, OwnershipClass::BrokenLink);
        assert_eq!(dev_after.owner_hint.as_deref(), Some("broken_link"));
        assert_eq!(dev_after.user_disposition, UserDisposition::Inbox);

        let fixed_after = store.get_target_entry(&broken.id).unwrap().unwrap();
        assert_eq!(fixed_after.ownership_class, OwnershipClass::ThirdParty);
        assert_eq!(fixed_after.owner_hint.as_deref(), Some("dev_override"));
        assert_eq!(fixed_after.user_disposition, UserDisposition::ExternalOwned);
    }

    #[test]
    fn w2b_fast_global_pointer_reconciliation_flips_foreign_replaced_and_skips_offline_wsl() {
        use crate::core::skill_store::SkillTargetRecord;

        let scratch = Scratch::new();
        let store = SkillStore::new(&scratch.path().join("reconcile.db")).unwrap();

        let skill_orca = insert_managed_skill(&store, "orca-cli", "# library orca");
        let skill_wsl = insert_managed_skill(&store, "wsl-linked", "# library wsl");
        let skill_sec = insert_managed_skill(&store, "sec-skill", "# secondary skill");

        let home = target_registry::effective_home_dir().unwrap();
        let claude_root = home.join(".claude").join("skills");
        let shared_orca = home.join(".agents").join("skills").join("orca-cli");
        let fake_offline = scratch.path().join("stopped-wsl-dest");
        write_skill(&shared_orca, "orca-cli", "# external orca");
        write_skill(&fake_offline, "wsl-linked", "# on stopped wsl");
        fs::create_dir_all(&claude_root).unwrap();

        // Seed repointed link (`~/.claude/skills/orca-cli -> ~/.agents/skills/orca-cli`)
        // and link pointing into a simulated stopped WSL root (`OfflineRootGuard`).
        let orca_dep_path = claude_root.join("orca-cli");
        let wsl_dep_path = claude_root.join("wsl-linked");
        create_link_dir(&shared_orca, &orca_dep_path);
        create_link_dir(&fake_offline, &wsl_dep_path);

        store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: "global:claude_code".to_string(),
                kind: TargetKind::GlobalAgent,
                agent_key: "claude_code".to_string(),
                instance_key: None,
                project_id: None,
                display_name: "Claude Code".to_string(),
                skills_dir: claude_root.to_string_lossy().to_string(),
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
        store
            .insert_target(&SkillTargetRecord {
                id: "st-orca".to_string(),
                skill_id: skill_orca.id.clone(),
                tool: "claude_code".to_string(),
                target_path: orca_dep_path.to_string_lossy().to_string(),
                mode: "symlink".to_string(),
                status: "ok".to_string(),
                synced_at: Some(10),
                last_error: None,
                source_hash: skill_orca.content_hash.clone(),
            })
            .unwrap();
        store
            .insert_target(&SkillTargetRecord {
                id: "st-wsl".to_string(),
                skill_id: skill_wsl.id.clone(),
                tool: "claude_code".to_string(),
                target_path: wsl_dep_path.to_string_lossy().to_string(),
                mode: "symlink".to_string(),
                status: "ok".to_string(),
                synced_at: Some(10),
                last_error: None,
                source_hash: skill_wsl.content_hash.clone(),
            })
            .unwrap();

        // Also seed a secondary global target whose deployment is missing on disk while the
        // primary skill_targets row points to a DIFFERENT path: reconciliation must NOT clobber
        // primary skill_targets when target_path differs!
        let primary_sec_path = claude_root.join("sec-skill");
        create_link_dir(Path::new(&skill_sec.central_path), &primary_sec_path);
        store
            .insert_target(&SkillTargetRecord {
                id: "st-sec-primary".to_string(),
                skill_id: skill_sec.id.clone(),
                tool: "claude_code".to_string(),
                target_path: primary_sec_path.to_string_lossy().to_string(),
                mode: "symlink".to_string(),
                status: "ok".to_string(),
                synced_at: Some(10),
                last_error: None,
                source_hash: skill_sec.content_hash.clone(),
            })
            .unwrap();
        let secondary_root = scratch.path().join("secondary-claude-skills");
        fs::create_dir_all(&secondary_root).unwrap();
        store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: "global:claude_code:secondary".to_string(),
                kind: TargetKind::GlobalAgent,
                agent_key: "claude_code".to_string(),
                instance_key: Some("secondary".to_string()),
                project_id: None,
                display_name: "Claude Code (secondary)".to_string(),
                skills_dir: secondary_root.to_string_lossy().to_string(),
                disabled_dir: None,
                recursive_scan: false,
                sync_mode_override: None,
                auto_link_identical: false,
                discovery_source: "legacy".to_string(),
                enabled: true,
                hidden: false,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();
        let sec_missing_path = secondary_root.join("sec-skill");
        store
            .in_write_transaction(|conn| {
                conn.execute(
                    "INSERT INTO deployments (id, skill_id, target_id, relative_path, target_path, mode, enabled, status, synced_at)
                     VALUES ('dep-sec-missing', ?1, 'global:claude_code:secondary', 'sec-skill', ?2, 'symlink', 1, 'ok', 10)",
                    params![skill_sec.id, sec_missing_path.to_string_lossy().to_string()],
                )?;
                Ok(())
            })
            .unwrap();

        let _offline_guard = skill_identity::OfflineRootGuard::new(vec![fake_offline.clone()]);

        // 1. Dry-run reports foreign_replaced + missing without mutating SQLite or disk!
        let dry = reconcile_global_deployment_pointers_internal(&store, None, true).unwrap();
        assert!(dry.dry_run);
        assert_eq!(dry.foreign_replaced_count, 1);
        assert_eq!(dry.missing_count, 1);
        assert_eq!(dry.updated_count, 2);
        let orca_item = dry
            .items
            .iter()
            .find(|i| i.skill_id == skill_orca.id)
            .unwrap();
        assert_eq!(orca_item.observed_status, "foreign_replaced");
        assert_eq!(orca_item.owner_hint.as_deref(), Some("orca"));
        assert!(!dry.items.iter().any(|i| i.skill_id == skill_wsl.id));

        let deps_after_dry = store.list_deployments_for_target("global:claude_code").unwrap();
        assert!(deps_after_dry.iter().all(|d| d.status == "ok"));

        // 2. Live reconcile updates deployments + matching primary skill_targets, leaves disk
        //    untouched, leaves stopped-WSL deployment untouched, and never clobbers primary
        //    skill_targets from the secondary global target!
        let live = reconcile_global_deployment_pointers_internal(&store, None, false).unwrap();
        assert!(!live.dry_run);
        assert_eq!(live.foreign_replaced_count, 1);
        assert_eq!(live.updated_count, 2);

        let deps_after_live = store.list_deployments_for_target("global:claude_code").unwrap();
        let orca_dep = deps_after_live
            .iter()
            .find(|d| d.skill_id == skill_orca.id)
            .unwrap();
        assert_eq!(orca_dep.status, "foreign_replaced");
        let wsl_dep = deps_after_live
            .iter()
            .find(|d| d.skill_id == skill_wsl.id)
            .unwrap();
        assert_eq!(wsl_dep.status, "ok");

        let legacy_targets = store.get_all_targets().unwrap();
        let legacy_orca = legacy_targets
            .iter()
            .find(|t| t.skill_id == skill_orca.id && t.tool == "claude_code")
            .unwrap();
        assert_eq!(legacy_orca.status, "foreign_replaced");
        let legacy_sec = legacy_targets
            .iter()
            .find(|t| t.skill_id == skill_sec.id && t.tool == "claude_code")
            .unwrap();
        assert_eq!(
            legacy_sec.status, "ok",
            "secondary global root must not clobber primary skill_targets with different target_path"
        );
        // Disk link is untouched.
        assert!(orca_dep_path.symlink_metadata().is_ok());
    }

    #[test]
    fn w2b_remove_broken_link_entry_is_fail_closed_across_all_safety_gates() {
        let scratch = Scratch::new();
        central_repo::ensure_central_repo(false).unwrap();
        let store = SkillStore::new(&scratch.path().join("broken-link.db")).unwrap();

        let target_root = scratch.path().join("hermes-broken-test");
        fs::create_dir_all(&target_root).unwrap();
        let target = register_agent_instance_target_internal(
            &store,
            "hermes",
            "profile:broken-test",
            "Hermes (broken-test)",
            &target_root.to_string_lossy(),
            true,
            Some("copy".to_string()),
        )
        .unwrap();

        // 1. Genuine nested dangling link -> dry_run zero-footprint, live removes link + empty parent + DB row.
        let gone = scratch.path().join("gone-nested-skill");
        write_skill(&gone, "dangling-nested", "# gone");
        let nested_link = target_root.join("cat-a").join("dangling-nested");
        create_link_dir(&gone, &nested_link);
        fs::remove_dir_all(&gone).unwrap();

        scan_deployment_target_internal(&store, &target.id).unwrap();
        let broken_entry = store
            .list_target_entries(Some(&target.id))
            .unwrap()
            .into_iter()
            .find(|e| e.relative_path == "cat-a/dangling-nested")
            .expect("broken nested link recorded");
        assert_eq!(broken_entry.ownership_class, OwnershipClass::BrokenLink);

        let dry = remove_broken_link_entry_internal(&store, &broken_entry.id, true).unwrap();
        assert!(dry.ok && dry.dry_run && dry.removed_from_disk && dry.db_entry_removed);
        assert!(nested_link.symlink_metadata().is_ok());
        assert!(store.get_target_entry(&broken_entry.id).unwrap().is_some());

        let live = remove_broken_link_entry_internal(&store, &broken_entry.id, false).unwrap();
        assert!(live.ok && !live.dry_run && live.removed_from_disk && live.db_entry_removed);
        assert!(nested_link.symlink_metadata().is_err());
        assert!(
            !target_root.join("cat-a").exists(),
            "empty category parent dir should be pruned"
        );
        assert!(store.get_target_entry(&broken_entry.id).unwrap().is_none());

        // 2. Refuses to unlink a symlink pointing into a stopped WSL / offline root!
        let offline_dest = scratch.path().join("offline-wsl-distro");
        write_skill(&offline_dest, "wsl-target", "# offline");
        let wsl_link = target_root.join("wsl-link");
        create_link_dir(&offline_dest, &wsl_link);
        let wsl_entry = store
            .upsert_target_entry(&TargetEntryRecord {
                id: "entry-wsl-offline".to_string(),
                target_id: target.id.clone(),
                relative_path: "wsl-link".to_string(),
                found_path: wsl_link.to_string_lossy().to_string(),
                frontmatter_name: None,
                fingerprint: None,
                ownership_class: OwnershipClass::BrokenLink,
                matched_skill_id: None,
                user_disposition: UserDisposition::Inbox,
                owner_hint: Some("broken_link".to_string()),
                link_target: Some(offline_dest.to_string_lossy().to_string()),
                first_seen_at: 1,
                last_seen_at: 1,
            })
            .unwrap();
        {
            let _offline_guard = skill_identity::OfflineRootGuard::new(vec![offline_dest.clone()]);
            let err = remove_broken_link_entry_internal(&store, &wsl_entry.id, false).unwrap_err();
            assert_eq!(err.kind, crate::core::error::ErrorKind::InvalidInput);
            assert!(wsl_link.symlink_metadata().is_ok());
            assert!(store.get_target_entry(&wsl_entry.id).unwrap().is_some());
        }

        // 3. Refuses to remove a symlink whose target now exists on disk (TargetConflict).
        let err_live = remove_broken_link_entry_internal(&store, &wsl_entry.id, false).unwrap_err();
        assert_eq!(err_live.kind, crate::core::error::ErrorKind::TargetConflict);
        assert!(wsl_link.symlink_metadata().is_ok());
        assert!(offline_dest.join("SKILL.md").is_file());

        // 4. Refuses to remove a real directory (TargetConflict) and leaves it intact.
        let real_dir = target_root.join("swapped-real-dir");
        write_skill(&real_dir, "swapped-real-dir", "# precious");
        let real_entry = store
            .upsert_target_entry(&TargetEntryRecord {
                id: "entry-real-dir".to_string(),
                target_id: target.id.clone(),
                relative_path: "swapped-real-dir".to_string(),
                found_path: real_dir.to_string_lossy().to_string(),
                frontmatter_name: None,
                fingerprint: None,
                ownership_class: OwnershipClass::BrokenLink,
                matched_skill_id: None,
                user_disposition: UserDisposition::Inbox,
                owner_hint: Some("broken_link".to_string()),
                link_target: None,
                first_seen_at: 1,
                last_seen_at: 1,
            })
            .unwrap();
        let err_real =
            remove_broken_link_entry_internal(&store, &real_entry.id, false).unwrap_err();
        assert_eq!(err_real.kind, crate::core::error::ErrorKind::TargetConflict);
        assert!(real_dir.join("SKILL.md").is_file());

        // 5. Refuses central-library paths (TargetConflict).
        let central_target = store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: "instance:custom:central".to_string(),
                kind: TargetKind::AgentInstance,
                agent_key: "custom".to_string(),
                instance_key: Some("central".to_string()),
                project_id: None,
                display_name: "Bad Central Target".to_string(),
                skills_dir: central_repo::skills_dir().to_string_lossy().to_string(),
                disabled_dir: None,
                recursive_scan: false,
                sync_mode_override: None,
                auto_link_identical: false,
                discovery_source: "manual".to_string(),
                enabled: true,
                hidden: false,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();
        let central_entry = store
            .upsert_target_entry(&TargetEntryRecord {
                id: "entry-in-central".to_string(),
                target_id: central_target.id.clone(),
                relative_path: "some-skill".to_string(),
                found_path: central_repo::skills_dir()
                    .join("some-skill")
                    .to_string_lossy()
                    .to_string(),
                frontmatter_name: None,
                fingerprint: None,
                ownership_class: OwnershipClass::BrokenLink,
                matched_skill_id: None,
                user_disposition: UserDisposition::Inbox,
                owner_hint: Some("broken_link".to_string()),
                link_target: None,
                first_seen_at: 1,
                last_seen_at: 1,
            })
            .unwrap();
        let err_central =
            remove_broken_link_entry_internal(&store, &central_entry.id, false).unwrap_err();
        assert_eq!(err_central.kind, crate::core::error::ErrorKind::TargetConflict);

        // 6. Already-absent leaf link MUST be refused fail-closed (`NotFound`),
        //    instructing the user to run `targets scan` rather than silently cleaning DB-only (`CODEX-W8-W2-1`).
        let absent_entry = store
            .upsert_target_entry(&TargetEntryRecord {
                id: "entry-already-gone".to_string(),
                target_id: target.id.clone(),
                relative_path: "already-gone-link".to_string(),
                found_path: target_root.join("already-gone-link").to_string_lossy().to_string(),
                frontmatter_name: None,
                fingerprint: None,
                ownership_class: OwnershipClass::BrokenLink,
                matched_skill_id: None,
                user_disposition: UserDisposition::Inbox,
                owner_hint: Some("broken_link".to_string()),
                link_target: Some("/gone/path".to_string()),
                first_seen_at: 1,
                last_seen_at: 1,
            })
            .unwrap();
        let err_absent =
            remove_broken_link_entry_internal(&store, &absent_entry.id, false).unwrap_err();
        assert_eq!(err_absent.kind, crate::core::error::ErrorKind::NotFound);
        assert!(err_absent.message.contains("targets scan"));
        assert!(store.get_target_entry(&absent_entry.id).unwrap().is_some());
    }

    #[test]
    fn w2_r1_hop_limit_18_chain_is_unverified_never_broken_and_never_unlinked() {
        use crate::core::skill_identity::{FsAccessLogGuard, OfflineRootGuard};
        use crate::core::skill_store::SkillTargetRecord;

        let scratch = Scratch::new();
        central_repo::ensure_central_repo(false).unwrap();
        let store = SkillStore::new(&scratch.path().join("hop18.db")).unwrap();

        let skill = insert_managed_skill(&store, "deep-healthy", "# healthy");
        let target_root = scratch.path().join("claude-hop18");
        fs::create_dir_all(&target_root).unwrap();

        store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: "global:claude_code".to_string(),
                kind: TargetKind::GlobalAgent,
                agent_key: "claude_code".to_string(),
                instance_key: None,
                project_id: None,
                display_name: "Claude Code".to_string(),
                skills_dir: target_root.to_string_lossy().to_string(),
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

        let make_18_hop_chain = |prefix: &str, dest: &Path, entry_link: &Path| {
            let hops_dir = scratch.path().join(prefix);
            fs::create_dir_all(&hops_dir).unwrap();
            let mut prev = dest.to_path_buf();
            for i in (1..=17).rev() {
                let hop = hops_dir.join(format!("hop-{i:02}"));
                create_link_dir(&prev, &hop);
                prev = hop;
            }
            create_link_dir(&prev, entry_link);
            prev
        };

        // 1. 18-hop chain terminating at a healthy real skill dir (tracked deployment).
        let healthy_dest = PathBuf::from(&skill.central_path);
        let tracked_chain_link = target_root.join("deep-healthy");
        let _ = make_18_hop_chain("hops-healthy", &healthy_dest, &tracked_chain_link);
        store
            .insert_target(&SkillTargetRecord {
                id: "st-hop18".to_string(),
                skill_id: skill.id.clone(),
                tool: "claude_code".to_string(),
                target_path: tracked_chain_link.to_string_lossy().to_string(),
                mode: "symlink".to_string(),
                status: "ok".to_string(),
                synced_at: Some(10),
                last_error: None,
                source_hash: skill.content_hash.clone(),
            })
            .unwrap();

        // 2. Unmanaged 18-hop chain terminating at another healthy skill dir.
        let unmanaged_dest = scratch.path().join("healthy-unmanaged-dest");
        write_skill(&unmanaged_dest, "unmanaged-deep", "# deep");
        let unmanaged_chain_link = target_root.join("unmanaged-deep");
        let first_hop = make_18_hop_chain("hops-unmanaged", &unmanaged_dest, &unmanaged_chain_link);

        // 3. Unmanaged 18-hop chain terminating at an OfflineRootGuard root.
        let offline_dest = scratch.path().join("offline-hop18-dest");
        write_skill(&offline_dest, "offline-deep", "# offline");
        let offline_chain_link = target_root.join("offline-deep");
        let _ = make_18_hop_chain("hops-offline", &offline_dest, &offline_chain_link);

        // 4. Genuine 2-hop dangling link that MUST still clean up cleanly.
        let gone_dest = scratch.path().join("gone-2hop-dest");
        write_skill(&gone_dest, "gone-2hop", "# gone");
        let hop1 = scratch.path().join("gone-2hop-mid");
        create_link_dir(&gone_dest, &hop1);
        let two_hop_dangling = target_root.join("two-hop-dangling");
        create_link_dir(&hop1, &two_hop_dangling);
        fs::remove_dir_all(&gone_dest).unwrap();

        let _offline = OfflineRootGuard::new(vec![offline_dest.clone()]);
        let access_log = FsAccessLogGuard::start();

        // Target scan must mark incomplete, NOT classify 18-hop chains as BrokenLink,
        // and still detect the genuine 2-hop dangling link.
        let summary = scan_deployment_target_internal(&store, "global:claude_code").unwrap();
        assert!(!summary.complete, "18-hop chain must mark scan incomplete");
        assert_eq!(summary.broken_link_count, 1);

        let entries = store.list_target_entries(Some("global:claude_code")).unwrap();
        assert!(
            !entries.iter().any(|e| e.relative_path == "unmanaged-deep"),
            "18-hop chain must NOT be stored as BrokenLink"
        );
        assert!(
            !entries.iter().any(|e| e.relative_path == "offline-deep"),
            "18-hop chain to offline root must NOT be stored as BrokenLink"
        );
        let two_hop_entry = entries
            .iter()
            .find(|e| e.relative_path == "two-hop-dangling")
            .expect("genuine 2-hop dangling link recorded");
        assert_eq!(two_hop_entry.ownership_class, OwnershipClass::BrokenLink);

        // Pointer reconcile must NOT flip the tracked 18-hop deployment to missing/broken.
        let dry_rec = reconcile_global_deployment_pointers_internal(&store, None, true).unwrap();
        assert_eq!(dry_rec.missing_count, 0);
        assert_eq!(dry_rec.broken_link_count, 0);
        assert!(!dry_rec.unverified_warnings.is_empty());

        let live_rec = reconcile_global_deployment_pointers_internal(&store, None, false).unwrap();
        assert_eq!(live_rec.missing_count, 0);
        let dep_after = store
            .list_deployments_for_target("global:claude_code")
            .unwrap();
        assert_eq!(dep_after[0].status, "ok");

        // Even if a stale BrokenLink row is seeded pointing at the 18-hop chain,
        // both dry_run and live cleanup MUST refuse and preserve disk + DB row!
        let seeded_hop18 = store
            .upsert_target_entry(&TargetEntryRecord {
                id: "seeded-hop18".to_string(),
                target_id: "global:claude_code".to_string(),
                relative_path: "unmanaged-deep".to_string(),
                found_path: unmanaged_chain_link.to_string_lossy().to_string(),
                frontmatter_name: None,
                fingerprint: None,
                ownership_class: OwnershipClass::BrokenLink,
                matched_skill_id: None,
                user_disposition: UserDisposition::Inbox,
                owner_hint: Some("broken_link".to_string()),
                link_target: Some(ownership_classifier::clean_link_target_display(&first_hop)),
                first_seen_at: 1,
                last_seen_at: 1,
            })
            .unwrap();
        let err_dry =
            remove_broken_link_entry_internal(&store, &seeded_hop18.id, true).unwrap_err();
        assert_eq!(err_dry.kind, crate::core::error::ErrorKind::TargetConflict);
        let err_live =
            remove_broken_link_entry_internal(&store, &seeded_hop18.id, false).unwrap_err();
        assert_eq!(err_live.kind, crate::core::error::ErrorKind::TargetConflict);
        assert!(unmanaged_chain_link.symlink_metadata().is_ok());
        assert!(store.get_target_entry(&seeded_hop18.id).unwrap().is_some());

        // Positive case: genuine 2-hop dangling link still cleans up cleanly.
        let cleaned = remove_broken_link_entry_internal(&store, &two_hop_entry.id, false).unwrap();
        assert!(cleaned.ok && cleaned.removed_from_disk && cleaned.db_entry_removed);
        assert!(two_hop_dangling.symlink_metadata().is_err());

        // Zero accesses to offline_dest.
        let offline_str = offline_dest.to_string_lossy();
        assert!(access_log.snapshot().iter().all(|p| {
            let ps = p.to_string_lossy();
            !target_registry::same_platform_path(&ps, &offline_str)
                && target_registry::strip_lexical_prefix(&ps, &offline_str).is_none()
        }));
    }

    #[test]
    fn w2_r1_remove_broken_link_binds_placement_link_target_and_quarantines_toctou() {
        let scratch = Scratch::new();
        central_repo::ensure_central_repo(false).unwrap();
        let store = SkillStore::new(&scratch.path().join("broken-bind.db")).unwrap();

        let root_a = scratch.path().join("root-a");
        let root_b = scratch.path().join("root-b");
        fs::create_dir_all(&root_a).unwrap();
        fs::create_dir_all(&root_b).unwrap();

        let mut target = register_agent_instance_target_internal(
            &store,
            "hermes",
            "profile:reloc-test",
            "Hermes (reloc-test)",
            &root_a.to_string_lossy(),
            true,
            Some("copy".to_string()),
        )
        .unwrap();

        // 1. Target relocated from root_a -> root_b where root_b happens to have an
        //    unrelated dangling link with the same relative name: MUST refuse!
        let gone_a = scratch.path().join("gone-a");
        let gone_b = scratch.path().join("gone-b");
        write_skill(&gone_a, "stale-skill", "# a");
        write_skill(&gone_b, "stale-skill", "# b");
        let link_a = root_a.join("stale-skill");
        let link_b = root_b.join("stale-skill");
        create_link_dir(&gone_a, &link_a);
        create_link_dir(&gone_b, &link_b);
        fs::remove_dir_all(&gone_a).unwrap();
        fs::remove_dir_all(&gone_b).unwrap();

        scan_deployment_target_internal(&store, &target.id).unwrap();
        let entry_a = store
            .list_target_entries(Some(&target.id))
            .unwrap()
            .into_iter()
            .find(|e| e.relative_path == "stale-skill")
            .unwrap();

        target.skills_dir = root_b.to_string_lossy().to_string();
        store.upsert_deployment_target(&target).unwrap();

        let err_reloc_dry =
            remove_broken_link_entry_internal(&store, &entry_a.id, true).unwrap_err();
        assert_eq!(
            err_reloc_dry.kind,
            crate::core::error::ErrorKind::TargetConflict
        );
        let err_reloc_live =
            remove_broken_link_entry_internal(&store, &entry_a.id, false).unwrap_err();
        assert_eq!(
            err_reloc_live.kind,
            crate::core::error::ErrorKind::TargetConflict
        );
        assert!(
            link_b.symlink_metadata().is_ok(),
            "relocated root_b dangling link must remain untouched"
        );

        // Restore root_a for remaining tests.
        target.skills_dir = root_a.to_string_lossy().to_string();
        store.upsert_deployment_target(&target).unwrap();

        // 2. Link destination changed to a different dangling target without rescan -> MUST refuse!
        #[cfg(windows)]
        let _ = fs::remove_dir(&link_a).or_else(|_| fs::remove_file(&link_a));
        #[cfg(not(windows))]
        let _ = fs::remove_file(&link_a);
        let gone_c = scratch.path().join("gone-c");
        write_skill(&gone_c, "gone-c", "# c");
        create_link_dir(&gone_c, &link_a);
        fs::remove_dir_all(&gone_c).unwrap();

        let err_target_drift =
            remove_broken_link_entry_internal(&store, &entry_a.id, false).unwrap_err();
        assert_eq!(
            err_target_drift.kind,
            crate::core::error::ErrorKind::TargetConflict
        );
        assert!(link_a.symlink_metadata().is_ok());

        // Re-scan so entry_a matches link_a -> gone_c.
        scan_deployment_target_internal(&store, &target.id).unwrap();
        let entry_c = store
            .list_target_entries(Some(&target.id))
            .unwrap()
            .into_iter()
            .find(|e| e.relative_path == "stale-skill")
            .unwrap();

        // 3. TOCTOU before quarantine: external actor replaces dangling link with a regular file!
        {
            let _hook = on_before_broken_link_quarantine(|p| {
                #[cfg(windows)]
                let _ = fs::remove_dir(p).or_else(|_| fs::remove_file(p));
                #[cfg(not(windows))]
                let _ = fs::remove_file(p);
                fs::write(p, "precious user file").unwrap();
            });
            let err_file =
                remove_broken_link_entry_internal(&store, &entry_c.id, false).unwrap_err();
            assert_eq!(err_file.kind, crate::core::error::ErrorKind::TargetConflict);
        }
        assert_eq!(
            fs::read_to_string(&link_a).unwrap(),
            "precious user file",
            "regular file swapped in during TOCTOU window must be restored intact"
        );
        assert!(store.get_target_entry(&entry_c.id).unwrap().is_some());

        // Recreate dangling link_a -> gone_c and re-scan.
        fs::remove_file(&link_a).unwrap();
        write_skill(&gone_c, "gone-c", "# c");
        create_link_dir(&gone_c, &link_a);
        fs::remove_dir_all(&gone_c).unwrap();
        scan_deployment_target_internal(&store, &target.id).unwrap();
        let entry_d = store
            .list_target_entries(Some(&target.id))
            .unwrap()
            .into_iter()
            .find(|e| e.relative_path == "stale-skill")
            .unwrap();

        // 4. TOCTOU before quarantine: external actor replaces dangling link with a real directory!
        {
            let _hook = on_before_broken_link_quarantine(|p| {
                #[cfg(windows)]
                let _ = fs::remove_dir(p).or_else(|_| fs::remove_file(p));
                #[cfg(not(windows))]
                let _ = fs::remove_file(p);
                fs::create_dir_all(p).unwrap();
                fs::write(p.join("SKILL.md"), "---\nname: precious\n---\n").unwrap();
            });
            let err_dir =
                remove_broken_link_entry_internal(&store, &entry_d.id, false).unwrap_err();
            assert_eq!(err_dir.kind, crate::core::error::ErrorKind::TargetConflict);
        }
        assert!(
            link_a.join("SKILL.md").is_file(),
            "real directory swapped in during TOCTOU window must be restored intact"
        );
        assert!(store.get_target_entry(&entry_d.id).unwrap().is_some());

        // Recreate dangling link_a -> gone_c and re-scan.
        fs::remove_dir_all(&link_a).unwrap();
        write_skill(&gone_c, "gone-c", "# c");
        create_link_dir(&gone_c, &link_a);
        fs::remove_dir_all(&gone_c).unwrap();
        scan_deployment_target_internal(&store, &target.id).unwrap();
        let entry_e = store
            .list_target_entries(Some(&target.id))
            .unwrap()
            .into_iter()
            .find(|e| e.relative_path == "stale-skill")
            .unwrap();

        // 5. TOCTOU before quarantine: external actor restores missing destination directory!
        {
            let gone_c_clone = gone_c.clone();
            let _hook = on_before_broken_link_quarantine(move |_| {
                fs::create_dir_all(&gone_c_clone).unwrap();
                fs::write(gone_c_clone.join("SKILL.md"), "---\nname: restored\n---\n").unwrap();
            });
            let err_restored =
                remove_broken_link_entry_internal(&store, &entry_e.id, false).unwrap_err();
            assert_eq!(
                err_restored.kind,
                crate::core::error::ErrorKind::TargetConflict
            );
        }
        assert!(link_a.symlink_metadata().is_ok());
        assert!(store.get_target_entry(&entry_e.id).unwrap().is_some());

        // 6. Remove gone_c again -> genuine unchanged dangling link cleans up cleanly!
        fs::remove_dir_all(&gone_c).unwrap();
        let cleaned = remove_broken_link_entry_internal(&store, &entry_e.id, false).unwrap();
        assert!(cleaned.ok && cleaned.removed_from_disk && cleaned.db_entry_removed);
        assert!(link_a.symlink_metadata().is_err());
        assert!(store.get_target_entry(&entry_e.id).unwrap().is_none());
    }

    #[test]
    fn w2_r1_secondary_global_scan_and_reconcile_preserve_owning_skill_targets_row() {
        use crate::commands::scan::scan_local_skills_internal;
        use crate::core::skill_store::SkillTargetRecord;

        let scratch = Scratch::new();
        central_repo::ensure_central_repo(false).unwrap();
        let store = SkillStore::new(&central_repo::db_path()).unwrap();

        let skill = insert_managed_skill(&store, "shared-skill", "# shared");
        let primary_root = scratch.path().join("review-primary");
        let secondary_root = scratch.path().join("review-secondary");
        fs::create_dir_all(&primary_root).unwrap();
        fs::create_dir_all(&secondary_root).unwrap();

        let primary_link = primary_root.join("shared-skill");
        let secondary_link = secondary_root.join("shared-skill");
        create_link_dir(Path::new(&skill.central_path), &primary_link);
        create_link_dir(Path::new(&skill.central_path), &secondary_link);

        store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: "global:review".to_string(),
                kind: TargetKind::GlobalAgent,
                agent_key: "review".to_string(),
                instance_key: None,
                project_id: None,
                display_name: "Review".to_string(),
                skills_dir: primary_root.to_string_lossy().to_string(),
                disabled_dir: None,
                recursive_scan: false,
                sync_mode_override: None,
                auto_link_identical: false,
                discovery_source: "custom_tool".to_string(),
                enabled: true,
                hidden: false,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();
        // Seed primary deployment and legacy skill_targets owned by PRIMARY first,
        // then register the secondary global target and its deployment.
        store
            .insert_target(&SkillTargetRecord {
                id: "st-primary".to_string(),
                skill_id: skill.id.clone(),
                tool: "review".to_string(),
                target_path: primary_link.to_string_lossy().to_string(),
                mode: "symlink".to_string(),
                status: "ok".to_string(),
                synced_at: Some(100),
                last_error: None,
                source_hash: skill.content_hash.clone(),
            })
            .unwrap();
        store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: "global:review:legacy:2".to_string(),
                kind: TargetKind::GlobalAgent,
                agent_key: "review".to_string(),
                instance_key: Some("legacy:2".to_string()),
                project_id: None,
                display_name: "Review (legacy)".to_string(),
                skills_dir: secondary_root.to_string_lossy().to_string(),
                disabled_dir: None,
                recursive_scan: false,
                sync_mode_override: None,
                auto_link_identical: false,
                discovery_source: "legacy".to_string(),
                enabled: true,
                hidden: false,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();
        store
            .in_write_transaction(|conn| {
                conn.execute(
                    "INSERT INTO deployments (id, skill_id, target_id, relative_path, target_path, mode, enabled, status, synced_at)
                     VALUES ('dep-sec', ?1, 'global:review:legacy:2', 'shared-skill', ?2, 'symlink', 1, 'ok', 200)",
                    params![skill.id, secondary_link.to_string_lossy().to_string()],
                )?;
                Ok(())
            })
            .unwrap();

        // Break secondary link on disk so scanning secondary updates dep-sec -> missing,
        // while primary stays ok!
        let foreign_dir = scratch.path().join("foreign-other");
        write_skill(&foreign_dir, "foreign-other", "# foreign");
        #[cfg(windows)]
        let _ = fs::remove_dir(&secondary_link).or_else(|_| fs::remove_file(&secondary_link));
        #[cfg(not(windows))]
        let _ = fs::remove_file(&secondary_link);
        create_link_dir(&foreign_dir, &secondary_link);

        // Scan in BOTH orders + scan_local_skills + standalone reconcile:
        // legacy skill_targets row MUST keep primary ownership (`id`, `target_path`, `mode`, `status == "ok"`).
        scan_deployment_target_internal(&store, "global:review:legacy:2").unwrap();
        scan_deployment_target_internal(&store, "global:review").unwrap();
        scan_deployment_target_internal(&store, "global:review:legacy:2").unwrap();
        scan_local_skills_internal(&store).unwrap();
        reconcile_global_deployment_pointers_internal(&store, None, false).unwrap();

        let legacy = store
            .get_all_targets()
            .unwrap()
            .into_iter()
            .find(|t| t.skill_id == skill.id && t.tool == "review")
            .unwrap();
        assert_eq!(legacy.id, "st-primary");
        assert_eq!(legacy.target_path, primary_link.to_string_lossy());
        assert_eq!(legacy.mode, "symlink");
        assert_eq!(legacy.status, "ok");

        // Now switch legacy skill_targets ownership to SECONDARY and verify scanning PRIMARY
        // in both orders + reconcile preserves secondary ownership!
        store
            .in_write_transaction(|conn| {
                conn.execute(
                    "UPDATE skill_targets SET id = 'st-secondary', target_path = ?1, status = 'foreign_replaced' WHERE skill_id = ?2 AND tool = 'review'",
                    params![secondary_link.to_string_lossy().to_string(), skill.id],
                )?;
                Ok(())
            })
            .unwrap();

        scan_deployment_target_internal(&store, "global:review").unwrap();
        scan_deployment_target_internal(&store, "global:review:legacy:2").unwrap();
        reconcile_global_deployment_pointers_internal(&store, None, false).unwrap();

        let legacy_sec = store
            .get_all_targets()
            .unwrap()
            .into_iter()
            .find(|t| t.skill_id == skill.id && t.tool == "review")
            .unwrap();
        assert_eq!(legacy_sec.id, "st-secondary");
        assert_eq!(legacy_sec.target_path, secondary_link.to_string_lossy());
        assert_eq!(legacy_sec.status, "foreign_replaced");
    }

    #[test]
    fn w2_r1_offline_hub_symlink_marks_scan_incomplete_and_refuses_broken_cleanup_non_waking() {
        use crate::core::skill_identity::{FsAccessLogGuard, OfflineRootGuard};

        let scratch = Scratch::new();
        central_repo::ensure_central_repo(false).unwrap();
        let store = SkillStore::new(&scratch.path().join("offline-hub.db")).unwrap();

        let target_root = scratch.path().join("hermes-offline-hub");
        let offline_root = scratch.path().join("offline-wsl-hub");
        fs::create_dir_all(&target_root).unwrap();
        fs::create_dir_all(&offline_root).unwrap();

        let hub_link = target_root.join(".hub");
        create_link_dir(&offline_root, &hub_link);

        let gone = scratch.path().join("gone-hub-test");
        write_skill(&gone, "dangling-one", "# gone");
        let dangling_link = target_root.join("dangling-one");
        create_link_dir(&gone, &dangling_link);
        fs::remove_dir_all(&gone).unwrap();

        let target = register_agent_instance_target_internal(
            &store,
            "hermes",
            "profile:offline-hub",
            "Hermes (offline-hub)",
            &target_root.to_string_lossy(),
            true,
            Some("copy".to_string()),
        )
        .unwrap();

        let _offline = OfflineRootGuard::new(vec![offline_root.clone()]);
        let access_log = FsAccessLogGuard::start();

        let preview = scan_deployment_target_preview_internal(&store, &target).unwrap();
        assert!(
            !preview.complete,
            "preview scan with offline .hub symlink must be marked incomplete"
        );

        let live = scan_deployment_target_internal(&store, &target.id).unwrap();
        assert!(
            !live.complete,
            "live scan with offline .hub symlink must be marked incomplete"
        );

        let broken_entry = store
            .list_target_entries(Some(&target.id))
            .unwrap()
            .into_iter()
            .find(|e| e.relative_path == "dangling-one")
            .unwrap();

        let err_dry =
            remove_broken_link_entry_internal(&store, &broken_entry.id, true).unwrap_err();
        assert_eq!(err_dry.kind, crate::core::error::ErrorKind::TargetConflict);
        let err_live =
            remove_broken_link_entry_internal(&store, &broken_entry.id, false).unwrap_err();
        assert_eq!(err_live.kind, crate::core::error::ErrorKind::TargetConflict);
        assert!(dangling_link.symlink_metadata().is_ok());

        let offline_str = offline_root.to_string_lossy();
        let touched_offline: Vec<_> = access_log
            .snapshot()
            .into_iter()
            .filter(|p| {
                let ps = p.to_string_lossy();
                target_registry::same_platform_path(&ps, &offline_str)
                    || target_registry::strip_lexical_prefix(&ps, &offline_str).is_some()
            })
            .collect();
        assert!(
            touched_offline.is_empty(),
            "zero OS syscalls may touch offline_root via .hub symlink: {touched_offline:?}"
        );
    }

    #[test]
    fn w2_r1_explicit_operator_dispositions_survive_broken_and_repair_transitions() {
        let scratch = Scratch::new();
        let store = SkillStore::new(&scratch.path().join("disp-provenance.db")).unwrap();

        let home = target_registry::effective_home_dir().unwrap();
        let target_root = home.join(".claude").join("skills");
        fs::create_dir_all(&target_root).unwrap();

        let target = store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: "global:claude_code".to_string(),
                kind: TargetKind::GlobalAgent,
                agent_key: "claude_code".to_string(),
                instance_key: None,
                project_id: None,
                display_name: "Claude Code".to_string(),
                skills_dir: target_root.to_string_lossy().to_string(),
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

        // 1. Link A: operator explicitly marks ExternalOwned -> breaks -> repairs -> MUST stay ExternalOwned!
        let src_a = scratch.path().join("git").join("repo-a").join("skill-a");
        write_skill(&src_a, "skill-a", "# a");
        create_link_dir(&src_a, &target_root.join("skill-a"));

        // 2. Link B: external link operator explicitly marks Inbox -> breaks -> repairs -> MUST stay Inbox!
        let src_b = home.join(".agents").join("skills").join("orca-cli");
        write_skill(&src_b, "orca-cli", "# orca");
        create_link_dir(&src_b, &target_root.join("orca-cli"));

        // 3. Link C: automatic (never operator-touched) external link -> breaks -> ExternalOwned->Inbox -> repairs -> Inbox->ExternalOwned!
        let src_c = scratch.path().join("git").join("repo-c").join("skill-c");
        write_skill(&src_c, "skill-c", "# c");
        create_link_dir(&src_c, &target_root.join("skill-c"));

        scan_deployment_target_internal(&store, &target.id).unwrap();
        let entries = store.list_target_entries(Some(&target.id)).unwrap();
        let entry_a = entries.iter().find(|e| e.relative_path == "skill-a").unwrap().clone();
        let entry_b = entries.iter().find(|e| e.relative_path == "orca-cli").unwrap().clone();
        let entry_c = entries.iter().find(|e| e.relative_path == "skill-c").unwrap().clone();

        set_inbox_entry_disposition_internal(&store, &entry_a.id, UserDisposition::ExternalOwned)
            .unwrap();
        set_inbox_entry_disposition_internal(&store, &entry_b.id, UserDisposition::Inbox).unwrap();

        // Break all three destinations!
        fs::remove_dir_all(&src_a).unwrap();
        fs::remove_dir_all(&src_b).unwrap();
        fs::remove_dir_all(&src_c).unwrap();
        scan_deployment_target_internal(&store, &target.id).unwrap();

        let a_broken = store.get_target_entry(&entry_a.id).unwrap().unwrap();
        assert_eq!(a_broken.ownership_class, OwnershipClass::BrokenLink);
        assert_eq!(
            a_broken.user_disposition,
            UserDisposition::ExternalOwned,
            "explicit ExternalOwned must survive healthy -> BrokenLink"
        );

        let b_broken = store.get_target_entry(&entry_b.id).unwrap().unwrap();
        assert_eq!(b_broken.ownership_class, OwnershipClass::BrokenLink);
        assert_eq!(b_broken.user_disposition, UserDisposition::Inbox);

        let c_broken = store.get_target_entry(&entry_c.id).unwrap().unwrap();
        assert_eq!(c_broken.ownership_class, OwnershipClass::BrokenLink);
        assert_eq!(
            c_broken.user_disposition,
            UserDisposition::Inbox,
            "automatic ExternalOwned must transition to Inbox when broken"
        );

        // Repair all three destinations!
        write_skill(&src_a, "skill-a", "# a repaired");
        write_skill(&src_b, "orca-cli", "# orca repaired");
        write_skill(&src_c, "skill-c", "# c repaired");
        scan_deployment_target_internal(&store, &target.id).unwrap();

        let a_fixed = store.get_target_entry(&entry_a.id).unwrap().unwrap();
        assert_eq!(a_fixed.ownership_class, OwnershipClass::ThirdParty);
        assert_eq!(a_fixed.user_disposition, UserDisposition::ExternalOwned);

        let b_fixed = store.get_target_entry(&entry_b.id).unwrap().unwrap();
        assert_eq!(b_fixed.ownership_class, OwnershipClass::ThirdParty);
        assert_eq!(
            b_fixed.user_disposition,
            UserDisposition::Inbox,
            "explicit Inbox must survive BrokenLink -> healthy repair"
        );

        let c_fixed = store.get_target_entry(&entry_c.id).unwrap().unwrap();
        assert_eq!(c_fixed.ownership_class, OwnershipClass::ThirdParty);
        assert_eq!(
            c_fixed.user_disposition,
            UserDisposition::ExternalOwned,
            "automatic Inbox must transition back to ExternalOwned when repaired"
        );
    }

    #[test]
    fn w2_r1_pointer_reconcile_copy_discipline_and_scan_error_propagation() {
        use crate::core::skill_store::SkillTargetRecord;

        let scratch = Scratch::new();
        central_repo::ensure_central_repo(false).unwrap();
        let store = SkillStore::new(&scratch.path().join("copy-reconcile.db")).unwrap();

        let sk_empty = insert_managed_skill(&store, "copy-empty-dir", "# empty");
        let sk_unverified = insert_managed_skill(&store, "copy-unverified", "# unverified");
        let sk_symlinked = insert_managed_skill(&store, "copy-now-symlink", "# symlinked");

        let root = scratch.path().join("claude-copy-reconcile");
        fs::create_dir_all(&root).unwrap();

        store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: "global:claude_code".to_string(),
                kind: TargetKind::GlobalAgent,
                agent_key: "claude_code".to_string(),
                instance_key: None,
                project_id: None,
                display_name: "Claude Code".to_string(),
                skills_dir: root.to_string_lossy().to_string(),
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

        // A. `"missing"` copy deployment replaced on disk by an empty directory (no SKILL.md).
        let empty_dir = root.join("copy-empty-dir");
        fs::create_dir_all(&empty_dir).unwrap();
        store
            .insert_target(&SkillTargetRecord {
                id: "st-empty".to_string(),
                skill_id: sk_empty.id.clone(),
                tool: "claude_code".to_string(),
                target_path: empty_dir.to_string_lossy().to_string(),
                mode: "copy".to_string(),
                status: "missing".to_string(),
                synced_at: Some(10),
                last_error: None,
                source_hash: None,
            })
            .unwrap();

        // B. `"missing"` copy deployment replaced on disk by an unverified dir with SKILL.md.
        let unverified_dir = root.join("copy-unverified");
        write_skill(&unverified_dir, "copy-unverified", "# different content");
        store
            .insert_target(&SkillTargetRecord {
                id: "st-unverified".to_string(),
                skill_id: sk_unverified.id.clone(),
                tool: "claude_code".to_string(),
                target_path: unverified_dir.to_string_lossy().to_string(),
                mode: "copy".to_string(),
                status: "missing".to_string(),
                synced_at: Some(10),
                last_error: None,
                source_hash: None,
            })
            .unwrap();

        // C. `"ok"` copy deployment replaced on disk by a symlink pointing to skill.central_path.
        let symlinked_slot = root.join("copy-now-symlink");
        create_link_dir(Path::new(&sk_symlinked.central_path), &symlinked_slot);
        store
            .insert_target(&SkillTargetRecord {
                id: "st-symlinked".to_string(),
                skill_id: sk_symlinked.id.clone(),
                tool: "claude_code".to_string(),
                target_path: symlinked_slot.to_string_lossy().to_string(),
                mode: "copy".to_string(),
                status: "ok".to_string(),
                synced_at: Some(10),
                last_error: None,
                source_hash: None,
            })
            .unwrap();

        let rec = reconcile_global_deployment_pointers_internal(&store, None, false).unwrap();
        let item_empty = rec.items.iter().find(|i| i.skill_id == sk_empty.id).unwrap();
        assert_eq!(
            item_empty.observed_status, "foreign_replaced",
            "empty directory must never heal a missing copy deployment to ok"
        );

        let item_unverified = rec
            .items
            .iter()
            .find(|i| i.skill_id == sk_unverified.id)
            .unwrap();
        assert_eq!(
            item_unverified.observed_status, "missing",
            "pointer-only reconcile must never auto-heal a missing copy deployment without content verification"
        );

        let item_symlinked = rec
            .items
            .iter()
            .find(|i| i.skill_id == sk_symlinked.id)
            .unwrap();
        assert_eq!(
            item_symlinked.observed_status, "foreign_replaced",
            "recorded copy deployment replaced by a symlink to central_path must be marked foreign_replaced"
        );

        // D. Post-scan pointer reconciliation errors MUST propagate from scan_deployment_target_internal!
        let db_path = scratch.path().join("copy-reconcile.db");
        {
            let _hook = on_before_post_scan_reconcile(move |tid| {
                let conn = SkillStore::new(&db_path).unwrap();
                conn.delete_deployment_target(tid).unwrap();
            });
            let err = scan_deployment_target_internal(&store, "global:claude_code").unwrap_err();
            assert_eq!(
                err.kind,
                crate::core::error::ErrorKind::NotFound,
                "post-scan pointer reconciliation error must propagate instead of being discarded"
            );
        }
    }

    #[test]
    fn w2_r2_item_a_h_same_path_same_target_replacement_refused_and_emits_scan_target() {
        let scratch = Scratch::new();
        let store = SkillStore::new(&scratch.path().join("item-a-h.db")).unwrap();
        let home = scratch.path().join("home");
        let claude_dir = home.join(".claude").join("skills");
        fs::create_dir_all(&claude_dir).unwrap();

        let now = chrono::Utc::now().timestamp_millis();
        store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: "global:claude_code".to_string(),
                kind: TargetKind::GlobalAgent,
                agent_key: "claude_code".to_string(),
                instance_key: None,
                project_id: None,
                display_name: "Claude Code".to_string(),
                skills_dir: claude_dir.to_string_lossy().to_string(),
                disabled_dir: None,
                recursive_scan: false,
                sync_mode_override: None,
                auto_link_identical: false,
                discovery_source: "builtin".to_string(),
                enabled: true,
                hidden: false,
                created_at: now,
                updated_at: now,
            })
            .unwrap();

        // Create a dangling link and scan it (persisting `StoredBrokenLinkIdentity`).
        let missing_dest = scratch.path().join("same-missing-dest");
        fs::create_dir_all(&missing_dest).unwrap();
        let link_path = claude_dir.join("replaced-slot");
        create_link_dir(&missing_dest, &link_path);
        fs::remove_dir_all(&missing_dest).unwrap();

        scan_deployment_target_internal(&store, "global:claude_code").unwrap();
        let entry = store
            .list_target_entries(Some("global:claude_code"))
            .unwrap()
            .into_iter()
            .find(|e| e.relative_path == "replaced-slot")
            .expect("scanned broken link entry");
        assert!(store.get_broken_link_identity(&entry.id).unwrap().is_some());

        // Before replacement: EffectiveLoad advertises `RemoveBrokenLink` with this `entry.id`.
        let before = crate::core::effective_load::evaluate_surface(
            &store,
            "claude_code",
            &crate::core::effective_load::EffectiveLoadOptions::default(),
        )
        .unwrap();
        let before_entry = before
            .entries
            .iter()
            .find(|e| e.slug == "replaced-slot")
            .expect("before entry");
        assert!(before_entry.remediations.iter().any(|h| matches!(
            h,
            crate::core::effective_load::EffectiveLoadActionHint::RemoveBrokenLink { entry_id, .. }
                if entry_id == &entry.id
        )));

        // Create the replacement dangling link at a sibling staging path WHILE
        // the original link is still live on disk so its OS file-index/inode
        // remains pinned and cannot be recycled (critical on Linux ext4/tmpfs
        // under concurrent test churn), then swap it into the exact same slot
        // pointing to the exact same missing destination (`sm-a9m`).
        let old_leaf_id = skill_identity::physical_entry_id_for_test(&link_path)
            .expect("original dangling link must have OS physical ID");
        let replacement_staging = claude_dir.join(".replacement-slot-staging");
        fs::create_dir_all(&missing_dest).unwrap();
        create_link_dir(&missing_dest, &replacement_staging);
        fs::remove_dir_all(&missing_dest).unwrap();
        #[cfg(windows)]
        {
            let _ = fs::remove_dir(&link_path).or_else(|_| fs::remove_file(&link_path));
            fs::rename(&replacement_staging, &link_path).unwrap();
        }
        #[cfg(not(windows))]
        {
            fs::rename(&replacement_staging, &link_path).unwrap();
        }
        let new_leaf_id = skill_identity::physical_entry_id_for_test(&link_path)
            .expect("replacement dangling link must have OS physical ID");
        assert_ne!(
            new_leaf_id, old_leaf_id,
            "staged replacement while original link was live must occupy a distinct OS physical ID"
        );

        // EffectiveLoad must now emit `ScanTarget` (NOT `RemoveBrokenLink`).
        let after = crate::core::effective_load::evaluate_surface(
            &store,
            "claude_code",
            &crate::core::effective_load::EffectiveLoadOptions::default(),
        )
        .unwrap();
        let after_entry = after
            .entries
            .iter()
            .find(|e| e.slug == "replaced-slot")
            .expect("after entry");
        assert!(
            after_entry.remediations.iter().any(|h| matches!(
                h,
                crate::core::effective_load::EffectiveLoadActionHint::ScanTarget { target_id, .. }
                    if target_id == "global:claude_code"
            )),
            "replaced link with new leaf physical ID must advertise ScanTarget: {:?}",
            after_entry.remediations
        );
        assert!(!after_entry.remediations.iter().any(|h| matches!(
            h,
            crate::core::effective_load::EffectiveLoadActionHint::RemoveBrokenLink { .. }
        )));

        // Both dry-run and live cleanup MUST refuse with `TargetConflict` and preserve the replacement!
        let err_dry = remove_broken_link_entry_internal(&store, &entry.id, true).unwrap_err();
        assert_eq!(err_dry.kind, crate::core::error::ErrorKind::TargetConflict);
        let err_live = remove_broken_link_entry_internal(&store, &entry.id, false).unwrap_err();
        assert_eq!(err_live.kind, crate::core::error::ErrorKind::TargetConflict);
        assert!(
            fs::symlink_metadata(&link_path).is_ok(),
            "replacement link at same path/same target must remain untouched on disk"
        );
    }

    #[test]
    fn sm_a9m_same_physical_id_mismatched_timestamp_refused_and_legacy_identity_compatible() {
        let scratch = Scratch::new();
        let store = SkillStore::new(&scratch.path().join("sm-a9m-fp.db")).unwrap();
        let home = scratch.path().join("home");
        let claude_dir = home.join(".claude").join("skills");
        fs::create_dir_all(&claude_dir).unwrap();

        let now = chrono::Utc::now().timestamp_millis();
        store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: "global:claude_code".to_string(),
                kind: TargetKind::GlobalAgent,
                agent_key: "claude_code".to_string(),
                instance_key: None,
                project_id: None,
                display_name: "Claude Code".to_string(),
                skills_dir: claude_dir.to_string_lossy().to_string(),
                disabled_dir: None,
                recursive_scan: false,
                sync_mode_override: None,
                auto_link_identical: false,
                discovery_source: "builtin".to_string(),
                enabled: true,
                hidden: false,
                created_at: now,
                updated_at: now,
            })
            .unwrap();

        let missing_dest = scratch.path().join("reused-inode-missing");
        fs::create_dir_all(&missing_dest).unwrap();
        let link_reused = claude_dir.join("reused-inode-slot");
        let link_fresh = claude_dir.join("unchanged-fresh-slot");
        create_link_dir(&missing_dest, &link_reused);
        create_link_dir(&missing_dest, &link_fresh);
        fs::remove_dir_all(&missing_dest).unwrap();

        scan_deployment_target_internal(&store, "global:claude_code").unwrap();
        let entries = store.list_target_entries(Some("global:claude_code")).unwrap();
        let reused_entry = entries
            .iter()
            .find(|e| e.relative_path == "reused-inode-slot")
            .expect("scanned reused-inode-slot")
            .clone();
        let fresh_entry = entries
            .iter()
            .find(|e| e.relative_path == "unchanged-fresh-slot")
            .expect("scanned unchanged-fresh-slot")
            .clone();

        let stored = store
            .get_broken_link_identity(&reused_entry.id)
            .unwrap()
            .expect("stored broken link identity");
        assert!(
            stored.leaf_timestamp_fingerprint.is_some(),
            "scan must record rename-invariant leaf timestamp fingerprint"
        );

        // 1. Freshly scanned unchanged link with timestamp fingerprint passes full live removal
        //    (proving `leaf_timestamp_fingerprint` survives same-parent quarantine rename).
        let live_fresh = remove_broken_link_entry_internal(&store, &fresh_entry.id, false)
            .expect("unchanged broken link with timestamp fingerprint must remove cleanly");
        assert!(live_fresh.ok && live_fresh.removed_from_disk && live_fresh.db_entry_removed);
        assert!(fs::symlink_metadata(&link_fresh).is_err());

        // 2. Simulate Linux ext4/tmpfs `(dev, ino)` inode reuse: keep `parent_physical_id`,
        //    `leaf_physical_id`, `entry_kind`, `found_path`, and `link_target` identical,
        //    changing ONLY `leaf_timestamp_fingerprint`.
        let mut stale_ts_identity = stored.clone();
        stale_ts_identity.leaf_timestamp_fingerprint = Some("stale-prev-link-ts".to_string());
        store
            .in_write_transaction(|conn| {
                target_registry::upsert_broken_link_identity_in_conn(
                    conn,
                    &reused_entry.id,
                    &stale_ts_identity,
                )
            })
            .unwrap();

        let eval_after = crate::core::effective_load::evaluate_surface(
            &store,
            "claude_code",
            &crate::core::effective_load::EffectiveLoadOptions::default(),
        )
        .unwrap();
        let eval_reused = eval_after
            .entries
            .iter()
            .find(|e| e.slug == "reused-inode-slot")
            .expect("reused-inode-slot in effective load");
        assert!(
            eval_reused.remediations.iter().any(|h| matches!(
                h,
                crate::core::effective_load::EffectiveLoadActionHint::ScanTarget { target_id, .. }
                    if target_id == "global:claude_code"
            )),
            "same physical ID with changed leaf timestamp must advertise ScanTarget: {:?}",
            eval_reused.remediations
        );
        assert!(!eval_reused.remediations.iter().any(|h| matches!(
            h,
            crate::core::effective_load::EffectiveLoadActionHint::RemoveBrokenLink { .. }
        )));

        let inbox_list =
            list_inbox_items_internal(&store, Some("global:claude_code"), true, true).unwrap();
        let inbox_reused = inbox_list
            .items
            .iter()
            .find(|i| i.id == reused_entry.id)
            .expect("reused-inode-slot in inbox list");
        assert!(
            !inbox_reused.can_remove_broken_link,
            "inbox eligibility must block removal when leaf timestamp fingerprint drifted"
        );

        let err_dry =
            remove_broken_link_entry_internal(&store, &reused_entry.id, true).unwrap_err();
        assert_eq!(err_dry.kind, crate::core::error::ErrorKind::TargetConflict);
        let err_live =
            remove_broken_link_entry_internal(&store, &reused_entry.id, false).unwrap_err();
        assert_eq!(err_live.kind, crate::core::error::ErrorKind::TargetConflict);
        assert!(
            fs::symlink_metadata(&link_reused).is_ok(),
            "link with mismatched leaf timestamp fingerprint must stay untouched on disk"
        );

        // 3. Legacy pre-upgrade StoredBrokenLinkIdentity JSON (omitting
        //    `leaf_timestamp_fingerprint`) must remain backward-compatible.
        let mut legacy_identity = stored;
        legacy_identity.leaf_timestamp_fingerprint = None;
        let serialized_legacy = serde_json::to_string(&legacy_identity).unwrap();
        assert!(
            !serialized_legacy.contains("leaf_timestamp_fingerprint"),
            "None fingerprint must omit JSON field for backward compatibility"
        );
        let parsed_legacy: StoredBrokenLinkIdentity =
            serde_json::from_str(&serialized_legacy).unwrap();
        assert_eq!(parsed_legacy.leaf_timestamp_fingerprint, None);

        store
            .in_write_transaction(|conn| {
                target_registry::upsert_broken_link_identity_in_conn(
                    conn,
                    &reused_entry.id,
                    &parsed_legacy,
                )
            })
            .unwrap();

        let eval_legacy = crate::core::effective_load::evaluate_surface(
            &store,
            "claude_code",
            &crate::core::effective_load::EffectiveLoadOptions::default(),
        )
        .unwrap();
        let eval_legacy_entry = eval_legacy
            .entries
            .iter()
            .find(|e| e.slug == "reused-inode-slot")
            .expect("legacy entry in effective load");
        assert!(eval_legacy_entry.remediations.iter().any(|h| matches!(
            h,
            crate::core::effective_load::EffectiveLoadActionHint::RemoveBrokenLink { entry_id, .. }
                if entry_id == &reused_entry.id
        )));

        let inbox_legacy =
            list_inbox_items_internal(&store, Some("global:claude_code"), true, true).unwrap();
        let inbox_legacy_item = inbox_legacy
            .items
            .iter()
            .find(|i| i.id == reused_entry.id)
            .expect("legacy entry in inbox list");
        assert!(
            inbox_legacy_item.can_remove_broken_link,
            "legacy pre-upgrade broken link identity must remain eligible in inbox list"
        );
        assert!(inbox_legacy_item.broken_link_blocked_reason.is_none());

        let live_legacy = remove_broken_link_entry_internal(&store, &reused_entry.id, false)
            .expect("legacy pre-upgrade broken link identity must remain removable");
        assert!(live_legacy.ok && live_legacy.removed_from_disk && live_legacy.db_entry_removed);
        assert!(fs::symlink_metadata(&link_reused).is_err());
    }

    #[test]
    fn codex_sma9m_1_failed_or_swapped_observation_during_rescan_never_downgrades_identity() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let scratch = Scratch::new();
        let store = SkillStore::new(&scratch.path().join("codex-sma9m-1.db")).unwrap();
        let home = scratch.path().join("home");
        let claude_dir = home.join(".claude").join("skills");
        fs::create_dir_all(&claude_dir).unwrap();

        let now = chrono::Utc::now().timestamp_millis();
        store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: "global:claude_code".to_string(),
                kind: TargetKind::GlobalAgent,
                agent_key: "claude_code".to_string(),
                instance_key: None,
                project_id: None,
                display_name: "Claude Code".to_string(),
                skills_dir: claude_dir.to_string_lossy().to_string(),
                disabled_dir: None,
                recursive_scan: false,
                sync_mode_override: None,
                auto_link_identical: false,
                discovery_source: "builtin".to_string(),
                enabled: true,
                hidden: false,
                created_at: now,
                updated_at: now,
            })
            .unwrap();

        let missing_dest = scratch.path().join("sma9m1-missing");
        fs::create_dir_all(&missing_dest).unwrap();
        let link_path = claude_dir.join("rescan-race-slot");
        create_link_dir(&missing_dest, &link_path);
        fs::remove_dir_all(&missing_dest).unwrap();

        // Initial clean scan writes a strong identity with a live paired fingerprint.
        let initial = scan_deployment_target_internal(&store, "global:claude_code").unwrap();
        assert!(initial.complete);
        let entry = store
            .list_target_entries(Some("global:claude_code"))
            .unwrap()
            .into_iter()
            .find(|e| e.relative_path == "rescan-race-slot")
            .expect("scanned broken link");
        let strong_identity = store
            .get_broken_link_identity(&entry.id)
            .unwrap()
            .expect("initial strong identity");
        assert!(strong_identity.leaf_timestamp_fingerprint.is_some());

        // A. Failed observation during rescan must mark scan incomplete, NEVER write a
        //    legacy `None`-fingerprint identity (it prunes the stale identity instead),
        //    withhold `RemoveBrokenLink`, and refuse both dry-run and live cleanup.
        {
            let _fail_obs = skill_identity::LeafObservationOverrideGuard::new(|_, _| None);
            let rescan = scan_deployment_target_internal(&store, "global:claude_code").unwrap();
            assert!(
                !rescan.complete,
                "failed paired leaf observation during rescan must mark scan incomplete"
            );
        }
        assert!(
            store.get_broken_link_identity(&entry.id).unwrap().is_none(),
            "failed rescan observation must prune identity rather than downgrading to legacy None fingerprint"
        );

        let eval_after_fail = crate::core::effective_load::evaluate_surface(
            &store,
            "claude_code",
            &crate::core::effective_load::EffectiveLoadOptions::default(),
        )
        .unwrap();
        let eval_entry = eval_after_fail
            .entries
            .iter()
            .find(|e| e.slug == "rescan-race-slot")
            .expect("entry in effective load");
        assert!(eval_entry.remediations.iter().any(|h| matches!(
            h,
            crate::core::effective_load::EffectiveLoadActionHint::ScanTarget { target_id, .. }
                if target_id == "global:claude_code"
        )));
        assert!(!eval_entry.remediations.iter().any(|h| matches!(
            h,
            crate::core::effective_load::EffectiveLoadActionHint::RemoveBrokenLink { .. }
        )));
        let inbox_after_fail =
            list_inbox_items_internal(&store, Some("global:claude_code"), true, true).unwrap();
        let inbox_item = inbox_after_fail
            .items
            .iter()
            .find(|i| i.id == entry.id)
            .expect("entry in inbox");
        assert!(!inbox_item.can_remove_broken_link);
        assert_eq!(
            remove_broken_link_entry_internal(&store, &entry.id, true)
                .unwrap_err()
                .kind,
            crate::core::error::ErrorKind::TargetConflict
        );
        assert_eq!(
            remove_broken_link_entry_internal(&store, &entry.id, false)
                .unwrap_err()
                .kind,
            crate::core::error::ErrorKind::TargetConflict
        );
        assert!(fs::symlink_metadata(&link_path).is_ok());

        // Restore strong identity via clean rescan, then inject a mid-scan replacement
        // between pre-resolve and post-resolve observations (`obs_before != obs_after`).
        assert!(scan_deployment_target_internal(&store, "global:claude_code").unwrap().complete);
        assert!(store.get_broken_link_identity(&entry.id).unwrap().is_some());

        let calls = Arc::new(AtomicUsize::new(0));
        {
            let calls_clone = Arc::clone(&calls);
            let _swap_obs = skill_identity::LeafObservationOverrideGuard::new(move |_, obs| {
                let n = calls_clone.fetch_add(1, Ordering::SeqCst);
                obs.map(|mut o| {
                    if n >= 1 {
                        o.leaf_fingerprint = format!("{};swapped-mid-scan", o.leaf_fingerprint);
                    }
                    o
                })
            });
            let rescan_swap = scan_deployment_target_internal(&store, "global:claude_code").unwrap();
            assert!(
                !rescan_swap.complete,
                "mid-scan leaf replacement between observations must mark scan incomplete"
            );
        }
        assert!(
            calls.load(Ordering::SeqCst) >= 2,
            "scan must bracket broken-link resolution with pre and post paired observations"
        );
        assert!(
            store.get_broken_link_identity(&entry.id).unwrap().is_none(),
            "mid-scan replacement must withhold identity rather than storing a split pair"
        );
        assert_eq!(
            remove_broken_link_entry_internal(&store, &entry.id, true)
                .unwrap_err()
                .kind,
            crate::core::error::ErrorKind::TargetConflict
        );
        assert_eq!(
            remove_broken_link_entry_internal(&store, &entry.id, false)
                .unwrap_err()
                .kind,
            crate::core::error::ErrorKind::TargetConflict
        );
        assert!(
            fs::symlink_metadata(&link_path).is_ok(),
            "replacement link must remain preserved on disk"
        );
    }

    #[test]
    fn codex_sma9m_2_same_id_and_same_timestamps_with_distinct_linux_fh_generation_refused() {
        let scratch = Scratch::new();
        let store = SkillStore::new(&scratch.path().join("codex-sma9m-2.db")).unwrap();
        let home = scratch.path().join("home");
        let claude_dir = home.join(".claude").join("skills");
        fs::create_dir_all(&claude_dir).unwrap();

        let now = chrono::Utc::now().timestamp_millis();
        store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: "global:claude_code".to_string(),
                kind: TargetKind::GlobalAgent,
                agent_key: "claude_code".to_string(),
                instance_key: None,
                project_id: None,
                display_name: "Claude Code".to_string(),
                skills_dir: claude_dir.to_string_lossy().to_string(),
                disabled_dir: None,
                recursive_scan: false,
                sync_mode_override: None,
                auto_link_identical: false,
                discovery_source: "builtin".to_string(),
                enabled: true,
                hidden: false,
                created_at: now,
                updated_at: now,
            })
            .unwrap();

        let missing_dest = scratch.path().join("sma9m2-missing");
        fs::create_dir_all(&missing_dest).unwrap();
        let link_path = claude_dir.join("same-tick-gen-slot");
        create_link_dir(&missing_dest, &link_path);
        fs::remove_dir_all(&missing_dest).unwrap();

        // Scan link A with Linux `name_to_handle_at` generation A (`fh=1:...acfd182d`).
        let fp_gen_a = "unix:m=1798052227:909885817;b=1798052227:909885817;fh=1:fd2d0000acfd182d";
        let fp_gen_b = "unix:m=1798052227:909885817;b=1798052227:909885817;fh=1:fd2d0000a393344c";
        {
            let _gen_a = skill_identity::LeafObservationOverrideGuard::new(move |_, obs| {
                obs.map(|mut o| {
                    o.leaf_fingerprint = fp_gen_a.to_string();
                    o
                })
            });
            assert!(scan_deployment_target_internal(&store, "global:claude_code").unwrap().complete);
        }
        let entry = store
            .list_target_entries(Some("global:claude_code"))
            .unwrap()
            .into_iter()
            .find(|e| e.relative_path == "same-tick-gen-slot")
            .expect("scanned same-tick-gen-slot");
        assert_eq!(
            store
                .get_broken_link_identity(&entry.id)
                .unwrap()
                .unwrap()
                .leaf_timestamp_fingerprint
                .as_deref(),
            Some(fp_gen_a)
        );

        // With matching generation A, all surfaces allow cleanup.
        {
            let _gen_a = skill_identity::LeafObservationOverrideGuard::new(move |_, obs| {
                obs.map(|mut o| {
                    o.leaf_fingerprint = fp_gen_a.to_string();
                    o
                })
            });
            let eval_a = crate::core::effective_load::evaluate_surface(
                &store,
                "claude_code",
                &crate::core::effective_load::EffectiveLoadOptions::default(),
            )
            .unwrap();
            let item_a = eval_a
                .entries
                .iter()
                .find(|e| e.slug == "same-tick-gen-slot")
                .expect("eval gen A");
            assert!(item_a.remediations.iter().any(|h| matches!(
                h,
                crate::core::effective_load::EffectiveLoadActionHint::RemoveBrokenLink { entry_id, .. }
                    if entry_id == &entry.id
            )));
            let dry_a = remove_broken_link_entry_internal(&store, &entry.id, true).unwrap();
            assert!(dry_a.ok && dry_a.dry_run);
        }

        // Now simulate same-coarse-tick ext4 inode reuse: identical `(dev, ino)`,
        // identical `mtime`, identical `btime`, differing ONLY in `fh` generation!
        {
            let _gen_b = skill_identity::LeafObservationOverrideGuard::new(move |_, obs| {
                obs.map(|mut o| {
                    o.leaf_fingerprint = fp_gen_b.to_string();
                    o
                })
            });

            let eval_b = crate::core::effective_load::evaluate_surface(
                &store,
                "claude_code",
                &crate::core::effective_load::EffectiveLoadOptions::default(),
            )
            .unwrap();
            let item_b = eval_b
                .entries
                .iter()
                .find(|e| e.slug == "same-tick-gen-slot")
                .expect("eval gen B");
            assert!(
                item_b.remediations.iter().any(|h| matches!(
                    h,
                    crate::core::effective_load::EffectiveLoadActionHint::ScanTarget { target_id, .. }
                        if target_id == "global:claude_code"
                )),
                "distinct Linux fh generation with identical ID/mtime/btime must emit ScanTarget: {:?}",
                item_b.remediations
            );
            assert!(!item_b.remediations.iter().any(|h| matches!(
                h,
                crate::core::effective_load::EffectiveLoadActionHint::RemoveBrokenLink { .. }
            )));

            let inbox_b =
                list_inbox_items_internal(&store, Some("global:claude_code"), true, true).unwrap();
            let inbox_item_b = inbox_b
                .items
                .iter()
                .find(|i| i.id == entry.id)
                .expect("inbox gen B");
            assert!(!inbox_item_b.can_remove_broken_link);

            let err_dry = remove_broken_link_entry_internal(&store, &entry.id, true).unwrap_err();
            assert_eq!(err_dry.kind, crate::core::error::ErrorKind::TargetConflict);
            let err_live =
                remove_broken_link_entry_internal(&store, &entry.id, false).unwrap_err();
            assert_eq!(err_live.kind, crate::core::error::ErrorKind::TargetConflict);
            assert!(
                fs::symlink_metadata(&link_path).is_ok(),
                "replacement link with distinct fh generation must remain untouched on disk"
            );
        }
    }

    #[test]
    fn codex_sma9m_quarantine_hook_fingerprint_swap_rolls_back_and_preserves_db() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        let scratch = Scratch::new();
        let store = SkillStore::new(&scratch.path().join("codex-sma9m-qhook.db")).unwrap();
        let home = scratch.path().join("home");
        let claude_dir = home.join(".claude").join("skills");
        fs::create_dir_all(&claude_dir).unwrap();

        let now = chrono::Utc::now().timestamp_millis();
        store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: "global:claude_code".to_string(),
                kind: TargetKind::GlobalAgent,
                agent_key: "claude_code".to_string(),
                instance_key: None,
                project_id: None,
                display_name: "Claude Code".to_string(),
                skills_dir: claude_dir.to_string_lossy().to_string(),
                disabled_dir: None,
                recursive_scan: false,
                sync_mode_override: None,
                auto_link_identical: false,
                discovery_source: "builtin".to_string(),
                enabled: true,
                hidden: false,
                created_at: now,
                updated_at: now,
            })
            .unwrap();

        let missing_dest = scratch.path().join("qhook-missing");
        fs::create_dir_all(&missing_dest).unwrap();
        let link_path = claude_dir.join("quarantine-swap-slot");
        create_link_dir(&missing_dest, &link_path);
        fs::remove_dir_all(&missing_dest).unwrap();

        assert!(scan_deployment_target_internal(&store, "global:claude_code").unwrap().complete);
        let entry = store
            .list_target_entries(Some("global:claude_code"))
            .unwrap()
            .into_iter()
            .find(|e| e.relative_path == "quarantine-swap-slot")
            .expect("scanned quarantine-swap-slot");
        let stored_before = store
            .get_broken_link_identity(&entry.id)
            .unwrap()
            .expect("stored identity before hook");

        // Flip leaf fingerprint/generation right before quarantine (after planning
        // already passed!), keeping physical_id and link_target identical.
        let swapped = Arc::new(AtomicBool::new(false));
        {
            let swapped_obs = Arc::clone(&swapped);
            let _obs_guard = skill_identity::LeafObservationOverrideGuard::new(move |_, obs| {
                obs.map(|mut o| {
                    if swapped_obs.load(Ordering::SeqCst) {
                        o.leaf_fingerprint =
                            format!("{};fh=1:replaced-before-quarantine", o.leaf_fingerprint);
                    }
                    o
                })
            });
            let swapped_hook = Arc::clone(&swapped);
            let _q_hook = on_before_broken_link_quarantine(move |_| {
                swapped_hook.store(true, Ordering::SeqCst);
            });

            let err = remove_broken_link_entry_internal(&store, &entry.id, false).unwrap_err();
            assert_eq!(err.kind, crate::core::error::ErrorKind::TargetConflict);
            let msg = err.to_string();
            assert!(
                msg.contains("quarantined leaf") && msg.contains("restored entry on disk"),
                "expected quarantine mismatch + rollback message, got: {msg}"
            );
        }

        assert!(
            swapped.load(Ordering::SeqCst),
            "before-quarantine hook must have fired"
        );
        assert!(
            fs::symlink_metadata(&link_path).is_ok(),
            "quarantined link must be rolled back intact to original slot"
        );
        let leftover_quarantine: Vec<_> = fs::read_dir(&claude_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with(".sm-broken-unlink-"))
            .collect();
        assert!(
            leftover_quarantine.is_empty(),
            "no orphaned quarantine entry may remain after rollback: {leftover_quarantine:?}"
        );
        assert!(store.get_target_entry(&entry.id).unwrap().is_some());
        assert_eq!(
            store.get_broken_link_identity(&entry.id).unwrap(),
            Some(stored_before)
        );

        // Without swap, genuine unchanged link removes cleanly after rollback!
        let cleaned = remove_broken_link_entry_internal(&store, &entry.id, false)
            .expect("unchanged link after rollback must clean up cleanly");
        assert!(cleaned.ok && cleaned.removed_from_disk && cleaned.db_entry_removed);
        assert!(fs::symlink_metadata(&link_path).is_err());
        assert!(store.get_target_entry(&entry.id).unwrap().is_none());
    }

    #[test]
    fn w2_r2_item_a_final_unlink_failure_restores_disk_and_db_or_preserves_quarantine() {
        let scratch = Scratch::new();
        let store = SkillStore::new(&scratch.path().join("item-a-recovery.db")).unwrap();
        let root = scratch.path().join("recovery-target");
        fs::create_dir_all(&root).unwrap();

        let now = chrono::Utc::now().timestamp_millis();
        store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: "instance:hermes:profile:rec".to_string(),
                kind: TargetKind::AgentInstance,
                agent_key: "hermes".to_string(),
                instance_key: Some("profile:rec".to_string()),
                project_id: None,
                display_name: "Hermes (rec)".to_string(),
                skills_dir: root.to_string_lossy().to_string(),
                disabled_dir: None,
                recursive_scan: true,
                sync_mode_override: Some("copy".to_string()),
                auto_link_identical: false,
                discovery_source: "hermes_profile".to_string(),
                enabled: true,
                hidden: false,
                created_at: now,
                updated_at: now,
            })
            .unwrap();

        let missing_dest = scratch.path().join("rec-missing");
        fs::create_dir_all(&missing_dest).unwrap();
        let link_path = root.join("broken-rec");
        create_link_dir(&missing_dest, &link_path);
        fs::remove_dir_all(&missing_dest).unwrap();

        scan_deployment_target_internal(&store, "instance:hermes:profile:rec").unwrap();
        let entry = store
            .list_target_entries(Some("instance:hermes:profile:rec"))
            .unwrap()
            .into_iter()
            .find(|e| e.relative_path == "broken-rec")
            .unwrap();
        // Record an explicit disposition to prove recovery restores it too.
        store
            .set_target_entry_disposition_by_id(&entry.id, UserDisposition::Ignored)
            .unwrap();

        // Branch 1: `entry_path` is free -> final unlink error restores link + DB row + StoredBrokenLinkIdentity + explicit disposition!
        let plan = validate_broken_link_removal_plan(&store, &entry.id).unwrap();
        let q1 = plan.parent_dir.join(".sm-broken-unlink-test-1");
        sync_engine::rename_noreplace(&plan.entry_path, &q1).unwrap();
        store.delete_target_entry(&entry.id).unwrap();
        assert!(store.get_target_entry(&entry.id).unwrap().is_none());
        assert!(store.get_broken_link_identity(&entry.id).unwrap().is_none());

        let err1 = finalize_broken_link_unlink_with_recovery(
            &store,
            &plan,
            &q1,
            Some(UserDisposition::Ignored),
            |_, _| Err(AppError::io("simulated unlink permission denied")),
        )
        .unwrap_err();
        assert!(err1.to_string().contains("rolled back database record"));
        assert!(
            fs::symlink_metadata(&plan.entry_path).is_ok(),
            "quarantined link must be restored to original path"
        );
        assert!(fs::symlink_metadata(&q1).is_err());
        let restored_row = store
            .get_target_entry(&entry.id)
            .unwrap()
            .expect("DB row must be restored");
        assert_eq!(restored_row.user_disposition, UserDisposition::Ignored);
        assert_eq!(
            store.get_broken_link_identity(&entry.id).unwrap(),
            Some(plan.stored_identity.clone())
        );
        assert_eq!(
            store
                .list_explicit_entry_dispositions()
                .unwrap()
                .get(&entry.id)
                .map(String::as_str),
            Some("ignored")
        );

        // Branch 2: `entry_path` became occupied concurrently -> quarantine path is preserved and named in error!
        let q2 = plan.parent_dir.join(".sm-broken-unlink-test-2");
        sync_engine::rename_noreplace(&plan.entry_path, &q2).unwrap();
        fs::create_dir_all(&plan.entry_path).unwrap();
        let err2 = finalize_broken_link_unlink_with_recovery(
            &store,
            &plan,
            &q2,
            None,
            |_, _| Err(AppError::io("simulated unlink busy")),
        )
        .unwrap_err();
        let err2_msg = err2.to_string();
        assert!(
            err2_msg.contains(&q2.display().to_string()),
            "error must name preserved quarantine path: {err2_msg}"
        );
        assert!(
            fs::symlink_metadata(&q2).is_ok(),
            "quarantined link must remain preserved on disk for recovery"
        );
    }

    #[test]
    fn w3_r1_list_inbox_items_reports_broken_link_eligibility_and_manifest_protection() {
        let scratch = Scratch::new();
        let store = SkillStore::new(&scratch.path().join("inbox-broken-elig.db")).unwrap();
        let root = scratch.path().join("hermes-skills");
        fs::create_dir_all(&root).unwrap();

        let now = chrono::Utc::now().timestamp_millis();
        store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: "instance:hermes:profile:elig".to_string(),
                kind: TargetKind::AgentInstance,
                agent_key: "hermes".to_string(),
                instance_key: Some("profile:elig".to_string()),
                project_id: None,
                display_name: "Hermes Elig".to_string(),
                skills_dir: root.to_string_lossy().to_string(),
                disabled_dir: None,
                recursive_scan: true,
                sync_mode_override: None,
                auto_link_identical: false,
                discovery_source: "manual".to_string(),
                enabled: true,
                hidden: false,
                created_at: now,
                updated_at: now,
            })
            .unwrap();

        let gone_a = scratch.path().join("gone-a");
        let gone_b = scratch.path().join("gone-b");
        fs::create_dir_all(&gone_a).unwrap();
        fs::create_dir_all(&gone_b).unwrap();
        let link_ok = root.join("removable-broken");
        let link_prot = root.join("stock-broken");
        create_link_dir(&gone_a, &link_ok);
        create_link_dir(&gone_b, &link_prot);
        fs::remove_dir_all(&gone_a).unwrap();
        fs::remove_dir_all(&gone_b).unwrap();
        fs::write(root.join(".bundled_manifest"), "stock-broken:deadbeef\n").unwrap();

        scan_deployment_target_internal(&store, "instance:hermes:profile:elig").unwrap();

        let list = list_inbox_items_internal(
            &store,
            Some("instance:hermes:profile:elig"),
            true,
            true,
        )
        .unwrap();

        let ok_item = list
            .items
            .iter()
            .find(|i| i.relative_path == "removable-broken")
            .expect("removable broken item");
        assert!(ok_item.can_remove_broken_link);
        assert!(ok_item.broken_link_blocked_reason.is_none());

        let prot_item = list
            .items
            .iter()
            .find(|i| i.relative_path == "stock-broken")
            .expect("protected broken item");
        assert!(!prot_item.can_remove_broken_link);
        assert!(
            prot_item
                .broken_link_blocked_reason
                .as_deref()
                .unwrap_or("")
                .contains(".bundled_manifest"),
            "expected .bundled_manifest protection reason, got: {:?}",
            prot_item.broken_link_blocked_reason
        );
    }

    #[test]
    fn w3_r2_inbox_broken_link_eligibility_rechecks_live_state_and_destination() {
        let scratch = central_repo::Scratch::new();
        fs::create_dir_all(central_repo::base_dir()).unwrap();
        let store = SkillStore::new(&central_repo::db_path()).unwrap();
        let now = chrono::Utc::now().timestamp_millis();

        let root = scratch.path().join("hermes-live-elig");
        fs::create_dir_all(&root).unwrap();
        store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: "instance:hermes:profile:liveelig".to_string(),
                kind: TargetKind::AgentInstance,
                agent_key: "hermes".to_string(),
                instance_key: Some("profile:liveelig".to_string()),
                project_id: None,
                display_name: "Hermes (liveelig)".to_string(),
                skills_dir: root.to_string_lossy().to_string(),
                disabled_dir: None,
                recursive_scan: true,
                sync_mode_override: None,
                auto_link_identical: false,
                discovery_source: "manual".to_string(),
                enabled: true,
                hidden: false,
                created_at: now,
                updated_at: now,
            })
            .unwrap();

        let gone_fresh = scratch.path().join("gone-fresh");
        let gone_restored = scratch.path().join("gone-restored");
        let gone_repointed_old = scratch.path().join("gone-repointed-old");
        let gone_repointed_new = scratch.path().join("gone-repointed-new");
        for d in [&gone_fresh, &gone_restored, &gone_repointed_old, &gone_repointed_new] {
            fs::create_dir_all(d).unwrap();
        }

        let link_fresh = root.join("fresh-broken");
        let link_restored = root.join("restored-broken");
        let link_repointed = root.join("repointed-broken");
        create_link_dir(&gone_fresh, &link_fresh);
        create_link_dir(&gone_restored, &link_restored);
        create_link_dir(&gone_repointed_old, &link_repointed);

        fs::remove_dir_all(&gone_fresh).unwrap();
        fs::remove_dir_all(&gone_restored).unwrap();
        fs::remove_dir_all(&gone_repointed_old).unwrap();

        scan_deployment_target_internal(&store, "instance:hermes:profile:liveelig").unwrap();

        // Drift 1: restore `gone_restored` so `restored-broken` is no longer dangling.
        fs::create_dir_all(&gone_restored).unwrap();

        // Drift 2: repoint `repointed-broken` to a DIFFERENT missing destination.
        #[cfg(windows)]
        let _ = fs::remove_dir(&link_repointed);
        #[cfg(not(windows))]
        let _ = fs::remove_file(&link_repointed);
        create_link_dir(&gone_repointed_new, &link_repointed);
        fs::remove_dir_all(&gone_repointed_new).unwrap();

        let list = list_inbox_items_internal(
            &store,
            Some("instance:hermes:profile:liveelig"),
            true,
            true,
        )
        .unwrap();

        let fresh = list
            .items
            .iter()
            .find(|i| i.relative_path == "fresh-broken")
            .expect("fresh broken link");
        assert!(fresh.can_remove_broken_link);
        assert!(fresh.broken_link_blocked_reason.is_none());

        let restored = list
            .items
            .iter()
            .find(|i| i.relative_path == "restored-broken")
            .expect("restored broken link");
        assert!(!restored.can_remove_broken_link);
        assert!(
            restored
                .broken_link_blocked_reason
                .as_deref()
                .unwrap_or("")
                .to_ascii_lowercase()
                .contains("rescan"),
            "restored link must include rescan reason, got: {:?}",
            restored.broken_link_blocked_reason
        );

        let repointed = list
            .items
            .iter()
            .find(|i| i.relative_path == "repointed-broken")
            .expect("repointed broken link");
        assert!(!repointed.can_remove_broken_link);
        assert!(
            repointed
                .broken_link_blocked_reason
                .as_deref()
                .unwrap_or("")
                .to_ascii_lowercase()
                .contains("rescan"),
            "repointed link must include rescan reason, got: {:?}",
            repointed.broken_link_blocked_reason
        );
    }

    #[test]
    fn w3_r3_inbox_broken_link_eligibility_fails_closed_when_deployment_list_errors() {
        let scratch = central_repo::Scratch::new();
        fs::create_dir_all(central_repo::base_dir()).unwrap();
        let db_path = central_repo::db_path();
        let store = SkillStore::new(&db_path).unwrap();
        let now = chrono::Utc::now().timestamp_millis();

        let root = scratch.path().join("hermes-ownership-err");
        fs::create_dir_all(&root).unwrap();
        let target_id = "instance:hermes:profile:ownerr";
        let target = DeploymentTargetRecord {
            id: target_id.to_string(),
            kind: TargetKind::AgentInstance,
            agent_key: "hermes".to_string(),
            instance_key: Some("profile:ownerr".to_string()),
            project_id: None,
            display_name: "Hermes (ownerr)".to_string(),
            skills_dir: root.to_string_lossy().to_string(),
            disabled_dir: None,
            recursive_scan: true,
            sync_mode_override: None,
            auto_link_identical: false,
            discovery_source: "manual".to_string(),
            enabled: true,
            hidden: false,
            created_at: now,
            updated_at: now,
        };
        store.upsert_deployment_target(&target).unwrap();

        let gone_dir = scratch.path().join("gone-ownership-err");
        fs::create_dir_all(&gone_dir).unwrap();
        let link_slot = root.join("broken-ownerr");
        create_link_dir(&gone_dir, &link_slot);
        fs::remove_dir_all(&gone_dir).unwrap();

        scan_deployment_target_internal(&store, target_id).unwrap();
        let entries = store.list_target_entries(Some(target_id)).unwrap();
        let entry = entries
            .iter()
            .find(|e| e.relative_path == "broken-ownerr")
            .expect("scanned broken link entry");

        let guard = crate::core::target_sync::TargetProtectionGuard::load(&root)
            .map_err(|err| format!("{err:#}"));

        // Healthy DB -> eligible for removal.
        let (can_before, reason_before) = evaluate_broken_link_removal_eligibility_readonly(
            &store,
            target_id,
            &target.skills_dir,
            entry,
            Some(guard.as_ref().map_err(String::as_str)),
        );
        assert!(can_before, "healthy broken link should be removable: {reason_before:?}");
        assert!(reason_before.is_none());

        // Break `deployments` queries so `store.list_all_deployments()` returns `Err`.
        let raw_conn = rusqlite::Connection::open(&db_path).unwrap();
        raw_conn.execute_batch("DROP TABLE deployments;").unwrap();
        drop(raw_conn);

        // Must fail closed with disabled Remove and clear ownership reason (`CODEX-W8-W3-19`).
        let (can_after, reason_after) = evaluate_broken_link_removal_eligibility_readonly(
            &store,
            target_id,
            &target.skills_dir,
            entry,
            Some(guard.as_ref().map_err(String::as_str)),
        );
        assert!(
            !can_after,
            "broken link removal eligibility must fail closed when deployment enumeration errors"
        );
        assert_eq!(
            reason_after.as_deref(),
            Some("Could not verify deployment ownership; refresh and retry")
        );
    }

    #[test]
    fn remove_broken_link_and_bind_diverged_invoke_wsl_probe_at_most_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let scratch = central_repo::Scratch::new();
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();
        let now = chrono::Utc::now().timestamp_millis();

        let probe_calls = Arc::new(AtomicUsize::new(0));
        let running_mode = Arc::new(std::sync::Mutex::new(
            hermes_profiles::WslRunningProbeResult::Confirmed(Vec::new()),
        ));
        let calls_ref = Arc::clone(&probe_calls);
        let mode_ref = Arc::clone(&running_mode);
        let _runner = hermes_profiles::scoped_test_wsl_probe_runner(Arc::new(move || {
            calls_ref.fetch_add(1, Ordering::SeqCst);
            mode_ref.lock().unwrap().clone()
        }));

        // (1) Local target with a broken link + multiple WSL deployment rows in store.
        let local_root = scratch.path().join("broken-link-root");
        fs::create_dir_all(&local_root).unwrap();
        let local_target = DeploymentTargetRecord {
            id: "instance:codex:broken-wsl-probe".to_string(),
            kind: TargetKind::AgentInstance,
            agent_key: "codex".to_string(),
            instance_key: Some("broken-wsl-probe".to_string()),
            project_id: None,
            display_name: "Broken WSL Probe".to_string(),
            skills_dir: local_root.to_string_lossy().to_string(),
            disabled_dir: None,
            recursive_scan: true,
            sync_mode_override: Some("copy".to_string()),
            auto_link_identical: false,
            discovery_source: "manual".to_string(),
            enabled: true,
            hidden: false,
            created_at: now,
            updated_at: now,
        };
        let wsl_target = DeploymentTargetRecord {
            id: "instance:hermes:wsl:freehand".to_string(),
            kind: TargetKind::AgentInstance,
            agent_key: "hermes".to_string(),
            instance_key: Some("wsl:freehand".to_string()),
            project_id: None,
            display_name: "Hermes (WSL freehand)".to_string(),
            skills_dir: r"\\wsl.localhost\freehand\home\u\.hermes\skills".to_string(),
            disabled_dir: None,
            recursive_scan: true,
            sync_mode_override: Some("copy".to_string()),
            auto_link_identical: false,
            discovery_source: "wsl_manual".to_string(),
            enabled: true,
            hidden: false,
            created_at: now,
            updated_at: now,
        };
        store.upsert_deployment_target(&local_target).unwrap();
        store.upsert_deployment_target(&wsl_target).unwrap();

        for idx in 0..4 {
            let sid = format!("wsl-dep-broken-{idx}");
            store
                .insert_skill(&SkillRecord {
                    id: sid.clone(),
                    name: sid.clone(),
                    description: None,
                    source_type: "local".to_string(),
                    source_ref: None,
                    source_ref_resolved: None,
                    source_subpath: None,
                    source_branch: None,
                    source_revision: None,
                    remote_revision: None,
                    central_path: central_repo::skills_dir()
                        .join(&sid)
                        .to_string_lossy()
                        .to_string(),
                    content_hash: None,
                    enabled: true,
                    created_at: now,
                    updated_at: now,
                    status: "ok".to_string(),
                    update_status: "local_only".to_string(),
                    last_checked_at: None,
                    last_check_error: None,
                })
                .unwrap();
            store
                .upsert_deployment(&DeploymentRecord {
                    id: format!("dep-wsl-broken-{idx}"),
                    skill_id: sid.clone(),
                    target_id: wsl_target.id.clone(),
                    relative_path: sid.clone(),
                    target_path: format!(
                        r"\\wsl.localhost\freehand\home\u\.hermes\skills\{sid}"
                    ),
                    mode: "copy".to_string(),
                    enabled: true,
                    status: "ok".to_string(),
                    synced_at: Some(now),
                    last_error: None,
                    source_hash: None,
                    deployed_tree_oid: None,
                })
                .unwrap();
        }

        let gone = scratch.path().join("gone-for-wsl-probe");
        fs::create_dir_all(&gone).unwrap();
        let link_slot = local_root.join("dangling-wsl-probe");
        create_link_dir(&gone, &link_slot);
        fs::remove_dir_all(&gone).unwrap();
        scan_deployment_target_internal(&store, &local_target.id).unwrap();
        let entry = store
            .list_target_entries(Some(&local_target.id))
            .unwrap()
            .into_iter()
            .find(|e| e.relative_path == "dangling-wsl-probe")
            .expect("scanned broken link");

        probe_calls.store(0, Ordering::SeqCst);
        let dry1 = remove_broken_link_entry_internal(&store, &entry.id, true).unwrap();
        assert!(dry1.ok && dry1.dry_run);
        assert_eq!(
            probe_calls.load(Ordering::SeqCst),
            1,
            "remove_broken_link_entry_internal must invoke WSL probe at most once"
        );
        let dry2 = remove_broken_link_entry_internal(&store, &entry.id, true).unwrap();
        assert!(dry2.ok && dry2.dry_run);
        assert_eq!(
            probe_calls.load(Ordering::SeqCst),
            2,
            "second remove_broken_link_entry_internal must re-probe fresh"
        );

        // (2) Two running-path checks inside `bind_diverged_inbox_entry_as_copy_internal`
        //     under a fake running distro, exiting cleanly BEFORE any real UNC access
        //     because the synthetic entry is not `LibraryDiverged` (`CODEX-SMD1J-3`).
        *running_mode.lock().unwrap() =
            hermes_profiles::WslRunningProbeResult::Confirmed(vec!["freehand".to_string()]);
        let wsl_entry = TargetEntryRecord {
            id: "entry-wsl-running-early-exit".to_string(),
            target_id: wsl_target.id.clone(),
            relative_path: "demo".to_string(),
            found_path: r"\\wsl.localhost\freehand\home\u\.hermes\skills\demo".to_string(),
            frontmatter_name: Some("demo".to_string()),
            fingerprint: None,
            ownership_class: OwnershipClass::AgentAuthored,
            matched_skill_id: None,
            user_disposition: UserDisposition::Inbox,
            owner_hint: None,
            link_target: None,
            first_seen_at: now,
            last_seen_at: now,
        };
        store.upsert_target_entry(&wsl_entry).unwrap();

        let fs_log = skill_identity::FsAccessLogGuard::start();
        probe_calls.store(0, Ordering::SeqCst);
        assert!(bind_diverged_inbox_entry_as_copy_internal(&store, &wsl_entry.id).is_err());
        assert_eq!(
            probe_calls.load(Ordering::SeqCst),
            1,
            "bind_diverged_inbox_entry_as_copy_internal must share one WSL probe across both running-path checks"
        );
        assert!(bind_diverged_inbox_entry_as_copy_internal(&store, &wsl_entry.id).is_err());
        assert_eq!(
            probe_calls.load(Ordering::SeqCst),
            2,
            "second bind_diverged_inbox_entry_as_copy_internal must re-probe fresh"
        );
        assert!(
            fs_log.snapshot().is_empty(),
            "safe early exit must issue 0 real UNC filesystem calls"
        );
    }
}
