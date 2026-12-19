//! On-demand Effective Load & context-budget evaluator (`B-1`, `B-2`).
//!
//! Evaluates what each declared [`AgentSurfaceSpec`] actually loads across its
//! ordered precedence stack (project roots, shared `~/.agents/skills`, global
//! agent dirs, instance targets, custom overrides, and optional read-only
//! vendor tiers), using a stat-cached `SKILL.md` frontmatter reader and
//! strictly non-waking component-by-component path validation.
//!
//! Strictly 100% read-only: performs zero SQLite writes and zero disk
//! mutations so it runs identically on live [`SkillStore`] instances and
//! `SkillStore::open_read_only` CLI snapshots.

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

use super::agent_surfaces::{
    self, AgentSurfaceSpec, CollisionPolicy, PromptListingFormat, SurfaceReadRoot, SurfaceRootKind,
};
use super::central_repo;
use super::error::AppError;
use super::hermes_profiles::{self, BundledManifest, HubLockIndex};
use super::ownership_classifier::{
    self, clean_link_target_display, OwnershipContext, UnmanagedEntryInput,
};
use super::skill_identity::{self, NonWakingPathStatus};
use super::skill_metadata::{self, SkillMeta};
use super::skill_store::{ProjectRecord, SkillRecord, SkillStore};
use super::sync_engine::EntryKind;
use super::target_registry::{
    self, effective_home_dir, DeploymentRecord, DeploymentTargetRecord, OwnershipClass,
    TargetEntryRecord, TargetKind,
};
use super::target_sync::safety;

const FRONTMATTER_CACHE_MAX_ENTRIES: usize = 4_096;
const MAX_SKILL_MD_BYTES: u64 = 2 * 1024 * 1024;
const MAX_VENDOR_CONFIG_BYTES: u64 = 2 * 1024 * 1024;
const MAX_RECURSIVE_SCAN_DEPTH: usize = 6;
const NON_DOT_SKIP_DIRS: &[&str] = &["node_modules", "__pycache__", "venv"];

const OWNER_HINT_ANTIGRAVITY_PLUGIN: &str = "antigravity_plugin";
const OWNER_HINT_CODEX_PLUGIN: &str = "codex_plugin";
const OWNER_HINT_CLAUDE_PLUGIN: &str = "claude_plugin";

// ── Public DTOs ──

/// Evaluation options for [`evaluate_surface`] and [`evaluate_all_surfaces`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectiveLoadOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default = "default_true")]
    pub include_vendor_tiers: bool,
}

fn default_true() -> bool {
    true
}

impl Default for EffectiveLoadOptions {
    fn default() -> Self {
        Self {
            project_id: None,
            include_vendor_tiers: true,
        }
    }
}

/// Resolution status of one skill entry within a surface's effective load.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectiveEntryStatus {
    Active,
    HiddenDmi,
    Shadowed,
    DuplicateLoaded,
    BrokenLink,
    ForeignReplaced,
}

/// Reason a surface root or vendor config could not be fully evaluated.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RootSkipReasonDto {
    pub root_label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Machine-readable skip category: `"wsl_stopped"`, `"unavailable"`,
    /// `"hop_limit_or_loop"`, `"io_error"`, `"config_parse_error"`,
    /// `"root_broken"`, or `"root_not_a_directory"`.
    pub kind: String,
    pub message: String,
}

/// Typed 1-click remediation hint surfaced alongside effective-load entries.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum EffectiveLoadActionHint {
    UndeployFromTarget {
        skill_id: String,
        target_id: String,
        target_label: String,
    },
    ForgetDeploymentDbOnly {
        deployment_id: String,
        target_id: String,
    },
    RelinkDeployment {
        deployment_id: String,
        skill_id: String,
        target_id: String,
    },
    RemoveBrokenLink {
        target_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        entry_id: Option<String>,
        path: String,
    },
    InspectShadowDiff {
        winner_path: String,
        shadowed_path: String,
    },
    OpenSkillDetail {
        skill_id: String,
    },
}

/// Surface-format-aware context-budget estimate.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EffectiveLoadBudgetDto {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ceiling_tokens: Option<u32>,
    pub user_roots_tokens: u32,
    pub vendor_tiers_tokens: u32,
    pub total_tokens: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub utilization_pct: Option<f64>,
    pub format: PromptListingFormat,
    pub is_estimate: bool,
    pub note: String,
}

/// Aggregate entry counts across one evaluated surface.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectiveLoadCountsDto {
    pub active_visible: usize,
    pub hidden_dmi: usize,
    pub shadowed: usize,
    pub duplicate_loaded: usize,
    pub name_collisions: usize,
    pub broken_links: usize,
    pub foreign_replaced: usize,
    pub vendor_tier_entries: usize,
}

/// Summary of one ordered read root in a surface's precedence stack.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvaluatedSurfaceRootDto {
    pub rank: usize,
    pub label: String,
    pub kind: SurfaceRootKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_id: Option<String>,
    pub is_vendor_tier: bool,
    pub available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skip_reason: Option<RootSkipReasonDto>,
    pub total_entries: usize,
    pub active_count: usize,
    pub shadowed_count: usize,
    pub duplicate_count: usize,
    pub hidden_dmi_count: usize,
    pub broken_count: usize,
    pub estimated_tokens: u32,
}

/// One discovered skill entry (loaded, shadowed, duplicated, hidden, or broken).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectiveSkillEntryDto {
    pub frontmatter_name: String,
    pub normalized_key: String,
    pub slug: String,
    pub relative_path: String,
    pub source_root_rank: usize,
    pub source_root_label: String,
    pub source_root_kind: SurfaceRootKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployment_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_entry_id: Option<String>,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link_target: Option<String>,
    pub status: EffectiveEntryStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shadowed_by_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ownership_class: Option<OwnershipClass>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_hint: Option<String>,
    pub description_len: usize,
    pub disable_model_invocation: bool,
    pub estimated_tokens: u32,
    pub is_vendor_tier: bool,
    pub is_foreign_replaced: bool,
    pub has_name_collision: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remediations: Vec<EffectiveLoadActionHint>,
}

/// Full effective-load report for one agent surface.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EffectiveLoadReportDto {
    pub surface_id: String,
    pub display_name: String,
    pub primary_agent_key: String,
    pub collision_policy: CollisionPolicy,
    pub prompt_format: PromptListingFormat,
    pub honors_disable_model_invocation: bool,
    pub include_vendor_tiers: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_name: Option<String>,
    pub evaluated_at: i64,
    pub roots: Vec<EvaluatedSurfaceRootDto>,
    pub incomplete_roots: Vec<RootSkipReasonDto>,
    pub budget: EffectiveLoadBudgetDto,
    pub counts: EffectiveLoadCountsDto,
    pub entries: Vec<EffectiveSkillEntryDto>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remediations: Vec<EffectiveLoadActionHint>,
}

// ── Track 2 Delta Simulation DTOs ──

/// One simulated skill addition for [`preview_surface_with_delta`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SimulatedSkillAddition {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill_id: Option<String>,
    pub slug: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frontmatter_name: Option<String>,
    #[serde(default)]
    pub description_len: usize,
    #[serde(default)]
    pub disable_model_invocation: bool,
}

/// One simulated skill removal for [`preview_surface_with_delta`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SimulatedSkillRemoval {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_id: Option<String>,
    pub slug_or_skill_id: String,
}

/// Input delta describing simulated deployments/undeployments on a surface.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectiveLoadSimulationInput {
    #[serde(default)]
    pub additions: Vec<SimulatedSkillAddition>,
    #[serde(default)]
    pub removals: Vec<SimulatedSkillRemoval>,
}

/// One entry whose effective-load state changed during delta simulation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SimulatedEntryChangeDto {
    pub frontmatter_name: String,
    pub normalized_key: String,
    pub slug: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill_id: Option<String>,
    pub estimated_tokens: u32,
}

/// Impact preview produced by [`preview_surface_with_delta`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectiveLoadDeltaDto {
    pub surface_id: String,
    pub before_tokens: u32,
    pub after_tokens: u32,
    pub token_delta: i64,
    pub newly_active: Vec<SimulatedEntryChangeDto>,
    pub newly_shadowed: Vec<SimulatedEntryChangeDto>,
    pub newly_unshadowed: Vec<SimulatedEntryChangeDto>,
    pub new_duplicates: Vec<SimulatedEntryChangeDto>,
    pub new_name_collisions: Vec<SimulatedEntryChangeDto>,
}

// ── Stat-Cached Frontmatter Reader ──

#[derive(Debug, Clone)]
struct CachedSkillFrontmatter {
    modified: Option<SystemTime>,
    file_len: u64,
    meta: SkillMeta,
}

static FRONTMATTER_CACHE: OnceLock<Mutex<HashMap<PathBuf, CachedSkillFrontmatter>>> =
    OnceLock::new();

fn frontmatter_cache() -> &'static Mutex<HashMap<PathBuf, CachedSkillFrontmatter>> {
    FRONTMATTER_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

#[cfg(test)]
pub(crate) fn clear_frontmatter_cache() {
    let mut guard = frontmatter_cache()
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    guard.clear();
}

#[cfg(test)]
pub(crate) fn frontmatter_cache_len() -> usize {
    frontmatter_cache()
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .len()
}

enum SkillMdProbe {
    Found(PathBuf),
    NotFound,
    Skipped(RootSkipReasonDto),
}

/// Locate `SKILL.md` (preferred) or `skill.md` inside an already-validated real
/// directory, validating the marker file itself non-waking so a symlinked
/// `SKILL.md` pointing into a stopped WSL distro or loop can never be probed.
fn find_skill_md_non_waking(validated_dir: &Path, root_label: &str) -> SkillMdProbe {
    let Ok(entries) = std::fs::read_dir(validated_dir) else {
        return SkillMdProbe::NotFound;
    };

    let mut matched_upper: Option<PathBuf> = None;
    let mut matched_lower: Option<PathBuf> = None;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str == "SKILL.md" {
            matched_upper = Some(entry.path());
            break;
        }
        if name_str == "skill.md" && matched_lower.is_none() {
            matched_lower = Some(entry.path());
        }
    }

    let Some(candidate) = matched_upper.or(matched_lower) else {
        return SkillMdProbe::NotFound;
    };

    match skill_identity::resolve_path_non_waking(&candidate, true, false) {
        NonWakingPathStatus::Resolved {
            resolved_path,
            is_dir: false,
            ..
        } => SkillMdProbe::Found(resolved_path),
        NonWakingPathStatus::UnavailableOffline { reason } => {
            SkillMdProbe::Skipped(skip_reason_from_offline(root_label, Some(&candidate), &reason))
        }
        NonWakingPathStatus::HopLimitOrLoop { .. } => SkillMdProbe::Skipped(RootSkipReasonDto {
            root_label: root_label.to_string(),
            path: Some(candidate.to_string_lossy().to_string()),
            kind: "hop_limit_or_loop".to_string(),
            message: format!(
                "Symlink/junction chain exceeded hop limit or looped at {}",
                candidate.display()
            ),
        }),
        NonWakingPathStatus::IoError(msg) => SkillMdProbe::Skipped(RootSkipReasonDto {
            root_label: root_label.to_string(),
            path: Some(candidate.to_string_lossy().to_string()),
            kind: "io_error".to_string(),
            message: msg,
        }),
        _ => SkillMdProbe::NotFound,
    }
}

/// Read and parse `SKILL.md` frontmatter from an already-validated regular file
/// path using the process-wide `(path, mtime, size)` stat cache.
fn read_frontmatter_cached(validated_skill_md: &Path) -> SkillMeta {
    let Ok(meta) = std::fs::metadata(validated_skill_md) else {
        return SkillMeta::default();
    };
    if !meta.is_file() {
        return SkillMeta::default();
    }
    let modified = meta.modified().ok();
    let file_len = meta.len();

    if modified.is_some() {
        let guard = frontmatter_cache()
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        if let Some(cached) = guard.get(validated_skill_md) {
            if cached.modified == modified && cached.file_len == file_len {
                return cached.meta.clone();
            }
        }
    }

    let Ok(file) = File::open(validated_skill_md) else {
        return SkillMeta::default();
    };
    let mut buf = Vec::new();
    if file.take(MAX_SKILL_MD_BYTES).read_to_end(&mut buf).is_err() {
        return SkillMeta::default();
    }
    let content = String::from_utf8_lossy(&buf);
    let parsed = skill_metadata::parse_frontmatter(&content);

    if modified.is_some() {
        let mut guard = frontmatter_cache()
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        if guard.len() >= FRONTMATTER_CACHE_MAX_ENTRIES && !guard.contains_key(validated_skill_md) {
            guard.clear();
        }
        guard.insert(
            validated_skill_md.to_path_buf(),
            CachedSkillFrontmatter {
                modified,
                file_len,
                meta: parsed.clone(),
            },
        );
    }

    parsed
}

// ── Public Entry Points ──

/// Evaluate the effective skill load and context budget for a single surface.
pub fn evaluate_surface(
    store: &SkillStore,
    surface_id: &str,
    opts: &EffectiveLoadOptions,
) -> Result<EffectiveLoadReportDto, AppError> {
    let surface = agent_surfaces::get_agent_surface(store, surface_id)
        .map_err(|err| AppError::internal(format!("{err:#}")))?
        .ok_or_else(|| AppError::not_found(format!("Unknown agent surface: {surface_id}")))?;
    let snapshot = EvalStoreSnapshot::load(store, opts.project_id.as_deref())?;
    Ok(evaluate_surface_with_snapshot(
        store, &snapshot, &surface, opts,
    ))
}

/// Evaluate the effective skill load across all visible (non-hidden) surfaces.
pub fn evaluate_all_surfaces(
    store: &SkillStore,
    opts: &EffectiveLoadOptions,
) -> Result<Vec<EffectiveLoadReportDto>, AppError> {
    let snapshot = EvalStoreSnapshot::load(store, opts.project_id.as_deref())?;
    let surfaces = agent_surfaces::list_agent_surfaces(store, false)
        .map_err(|err| AppError::internal(format!("{err:#}")))?;
    Ok(surfaces
        .iter()
        .map(|surface| evaluate_surface_with_snapshot(store, &snapshot, surface, opts))
        .collect())
}

/// Pure in-memory Track 2 simulation seam: preview how adding/removing skill
/// deployments affects token load, shadowing, duplicates, and name collisions
/// on a previously evaluated surface report.
pub fn preview_surface_with_delta(
    base: &EffectiveLoadReportDto,
    delta: &EffectiveLoadSimulationInput,
) -> Result<EffectiveLoadDeltaDto, AppError> {
    let home = effective_home_dir();
    let project_root = infer_project_root_from_roots(&base.roots);

    let mut working: Vec<SimulatedEntry> = base
        .entries
        .iter()
        .filter(|entry| entry.status != EffectiveEntryStatus::BrokenLink)
        .map(|entry| SimulatedEntry {
            origin_key: Some((entry.source_root_rank, entry.path.clone())),
            was_active: entry.status == EffectiveEntryStatus::Active,
            was_shadowed: entry.status == EffectiveEntryStatus::Shadowed,
            was_duplicate: entry.status == EffectiveEntryStatus::DuplicateLoaded,
            had_collision: entry.has_name_collision,
            source_root_rank: entry.source_root_rank,
            is_vendor_tier: entry.is_vendor_tier,
            target_id: entry.target_id.clone(),
            skill_id: entry.skill_id.clone(),
            slug: entry.slug.clone(),
            relative_path: entry.relative_path.clone(),
            frontmatter_name: entry.frontmatter_name.clone(),
            normalized_key: entry.normalized_key.clone(),
            path: entry.path.clone(),
            description_len: entry.description_len,
            disable_model_invocation: entry.disable_model_invocation,
        })
        .collect();

    for removal in &delta.removals {
        let needle = removal.slug_or_skill_id.trim();
        if needle.is_empty() {
            continue;
        }
        let needle_key = skill_identity::normalize_identity_key(needle);
        working.retain(|entry| {
            let target_matches = removal
                .target_id
                .as_deref()
                .is_none_or(|tid| entry.target_id.as_deref() == Some(tid));
            if !target_matches {
                return true;
            }
            let id_matches = entry.skill_id.as_deref() == Some(needle);
            let slug_matches = entry.slug.eq_ignore_ascii_case(needle)
                || entry.relative_path.eq_ignore_ascii_case(needle)
                || entry.normalized_key == needle_key;
            !(id_matches || slug_matches)
        });
    }

    for addition in &delta.additions {
        let slug = addition.slug.trim();
        if slug.is_empty() {
            return Err(AppError::invalid_input(
                "Simulated skill addition must have a non-empty slug",
            ));
        }
        let Some(matched_root) = find_root_for_simulation(&base.roots, addition) else {
            continue;
        };
        let fm_name = addition
            .frontmatter_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(slug)
            .to_string();
        let normalized_key = skill_identity::normalize_identity_key(&fm_name);
        let sim_path = match matched_root.path.as_deref() {
            Some(root_p) if !root_p.trim().is_empty() => PathBuf::from(root_p)
                .join(slug)
                .to_string_lossy()
                .to_string(),
            _ => slug.to_string(),
        };

        // Replace an existing entry occupying the same slot in the same root.
        working.retain(|entry| {
            !(entry.source_root_rank == matched_root.rank
                && (entry.slug.eq_ignore_ascii_case(slug)
                    || (addition.skill_id.is_some() && entry.skill_id == addition.skill_id)))
        });

        working.push(SimulatedEntry {
            origin_key: None,
            was_active: false,
            was_shadowed: false,
            was_duplicate: false,
            had_collision: false,
            source_root_rank: matched_root.rank,
            is_vendor_tier: matched_root.is_vendor_tier,
            target_id: matched_root
                .target_id
                .clone()
                .or_else(|| addition.target_id.clone()),
            skill_id: addition.skill_id.clone(),
            slug: slug.to_string(),
            relative_path: slug.to_string(),
            frontmatter_name: fm_name,
            normalized_key,
            path: sim_path,
            description_len: addition.description_len,
            disable_model_invocation: addition.disable_model_invocation,
        });
    }

    working.sort_by(|a, b| {
        a.source_root_rank
            .cmp(&b.source_root_rank)
            .then_with(|| a.is_vendor_tier.cmp(&b.is_vendor_tier))
            .then_with(|| a.slug.cmp(&b.slug))
            .then_with(|| a.path.cmp(&b.path))
    });

    let mut winners: HashMap<String, usize> = HashMap::new();
    let mut statuses: Vec<EffectiveEntryStatus> = Vec::with_capacity(working.len());
    let mut collisions: Vec<bool> = vec![false; working.len()];
    let mut tokens: Vec<u32> = vec![0; working.len()];
    let mut after_tokens: u32 = 0;

    for (idx, entry) in working.iter().enumerate() {
        let dmi_hidden = base.honors_disable_model_invocation && entry.disable_model_invocation;
        let status = match base.collision_policy {
            CollisionPolicy::FirstWinsByName => {
                if let Some(&winner_idx) = winners.get(&entry.normalized_key) {
                    if simulated_entries_conflict(&working[winner_idx], entry) {
                        collisions[idx] = true;
                    }
                    EffectiveEntryStatus::Shadowed
                } else {
                    winners.insert(entry.normalized_key.clone(), idx);
                    if dmi_hidden {
                        EffectiveEntryStatus::HiddenDmi
                    } else {
                        EffectiveEntryStatus::Active
                    }
                }
            }
            CollisionPolicy::LoadsAllDuplicates => {
                if dmi_hidden {
                    EffectiveEntryStatus::HiddenDmi
                } else if let Some(&first_idx) = winners.get(&entry.normalized_key) {
                    if simulated_entries_conflict(&working[first_idx], entry) {
                        collisions[idx] = true;
                    }
                    EffectiveEntryStatus::DuplicateLoaded
                } else {
                    winners.insert(entry.normalized_key.clone(), idx);
                    EffectiveEntryStatus::Active
                }
            }
            CollisionPolicy::NamespacedVendor => {
                if !entry.is_vendor_tier {
                    if let Some(&winner_idx) = winners.get(&entry.normalized_key) {
                        if simulated_entries_conflict(&working[winner_idx], entry) {
                            collisions[idx] = true;
                        }
                        EffectiveEntryStatus::Shadowed
                    } else {
                        winners.insert(entry.normalized_key.clone(), idx);
                        if dmi_hidden {
                            EffectiveEntryStatus::HiddenDmi
                        } else {
                            EffectiveEntryStatus::Active
                        }
                    }
                } else {
                    if let Some(&user_idx) = winners.get(&entry.normalized_key) {
                        collisions[idx] = true;
                        collisions[user_idx] = true;
                    }
                    if dmi_hidden {
                        EffectiveEntryStatus::HiddenDmi
                    } else {
                        EffectiveEntryStatus::Active
                    }
                }
            }
        };

        let est = if matches!(
            status,
            EffectiveEntryStatus::Active | EffectiveEntryStatus::DuplicateLoaded
        ) {
            estimate_tokens_from_lengths(
                base.prompt_format,
                &entry.frontmatter_name,
                entry.description_len,
                &entry.path,
                home.as_deref(),
                project_root.as_deref(),
            )
        } else {
            0
        };
        after_tokens = after_tokens.saturating_add(est);
        tokens[idx] = est;
        statuses.push(status);
    }

    let mut newly_active = Vec::new();
    let mut newly_shadowed = Vec::new();
    let mut newly_unshadowed = Vec::new();
    let mut new_duplicates = Vec::new();
    let mut new_name_collisions = Vec::new();

    for (idx, entry) in working.iter().enumerate() {
        let change = SimulatedEntryChangeDto {
            frontmatter_name: entry.frontmatter_name.clone(),
            normalized_key: entry.normalized_key.clone(),
            slug: entry.slug.clone(),
            path: entry.path.clone(),
            target_id: entry.target_id.clone(),
            skill_id: entry.skill_id.clone(),
            estimated_tokens: tokens[idx],
        };
        let is_active = statuses[idx] == EffectiveEntryStatus::Active;
        let is_shadowed = statuses[idx] == EffectiveEntryStatus::Shadowed;
        let is_duplicate = statuses[idx] == EffectiveEntryStatus::DuplicateLoaded;

        if is_active && !entry.was_active {
            newly_active.push(change.clone());
        }
        if is_active && entry.was_shadowed && entry.origin_key.is_some() {
            newly_unshadowed.push(change.clone());
        }
        if is_shadowed && !entry.was_shadowed {
            newly_shadowed.push(change.clone());
        }
        if is_duplicate && !entry.was_duplicate {
            new_duplicates.push(change.clone());
        }
        if collisions[idx] && !entry.had_collision {
            new_name_collisions.push(change);
        }
    }

    let before_tokens = base.budget.total_tokens;
    Ok(EffectiveLoadDeltaDto {
        surface_id: base.surface_id.clone(),
        before_tokens,
        after_tokens,
        token_delta: i64::from(after_tokens) - i64::from(before_tokens),
        newly_active,
        newly_shadowed,
        newly_unshadowed,
        new_duplicates,
        new_name_collisions,
    })
}

struct SimulatedEntry {
    origin_key: Option<(usize, String)>,
    was_active: bool,
    was_shadowed: bool,
    was_duplicate: bool,
    had_collision: bool,
    source_root_rank: usize,
    is_vendor_tier: bool,
    target_id: Option<String>,
    skill_id: Option<String>,
    slug: String,
    relative_path: String,
    frontmatter_name: String,
    normalized_key: String,
    path: String,
    description_len: usize,
    disable_model_invocation: bool,
}

fn infer_project_root_from_roots(roots: &[EvaluatedSurfaceRootDto]) -> Option<PathBuf> {
    for root in roots {
        if let SurfaceRootKind::ProjectRelative { relative_dir, .. } = &root.kind {
            let Some(full_path) = root.path.as_deref() else {
                continue;
            };
            let rel_segments = target_registry::normalize_relative_path(relative_dir)
                .split('/')
                .filter(|seg| !seg.is_empty())
                .count();
            let mut cur = PathBuf::from(full_path);
            let mut ok = true;
            for _ in 0..rel_segments {
                if !cur.pop() {
                    ok = false;
                    break;
                }
            }
            if ok && !cur.as_os_str().is_empty() {
                return Some(cur);
            }
        }
    }
    None
}

fn find_root_for_simulation<'a>(
    roots: &'a [EvaluatedSurfaceRootDto],
    addition: &SimulatedSkillAddition,
) -> Option<&'a EvaluatedSurfaceRootDto> {
    if let Some(tid) = addition.target_id.as_deref() {
        if let Some(found) = roots.iter().find(|r| r.target_id.as_deref() == Some(tid)) {
            return Some(found);
        }
    }
    if let Some(root_path) = addition.root_path.as_deref() {
        if let Some(found) = roots.iter().find(|r| {
            r.path
                .as_deref()
                .is_some_and(|p| target_registry::same_platform_path(p, root_path))
        }) {
            return Some(found);
        }
    }
    None
}

fn simulated_entries_conflict(a: &SimulatedEntry, b: &SimulatedEntry) -> bool {
    match (&a.skill_id, &b.skill_id) {
        (Some(sa), Some(sb)) => sa != sb,
        (None, None) => a.path != b.path,
        _ => true,
    }
}

// ── Read-Only Store Snapshot ──

struct EvalStoreSnapshot {
    project: Option<ProjectRecord>,
    all_targets: Vec<DeploymentTargetRecord>,
    target_effective_dirs: HashMap<String, String>,
    skills_by_id: HashMap<String, SkillRecord>,
    deployments_by_target: HashMap<String, Vec<DeploymentRecord>>,
    entries_by_target: HashMap<String, Vec<TargetEntryRecord>>,
    effective_home: Option<PathBuf>,
    central_skills_dir: PathBuf,
}

impl EvalStoreSnapshot {
    fn load(store: &SkillStore, project_id: Option<&str>) -> Result<Self, AppError> {
        let project = match project_id.map(str::trim).filter(|id| !id.is_empty()) {
            Some(pid) => Some(
                store
                    .get_project_by_id(pid)
                    .map_err(AppError::db)?
                    .ok_or_else(|| AppError::not_found(format!("Project not found: {pid}")))?,
            ),
            None => None,
        };

        let all_targets = store.list_deployment_targets().map_err(AppError::db)?;
        let mut target_effective_dirs = HashMap::with_capacity(all_targets.len());
        let mut deployments_by_target: HashMap<String, Vec<DeploymentRecord>> =
            HashMap::with_capacity(all_targets.len());

        for target in &all_targets {
            let eff_dir = skill_identity::effective_target_skills_dir(store, target);
            target_effective_dirs.insert(target.id.clone(), eff_dir);
            let deps = store
                .list_deployments_for_target(&target.id)
                .map_err(AppError::db)?;
            deployments_by_target.insert(target.id.clone(), deps);
        }

        let skills_by_id: HashMap<String, SkillRecord> = store
            .get_all_skills()
            .map_err(AppError::db)?
            .into_iter()
            .map(|skill| (skill.id.clone(), skill))
            .collect();

        let mut entries_by_target: HashMap<String, Vec<TargetEntryRecord>> = HashMap::new();
        for entry in store.list_target_entries(None).map_err(AppError::db)? {
            entries_by_target
                .entry(entry.target_id.clone())
                .or_default()
                .push(entry);
        }

        Ok(Self {
            project,
            all_targets,
            target_effective_dirs,
            skills_by_id,
            deployments_by_target,
            entries_by_target,
            effective_home: effective_home_dir(),
            central_skills_dir: central_repo::skills_dir(),
        })
    }

    fn project_root(&self) -> Option<&Path> {
        self.project.as_ref().map(|p| Path::new(p.path.as_str()))
    }
}

// ── Core Surface Evaluation ──

struct RawDiscoveredEntry {
    frontmatter_name: String,
    normalized_key: String,
    slug: String,
    relative_path: String,
    source_root_rank: usize,
    source_root_label: String,
    source_root_kind: SurfaceRootKind,
    target_id: Option<String>,
    deployment_id: Option<String>,
    skill_id: Option<String>,
    target_entry_id: Option<String>,
    path: String,
    resolved_target_dir: Option<PathBuf>,
    link_target: Option<String>,
    ownership_class: Option<OwnershipClass>,
    owner_hint: Option<String>,
    description_len: usize,
    disable_model_invocation: bool,
    is_vendor_tier: bool,
    is_foreign_replaced: bool,
    is_broken: bool,
    extra_remediations: Vec<EffectiveLoadActionHint>,
}

struct WinnerRecord {
    entry_index: usize,
    path: String,
    skill_id: Option<String>,
    resolved_target_dir: Option<PathBuf>,
}

fn evaluate_surface_with_snapshot(
    store: &SkillStore,
    snapshot: &EvalStoreSnapshot,
    surface: &AgentSurfaceSpec,
    opts: &EffectiveLoadOptions,
) -> EffectiveLoadReportDto {
    let mut roots_summary: Vec<EvaluatedSurfaceRootDto> = Vec::new();
    let mut incomplete_roots: Vec<RootSkipReasonDto> = Vec::new();
    let mut raw_entries: Vec<RawDiscoveredEntry> = Vec::new();

    let project_root = snapshot.project_root();
    let mut next_rank: usize = 0;

    for read_root in &surface.read_roots {
        if matches!(read_root.root, SurfaceRootKind::ProjectRelative { .. })
            && project_root.is_none()
        {
            continue;
        }
        if read_root.is_vendor_tier && !opts.include_vendor_tiers {
            continue;
        }

        let rank = next_rank;
        next_rank += 1;

        let resolved_root_path = resolve_effective_root_path(store, snapshot, read_root);
        let root_path_display = resolved_root_path
            .as_ref()
            .map(|p| p.to_string_lossy().to_string());

        let mut root_dto = EvaluatedSurfaceRootDto {
            rank,
            label: read_root.label.clone(),
            kind: read_root.root.clone(),
            path: root_path_display,
            target_id: read_root.target_id.clone(),
            is_vendor_tier: read_root.is_vendor_tier,
            available: false,
            skip_reason: None,
            total_entries: 0,
            active_count: 0,
            shadowed_count: 0,
            duplicate_count: 0,
            hidden_dmi_count: 0,
            broken_count: 0,
            estimated_tokens: 0,
        };

        if read_root.is_vendor_tier {
            evaluate_vendor_root(
                snapshot,
                read_root,
                rank,
                &mut root_dto,
                &mut incomplete_roots,
                &mut raw_entries,
            );
        } else if let Some(ref root_path) = resolved_root_path {
            evaluate_user_root(
                snapshot,
                surface,
                read_root,
                rank,
                root_path,
                opts.include_vendor_tiers,
                &mut root_dto,
                &mut incomplete_roots,
                &mut raw_entries,
            );
        }

        roots_summary.push(root_dto);
    }

    // Deduplicate identical physical directory entries when two user roots alias
    // the exact same directory on disk (without collapsing distinct symlinks in
    // separate roots that happen to point at the same central library skill).
    let mut deduped_entries: Vec<RawDiscoveredEntry> = Vec::with_capacity(raw_entries.len());
    let mut seen_physical = PhysicalEntryTracker::new();
    let mut parent_memo: HashMap<PathBuf, String> = HashMap::new();

    for entry in raw_entries {
        if !entry.is_vendor_tier && !entry.is_broken {
            let entry_path = Path::new(&entry.path);
            if !seen_physical.insert(entry_path, &mut parent_memo) {
                continue;
            }
        }
        deduped_entries.push(entry);
    }

    // Apply surface collision policy, DMI filtering, token budgeting, and remediations.
    let mut entries: Vec<EffectiveSkillEntryDto> = Vec::with_capacity(deduped_entries.len());
    let mut counts = EffectiveLoadCountsDto::default();
    let mut user_roots_tokens: u32 = 0;
    let mut vendor_tiers_tokens: u32 = 0;
    let mut winners: HashMap<String, WinnerRecord> = HashMap::new();

    for mut raw in deduped_entries {
        if raw.is_vendor_tier {
            counts.vendor_tier_entries += 1;
        }
        if raw.is_foreign_replaced {
            counts.foreign_replaced += 1;
        }

        let mut remediations = std::mem::take(&mut raw.extra_remediations);
        let status;
        let mut shadowed_by_path = None;
        let mut has_name_collision = false;

        if raw.is_broken {
            status = EffectiveEntryStatus::BrokenLink;
            counts.broken_links += 1;
        } else {
            let dmi_hidden =
                surface.honors_disable_model_invocation && raw.disable_model_invocation;

            match surface.collision_policy {
                CollisionPolicy::FirstWinsByName => {
                    if let Some(winner) = winners.get(&raw.normalized_key) {
                        status = EffectiveEntryStatus::Shadowed;
                        shadowed_by_path = Some(winner.path.clone());
                        counts.shadowed += 1;
                        if entries_are_distinct_skills(winner, &raw) {
                            has_name_collision = true;
                            counts.name_collisions += 1;
                        }
                        push_shadow_remediations(&mut remediations, &winner.path, &raw);
                    } else {
                        let entry_idx = entries.len();
                        winners.insert(
                            raw.normalized_key.clone(),
                            WinnerRecord {
                                entry_index: entry_idx,
                                path: raw.path.clone(),
                                skill_id: raw.skill_id.clone(),
                                resolved_target_dir: raw.resolved_target_dir.clone(),
                            },
                        );
                        if dmi_hidden {
                            status = EffectiveEntryStatus::HiddenDmi;
                            counts.hidden_dmi += 1;
                        } else {
                            status = EffectiveEntryStatus::Active;
                            counts.active_visible += 1;
                        }
                    }
                }
                CollisionPolicy::LoadsAllDuplicates => {
                    if dmi_hidden {
                        status = EffectiveEntryStatus::HiddenDmi;
                        counts.hidden_dmi += 1;
                    } else if let Some(first) = winners.get(&raw.normalized_key) {
                        status = EffectiveEntryStatus::DuplicateLoaded;
                        shadowed_by_path = Some(first.path.clone());
                        counts.duplicate_loaded += 1;
                        if entries_are_distinct_skills(first, &raw) {
                            has_name_collision = true;
                            counts.name_collisions += 1;
                        }
                        push_shadow_remediations(&mut remediations, &first.path, &raw);
                    } else {
                        let entry_idx = entries.len();
                        winners.insert(
                            raw.normalized_key.clone(),
                            WinnerRecord {
                                entry_index: entry_idx,
                                path: raw.path.clone(),
                                skill_id: raw.skill_id.clone(),
                                resolved_target_dir: raw.resolved_target_dir.clone(),
                            },
                        );
                        status = EffectiveEntryStatus::Active;
                        counts.active_visible += 1;
                    }
                }
                CollisionPolicy::NamespacedVendor => {
                    if !raw.is_vendor_tier {
                        if let Some(winner) = winners.get(&raw.normalized_key) {
                            status = EffectiveEntryStatus::Shadowed;
                            shadowed_by_path = Some(winner.path.clone());
                            counts.shadowed += 1;
                            if entries_are_distinct_skills(winner, &raw) {
                                has_name_collision = true;
                                counts.name_collisions += 1;
                            }
                            push_shadow_remediations(&mut remediations, &winner.path, &raw);
                        } else {
                            let entry_idx = entries.len();
                            winners.insert(
                                raw.normalized_key.clone(),
                                WinnerRecord {
                                    entry_index: entry_idx,
                                    path: raw.path.clone(),
                                    skill_id: raw.skill_id.clone(),
                                    resolved_target_dir: raw.resolved_target_dir.clone(),
                                },
                            );
                            if dmi_hidden {
                                status = EffectiveEntryStatus::HiddenDmi;
                                counts.hidden_dmi += 1;
                            } else {
                                status = EffectiveEntryStatus::Active;
                                counts.active_visible += 1;
                            }
                        }
                    } else {
                        if dmi_hidden {
                            status = EffectiveEntryStatus::HiddenDmi;
                            counts.hidden_dmi += 1;
                        } else {
                            status = EffectiveEntryStatus::Active;
                            counts.active_visible += 1;
                        }
                        if let Some(user_winner) = winners.get(&raw.normalized_key) {
                            has_name_collision = true;
                            counts.name_collisions += 1;
                            entries[user_winner.entry_index].has_name_collision = true;
                            push_unique_remediation(
                                &mut remediations,
                                EffectiveLoadActionHint::InspectShadowDiff {
                                    winner_path: user_winner.path.clone(),
                                    shadowed_path: raw.path.clone(),
                                },
                            );
                        }
                    }
                }
            }
        }

        if let Some(ref skill_id) = raw.skill_id {
            push_unique_remediation(
                &mut remediations,
                EffectiveLoadActionHint::OpenSkillDetail {
                    skill_id: skill_id.clone(),
                },
            );
        }

        let estimated_tokens = if matches!(
            status,
            EffectiveEntryStatus::Active | EffectiveEntryStatus::DuplicateLoaded
        ) {
            estimate_tokens_from_lengths(
                surface.prompt_format,
                &raw.frontmatter_name,
                raw.description_len,
                &raw.path,
                snapshot.effective_home.as_deref(),
                project_root,
            )
        } else {
            0
        };

        if raw.is_vendor_tier {
            vendor_tiers_tokens = vendor_tiers_tokens.saturating_add(estimated_tokens);
        } else {
            user_roots_tokens = user_roots_tokens.saturating_add(estimated_tokens);
        }

        if let Some(root_summary) = roots_summary.get_mut(raw.source_root_rank) {
            root_summary.total_entries += 1;
            root_summary.estimated_tokens =
                root_summary.estimated_tokens.saturating_add(estimated_tokens);
            match status {
                EffectiveEntryStatus::Active => root_summary.active_count += 1,
                EffectiveEntryStatus::Shadowed => root_summary.shadowed_count += 1,
                EffectiveEntryStatus::DuplicateLoaded => root_summary.duplicate_count += 1,
                EffectiveEntryStatus::HiddenDmi => root_summary.hidden_dmi_count += 1,
                EffectiveEntryStatus::BrokenLink => root_summary.broken_count += 1,
                EffectiveEntryStatus::ForeignReplaced => {}
            }
        }

        entries.push(EffectiveSkillEntryDto {
            frontmatter_name: raw.frontmatter_name,
            normalized_key: raw.normalized_key,
            slug: raw.slug,
            relative_path: raw.relative_path,
            source_root_rank: raw.source_root_rank,
            source_root_label: raw.source_root_label,
            source_root_kind: raw.source_root_kind,
            target_id: raw.target_id,
            deployment_id: raw.deployment_id,
            skill_id: raw.skill_id,
            target_entry_id: raw.target_entry_id,
            path: raw.path,
            link_target: raw.link_target,
            status,
            shadowed_by_path,
            ownership_class: raw.ownership_class,
            owner_hint: raw.owner_hint,
            description_len: raw.description_len,
            disable_model_invocation: raw.disable_model_invocation,
            estimated_tokens,
            is_vendor_tier: raw.is_vendor_tier,
            is_foreign_replaced: raw.is_foreign_replaced,
            has_name_collision,
            remediations,
        });
    }

    let total_tokens = user_roots_tokens.saturating_add(vendor_tiers_tokens);
    let ceiling_tokens = surface.token_budget.as_ref().map(|b| b.ceiling_tokens);
    let utilization_pct = ceiling_tokens
        .filter(|&ceiling| ceiling > 0)
        .map(|ceiling| ((f64::from(total_tokens) / f64::from(ceiling)) * 1000.0).round() / 10.0);
    let note = surface
        .token_budget
        .as_ref()
        .map(|b| b.shared_budget_note.clone())
        .unwrap_or_else(|| match surface.prompt_format {
            PromptListingFormat::CompactNamePath => {
                "Estimated from compact name + path prompt listing (~chars / 4); no hard ceiling configured"
                    .to_string()
            }
            PromptListingFormat::NameDescPath => {
                "Estimated from name + description + path prompt listing (~chars / 4); no hard ceiling configured"
                    .to_string()
            }
        });

    let mut top_remediations = Vec::new();
    for entry in &entries {
        for hint in &entry.remediations {
            if !matches!(hint, EffectiveLoadActionHint::OpenSkillDetail { .. }) {
                push_unique_remediation(&mut top_remediations, hint.clone());
            }
        }
    }

    EffectiveLoadReportDto {
        surface_id: surface.surface_id.clone(),
        display_name: surface.display_name.clone(),
        primary_agent_key: surface.primary_agent_key.clone(),
        collision_policy: surface.collision_policy,
        prompt_format: surface.prompt_format,
        honors_disable_model_invocation: surface.honors_disable_model_invocation,
        include_vendor_tiers: opts.include_vendor_tiers,
        project_id: snapshot.project.as_ref().map(|p| p.id.clone()),
        project_name: snapshot.project.as_ref().map(|p| p.name.clone()),
        evaluated_at: chrono::Utc::now().timestamp_millis(),
        roots: roots_summary,
        incomplete_roots,
        budget: EffectiveLoadBudgetDto {
            ceiling_tokens,
            user_roots_tokens,
            vendor_tiers_tokens,
            total_tokens,
            utilization_pct,
            format: surface.prompt_format,
            is_estimate: true,
            note,
        },
        counts,
        entries,
        remediations: top_remediations,
    }
}

fn push_unique_remediation(list: &mut Vec<EffectiveLoadActionHint>, hint: EffectiveLoadActionHint) {
    if !list.contains(&hint) {
        list.push(hint);
    }
}

fn push_shadow_remediations(
    remediations: &mut Vec<EffectiveLoadActionHint>,
    winner_path: &str,
    raw: &RawDiscoveredEntry,
) {
    if let (Some(ref skill_id), Some(ref target_id)) = (&raw.skill_id, &raw.target_id) {
        push_unique_remediation(
            remediations,
            EffectiveLoadActionHint::UndeployFromTarget {
                skill_id: skill_id.clone(),
                target_id: target_id.clone(),
                target_label: raw.source_root_label.clone(),
            },
        );
    }
    push_unique_remediation(
        remediations,
        EffectiveLoadActionHint::InspectShadowDiff {
            winner_path: winner_path.to_string(),
            shadowed_path: raw.path.clone(),
        },
    );
}

fn entries_are_distinct_skills(winner: &WinnerRecord, candidate: &RawDiscoveredEntry) -> bool {
    if let (Some(wa), Some(wb)) = (&winner.skill_id, &candidate.skill_id) {
        return wa != wb;
    }
    if winner.skill_id.is_some() != candidate.skill_id.is_some() {
        return true;
    }
    match (&winner.resolved_target_dir, &candidate.resolved_target_dir) {
        (Some(da), Some(db)) => !skill_identity::same_physical_dir_root_non_waking(da, db),
        _ => true,
    }
}

/// Surface-format-aware token estimation:
/// - `NameDescPath`: `((name_chars + desc_chars + path_chars + 28 + 3) / 4) as u32`
/// - `CompactNamePath`: `((name_chars + compact_path_chars + 16 + 3) / 4) as u32`
pub fn estimate_tokens_from_lengths(
    format: PromptListingFormat,
    name: &str,
    description_chars: usize,
    path: &str,
    home: Option<&Path>,
    project_root: Option<&Path>,
) -> u32 {
    let name_chars = name.trim().chars().count();
    match format {
        PromptListingFormat::NameDescPath => {
            let path_chars = path.trim().chars().count();
            ((name_chars + description_chars + path_chars + 28 + 3) / 4) as u32
        }
        PromptListingFormat::CompactNamePath => {
            let compact = compact_display_path(path, home, project_root);
            let compact_chars = compact.chars().count();
            ((name_chars + compact_chars + 16 + 3) / 4) as u32
        }
    }
}

fn compact_display_path(path: &str, home: Option<&Path>, project_root: Option<&Path>) -> String {
    let trimmed = path.trim();
    if let Some(proj) = project_root {
        let proj_str = proj.to_string_lossy();
        if let Some(rel) = target_registry::strip_lexical_prefix(trimmed, &proj_str) {
            return target_registry::normalize_relative_path(&rel);
        }
    }
    if let Some(h) = home {
        let home_str = h.to_string_lossy();
        if let Some(rel) = target_registry::strip_lexical_prefix(trimmed, &home_str) {
            let norm = target_registry::normalize_relative_path(&rel);
            return format!("~/{norm}");
        }
    }
    trimmed.to_string()
}

// ── Root Resolution & Non-Waking Helpers ──

fn resolve_effective_root_path(
    store: &SkillStore,
    snapshot: &EvalStoreSnapshot,
    read_root: &SurfaceReadRoot,
) -> Option<PathBuf> {
    if let Some(ref tid) = read_root.target_id {
        if let Some(eff_dir) = snapshot.target_effective_dirs.get(tid) {
            let trimmed = eff_dir.trim();
            if !trimmed.is_empty() && !trimmed.starts_with("global://") {
                return Some(PathBuf::from(trimmed));
            }
        }
    }
    if let Some(ref resolved) = read_root.resolved_path {
        let trimmed = resolved.trim();
        if !trimmed.is_empty() && !trimmed.starts_with("global://") {
            return Some(PathBuf::from(trimmed));
        }
    }
    agent_surfaces::resolve_surface_root_path(store, &read_root.root, snapshot.project_root())
}

fn skip_reason_from_offline(root_label: &str, path: Option<&Path>, reason: &str) -> RootSkipReasonDto {
    let is_wsl = path.is_some_and(|p| hermes_profiles::is_stopped_wsl_path(&p.to_string_lossy()).is_some())
        || reason.to_ascii_lowercase().contains("wsl");
    RootSkipReasonDto {
        root_label: root_label.to_string(),
        path: path.map(|p| p.to_string_lossy().to_string()),
        kind: if is_wsl {
            "wsl_stopped".to_string()
        } else {
            "unavailable".to_string()
        },
        message: reason.to_string(),
    }
}

enum SafeDirValidation {
    Ready(PathBuf),
    Absent,
    Skipped(RootSkipReasonDto),
}

fn validate_dir_root_non_waking(path: &Path, root_label: &str) -> SafeDirValidation {
    match skill_identity::resolve_path_non_waking(path, true, true) {
        NonWakingPathStatus::Resolved {
            resolved_path,
            is_dir: true,
            ..
        } => SafeDirValidation::Ready(resolved_path),
        NonWakingPathStatus::Resolved { is_dir: false, .. } => {
            SafeDirValidation::Skipped(RootSkipReasonDto {
                root_label: root_label.to_string(),
                path: Some(path.to_string_lossy().to_string()),
                kind: "root_not_a_directory".to_string(),
                message: format!("Read root is not a directory: {}", path.display()),
            })
        }
        NonWakingPathStatus::MissingTail { .. } => SafeDirValidation::Absent,
        NonWakingPathStatus::UnavailableOffline { reason } => {
            SafeDirValidation::Skipped(skip_reason_from_offline(root_label, Some(path), &reason))
        }
        NonWakingPathStatus::HopLimitOrLoop { .. } => {
            SafeDirValidation::Skipped(RootSkipReasonDto {
                root_label: root_label.to_string(),
                path: Some(path.to_string_lossy().to_string()),
                kind: "hop_limit_or_loop".to_string(),
                message: format!(
                    "Symlink/junction chain exceeded hop limit or looped at {}",
                    path.display()
                ),
            })
        }
        NonWakingPathStatus::Broken { .. } => SafeDirValidation::Skipped(RootSkipReasonDto {
            root_label: root_label.to_string(),
            path: Some(path.to_string_lossy().to_string()),
            kind: "root_broken".to_string(),
            message: format!("Read root is broken or dangling: {}", path.display()),
        }),
        NonWakingPathStatus::IoError(msg) => SafeDirValidation::Skipped(RootSkipReasonDto {
            root_label: root_label.to_string(),
            path: Some(path.to_string_lossy().to_string()),
            kind: "io_error".to_string(),
            message: msg,
        }),
    }
}

enum SafeFileRead {
    Content(String),
    NotFound,
    Skipped(RootSkipReasonDto),
}

fn read_text_file_non_waking(path: &Path, root_label: &str, max_bytes: u64) -> SafeFileRead {
    match skill_identity::resolve_path_non_waking(path, true, false) {
        NonWakingPathStatus::Resolved {
            resolved_path,
            is_dir: false,
            ..
        } => {
            let Ok(file) = File::open(&resolved_path) else {
                return SafeFileRead::NotFound;
            };
            let mut buf = Vec::new();
            if let Err(err) = file.take(max_bytes.saturating_add(1)).read_to_end(&mut buf) {
                return SafeFileRead::Skipped(RootSkipReasonDto {
                    root_label: root_label.to_string(),
                    path: Some(path.to_string_lossy().to_string()),
                    kind: "io_error".to_string(),
                    message: format!("Failed to read {}: {err}", path.display()),
                });
            }
            if (buf.len() as u64) > max_bytes {
                return SafeFileRead::Skipped(RootSkipReasonDto {
                    root_label: root_label.to_string(),
                    path: Some(path.to_string_lossy().to_string()),
                    kind: "config_parse_error".to_string(),
                    message: format!("Config file exceeds {max_bytes}-byte limit: {}", path.display()),
                });
            }
            SafeFileRead::Content(String::from_utf8_lossy(&buf).into_owned())
        }
        NonWakingPathStatus::UnavailableOffline { reason } => {
            SafeFileRead::Skipped(skip_reason_from_offline(root_label, Some(path), &reason))
        }
        NonWakingPathStatus::HopLimitOrLoop { .. } => SafeFileRead::Skipped(RootSkipReasonDto {
            root_label: root_label.to_string(),
            path: Some(path.to_string_lossy().to_string()),
            kind: "hop_limit_or_loop".to_string(),
            message: format!("Symlink chain exceeded hop limit at {}", path.display()),
        }),
        NonWakingPathStatus::IoError(msg) => SafeFileRead::Skipped(RootSkipReasonDto {
            root_label: root_label.to_string(),
            path: Some(path.to_string_lossy().to_string()),
            kind: "io_error".to_string(),
            message: msg,
        }),
        _ => SafeFileRead::NotFound,
    }
}

// ── User / Managed Root Evaluation ──

#[allow(clippy::too_many_arguments)]
fn evaluate_user_root(
    snapshot: &EvalStoreSnapshot,
    surface: &AgentSurfaceSpec,
    read_root: &SurfaceReadRoot,
    rank: usize,
    root_path: &Path,
    include_vendor_tiers: bool,
    root_dto: &mut EvaluatedSurfaceRootDto,
    incomplete_roots: &mut Vec<RootSkipReasonDto>,
    out_entries: &mut Vec<RawDiscoveredEntry>,
) {
    let validated_root = match validate_dir_root_non_waking(root_path, &read_root.label) {
        SafeDirValidation::Ready(dir) => dir,
        SafeDirValidation::Absent => return,
        SafeDirValidation::Skipped(reason) => {
            root_dto.skip_reason = Some(reason.clone());
            incomplete_roots.push(reason);
            return;
        }
    };
    root_dto.available = true;

    // Match registered deployment targets whose effective directory aliases this root.
    let matched_targets = find_matching_targets(snapshot, read_root, &validated_root);
    let primary_target_id = resolve_primary_target_id(snapshot, read_root, &matched_targets);
    if root_dto.target_id.is_none() {
        root_dto.target_id = primary_target_id.clone();
    }

    let mut root_deployments: Vec<(&DeploymentRecord, PathBuf)> = Vec::new();
    let mut root_target_entries: Vec<&TargetEntryRecord> = Vec::new();
    let mut is_hermes_root = surface.primary_agent_key == "hermes";

    for target in &matched_targets {
        if target.agent_key == "hermes" {
            is_hermes_root = true;
        }
        let target_dir = snapshot
            .target_effective_dirs
            .get(&target.id)
            .map(String::as_str)
            .unwrap_or(&target.skills_dir);
        if let Some(deps) = snapshot.deployments_by_target.get(&target.id) {
            for dep in deps {
                if !dep.enabled {
                    continue;
                }
                let dep_path = effective_deployment_path(dep, target_dir);
                root_deployments.push((dep, dep_path));
            }
        }
        if let Some(entries) = snapshot.entries_by_target.get(&target.id) {
            root_target_entries.extend(entries.iter());
        }
    }

    // Load Hermes `.bundled_manifest` & `.hub/lock.json` only after validating them non-waking.
    let bundled_manifest = if is_hermes_root {
        load_hermes_manifest_non_waking(&validated_root)
    } else {
        None
    };
    let hub_lock = if is_hermes_root {
        load_hermes_hub_lock_non_waking(&validated_root)
    } else {
        None
    };

    let recursive = read_root.root.is_recursive()
        || matched_targets.iter().any(|target| target.recursive_scan);
    let case_insensitive =
        target_registry::dir_uses_case_insensitive_fs(&validated_root.to_string_lossy());

    let mut discovered_disk: Vec<DiskSkillCandidate> = Vec::new();
    let mut visited_dirs: HashSet<PathBuf> = HashSet::new();
    scan_user_dir_non_waking(
        &validated_root,
        &validated_root,
        recursive,
        0,
        &read_root.label,
        &mut visited_dirs,
        incomplete_roots,
        &mut discovered_disk,
    );

    let mut matched_deployment_ids: HashSet<String> = HashSet::new();

    for candidate in discovered_disk {
        let matched_dep = find_matching_deployment(
            &root_deployments,
            &candidate.entry_path,
            &candidate.relative_path,
            case_insensitive,
            primary_target_id.as_deref(),
        );
        let matched_te = find_matching_target_entry(
            &root_target_entries,
            &candidate.entry_path,
            &candidate.relative_path,
            case_insensitive,
        );
        if let Some((dep, _)) = matched_dep {
            matched_deployment_ids.insert(dep.id.clone());
        }

        if candidate.is_broken {
            let mut extra_remediations = Vec::new();
            let entry_target_id = matched_dep
                .map(|(dep, _)| dep.target_id.clone())
                .or_else(|| matched_te.map(|te| te.target_id.clone()))
                .or_else(|| primary_target_id.clone());

            if let Some(ref tid) = entry_target_id {
                extra_remediations.push(EffectiveLoadActionHint::RemoveBrokenLink {
                    target_id: tid.clone(),
                    entry_id: matched_te.map(|te| te.id.clone()),
                    path: candidate.entry_path.to_string_lossy().to_string(),
                });
            }
            if let Some((dep, _)) = matched_dep {
                extra_remediations.push(EffectiveLoadActionHint::ForgetDeploymentDbOnly {
                    deployment_id: dep.id.clone(),
                    target_id: dep.target_id.clone(),
                });
                extra_remediations.push(EffectiveLoadActionHint::RelinkDeployment {
                    deployment_id: dep.id.clone(),
                    skill_id: dep.skill_id.clone(),
                    target_id: dep.target_id.clone(),
                });
            }

            let slug = skill_identity::folder_slug_from_path(&candidate.relative_path, "");
            let norm_key = skill_identity::normalize_identity_key(&slug);
            out_entries.push(RawDiscoveredEntry {
                frontmatter_name: slug.clone(),
                normalized_key: norm_key,
                slug,
                relative_path: candidate.relative_path,
                source_root_rank: rank,
                source_root_label: read_root.label.clone(),
                source_root_kind: read_root.root.clone(),
                target_id: entry_target_id,
                deployment_id: matched_dep.map(|(dep, _)| dep.id.clone()),
                skill_id: matched_dep.map(|(dep, _)| dep.skill_id.clone()),
                target_entry_id: matched_te.map(|te| te.id.clone()),
                path: candidate.entry_path.to_string_lossy().to_string(),
                resolved_target_dir: None,
                link_target: candidate.link_target,
                ownership_class: Some(OwnershipClass::BrokenLink),
                owner_hint: Some(ownership_classifier::OWNER_HINT_BROKEN_LINK.to_string()),
                description_len: 0,
                disable_model_invocation: false,
                is_vendor_tier: false,
                is_foreign_replaced: false,
                is_broken: true,
                extra_remediations,
            });
            continue;
        }

        let Some(ref skill_md_path) = candidate.skill_md_path else {
            continue;
        };
        let meta = read_frontmatter_cached(skill_md_path);
        let slug = skill_identity::folder_slug_from_path(&candidate.relative_path, "");
        let frontmatter_name = meta
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&slug)
            .to_string();
        let normalized_key = skill_identity::normalize_identity_key(&frontmatter_name);
        let description_len = meta
            .description
            .as_deref()
            .map(|d| d.trim().chars().count())
            .unwrap_or(0);

        let mut entry_target_id = matched_dep
            .map(|(dep, _)| dep.target_id.clone())
            .or_else(|| matched_te.map(|te| te.target_id.clone()))
            .or_else(|| primary_target_id.clone());
        let mut deployment_id = None;
        let mut skill_id = None;
        let mut is_foreign_replaced = false;
        let mut ownership_class = None;
        let mut owner_hint = None;
        let mut is_vendor_tier = false;
        let mut link_target = candidate.link_target.clone();
        let mut extra_remediations = Vec::new();

        if let Some((dep, _)) = matched_dep {
            deployment_id = Some(dep.id.clone());
            skill_id = Some(dep.skill_id.clone());
            entry_target_id = Some(dep.target_id.clone());
            is_foreign_replaced = detect_foreign_replaced(
                snapshot,
                dep,
                candidate.is_link,
                candidate.resolved_dir.as_deref(),
            );
            if is_foreign_replaced {
                extra_remediations.push(EffectiveLoadActionHint::ForgetDeploymentDbOnly {
                    deployment_id: dep.id.clone(),
                    target_id: dep.target_id.clone(),
                });
                extra_remediations.push(EffectiveLoadActionHint::RelinkDeployment {
                    deployment_id: dep.id.clone(),
                    skill_id: dep.skill_id.clone(),
                    target_id: dep.target_id.clone(),
                });
            }
        }

        if matched_dep.is_none() || is_foreign_replaced {
            let mut own_ctx = OwnershipContext::new(&validated_root)
                .with_central_skills_dir(&snapshot.central_skills_dir);
            if let Some(ref home) = snapshot.effective_home {
                own_ctx = own_ctx.with_effective_home(home);
            }
            if let Some(ref manifest) = bundled_manifest {
                own_ctx = own_ctx.with_bundled_manifest(manifest);
            }
            if let Some(ref lock) = hub_lock {
                own_ctx = own_ctx.with_hub_lock(lock);
            }

            if let Ok(decision) = ownership_classifier::classify_unmanaged_entry(
                &own_ctx,
                &UnmanagedEntryInput {
                    entry_path: &candidate.entry_path,
                    relative_path: &candidate.relative_path,
                    frontmatter_name: meta.name.as_deref(),
                },
            ) {
                if link_target.is_none() {
                    link_target = decision.link_target;
                }
                if let Some(classified) = decision.classification {
                    ownership_class = Some(classified.ownership_class);
                    owner_hint = Some(classified.owner_hint);
                    if classified.ownership_class == OwnershipClass::VendorBundled {
                        is_vendor_tier = true;
                    }
                }
            }

            if ownership_class.is_none() {
                if let Some(te) = matched_te {
                    ownership_class = Some(te.ownership_class);
                    owner_hint = te.owner_hint.clone();
                    if te.ownership_class == OwnershipClass::VendorBundled {
                        is_vendor_tier = true;
                    }
                } else if !is_foreign_replaced {
                    ownership_class = Some(OwnershipClass::AgentAuthored);
                }
            }
        }

        if is_vendor_tier && !include_vendor_tiers {
            continue;
        }

        out_entries.push(RawDiscoveredEntry {
            frontmatter_name,
            normalized_key,
            slug,
            relative_path: candidate.relative_path,
            source_root_rank: rank,
            source_root_label: read_root.label.clone(),
            source_root_kind: read_root.root.clone(),
            target_id: entry_target_id,
            deployment_id,
            skill_id,
            target_entry_id: matched_te.map(|te| te.id.clone()),
            path: candidate.entry_path.to_string_lossy().to_string(),
            resolved_target_dir: candidate.resolved_dir,
            link_target,
            ownership_class,
            owner_hint,
            description_len,
            disable_model_invocation: meta.disable_model_invocation,
            is_vendor_tier,
            is_foreign_replaced,
            is_broken: false,
            extra_remediations,
        });
    }

    // Also inspect any tracked deployments not seen in the walk in case a
    // nested broken link exists on disk for that recorded path.
    for (dep, dep_path) in &root_deployments {
        if matched_deployment_ids.contains(&dep.id) {
            continue;
        }
        let NonWakingPathStatus::Resolved {
            resolved_path,
            entry_kind,
            ..
        } = skill_identity::resolve_path_non_waking(dep_path, false, false)
        else {
            continue;
        };
        if !matches!(entry_kind, EntryKind::Symlink | EntryKind::Junction) {
            continue;
        }
        let NonWakingPathStatus::Broken {
            first_leaf_link_target,
        } = skill_identity::resolve_path_non_waking(&resolved_path, true, false)
        else {
            continue;
        };

        let slug = skill_identity::folder_slug_from_path(&dep.relative_path, "");
        let norm_key = skill_identity::normalize_identity_key(&slug);
        let extra_remediations = vec![
            EffectiveLoadActionHint::RemoveBrokenLink {
                target_id: dep.target_id.clone(),
                entry_id: None,
                path: dep_path.to_string_lossy().to_string(),
            },
            EffectiveLoadActionHint::ForgetDeploymentDbOnly {
                deployment_id: dep.id.clone(),
                target_id: dep.target_id.clone(),
            },
            EffectiveLoadActionHint::RelinkDeployment {
                deployment_id: dep.id.clone(),
                skill_id: dep.skill_id.clone(),
                target_id: dep.target_id.clone(),
            },
        ];
        out_entries.push(RawDiscoveredEntry {
            frontmatter_name: slug.clone(),
            normalized_key: norm_key,
            slug,
            relative_path: target_registry::normalize_relative_path(&dep.relative_path),
            source_root_rank: rank,
            source_root_label: read_root.label.clone(),
            source_root_kind: read_root.root.clone(),
            target_id: Some(dep.target_id.clone()),
            deployment_id: Some(dep.id.clone()),
            skill_id: Some(dep.skill_id.clone()),
            target_entry_id: None,
            path: dep_path.to_string_lossy().to_string(),
            resolved_target_dir: None,
            link_target: first_leaf_link_target
                .as_deref()
                .map(clean_link_target_display),
            ownership_class: Some(OwnershipClass::BrokenLink),
            owner_hint: Some(ownership_classifier::OWNER_HINT_BROKEN_LINK.to_string()),
            description_len: 0,
            disable_model_invocation: false,
            is_vendor_tier: false,
            is_foreign_replaced: false,
            is_broken: true,
            extra_remediations,
        });
    }
}

struct DiskSkillCandidate {
    relative_path: String,
    entry_path: PathBuf,
    resolved_dir: Option<PathBuf>,
    skill_md_path: Option<PathBuf>,
    is_link: bool,
    link_target: Option<String>,
    is_broken: bool,
}

#[allow(clippy::too_many_arguments)]
fn scan_user_dir_non_waking(
    root: &Path,
    dir: &Path,
    recursive: bool,
    depth: usize,
    root_label: &str,
    visited_dirs: &mut HashSet<PathBuf>,
    incomplete_roots: &mut Vec<RootSkipReasonDto>,
    out: &mut Vec<DiskSkillCandidate>,
) {
    if depth > MAX_RECURSIVE_SCAN_DEPTH {
        return;
    }
    let Some(canon_dir) = skill_identity::canonicalize_dir_non_waking(dir) else {
        return;
    };
    if !visited_dirs.insert(canon_dir) {
        return;
    }

    let Ok(read_entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut children: Vec<(String, PathBuf)> = read_entries
        .flatten()
        .map(|entry| (entry.file_name().to_string_lossy().to_string(), entry.path()))
        .collect();
    children.sort_by(|a, b| a.0.cmp(&b.0));

    for (name, path) in children {
        if should_skip_dir_name(&name) {
            continue;
        }

        let rel_path = match path.strip_prefix(root) {
            Ok(rel) => target_registry::normalize_relative_path(&rel.to_string_lossy()),
            Err(_) => continue,
        };
        if rel_path.is_empty() {
            continue;
        }

        match skill_identity::resolve_path_non_waking(&path, false, false) {
            NonWakingPathStatus::UnavailableOffline { reason } => {
                incomplete_roots.push(skip_reason_from_offline(root_label, Some(&path), &reason));
            }
            NonWakingPathStatus::HopLimitOrLoop { .. } => {
                incomplete_roots.push(RootSkipReasonDto {
                    root_label: root_label.to_string(),
                    path: Some(path.to_string_lossy().to_string()),
                    kind: "hop_limit_or_loop".to_string(),
                    message: format!(
                        "Symlink/junction chain exceeded hop limit or looped at {}",
                        path.display()
                    ),
                });
            }
            NonWakingPathStatus::IoError(msg) => {
                incomplete_roots.push(RootSkipReasonDto {
                    root_label: root_label.to_string(),
                    path: Some(path.to_string_lossy().to_string()),
                    kind: "io_error".to_string(),
                    message: msg,
                });
            }
            NonWakingPathStatus::Resolved {
                resolved_path,
                entry_kind,
                is_dir,
                ..
            } => {
                let is_link = matches!(entry_kind, EntryKind::Symlink | EntryKind::Junction);
                if is_link {
                    inspect_link_entry_non_waking(
                        root,
                        &path,
                        &resolved_path,
                        &rel_path,
                        recursive,
                        root_label,
                        incomplete_roots,
                        out,
                    );
                } else if is_dir {
                    let has_skill = match find_skill_md_non_waking(&resolved_path, root_label) {
                        SkillMdProbe::Found(skill_md) => {
                            out.push(DiskSkillCandidate {
                                relative_path: rel_path,
                                entry_path: path.clone(),
                                resolved_dir: Some(resolved_path.clone()),
                                skill_md_path: Some(skill_md),
                                is_link: false,
                                link_target: None,
                                is_broken: false,
                            });
                            true
                        }
                        SkillMdProbe::Skipped(reason) => {
                            incomplete_roots.push(reason);
                            false
                        }
                        SkillMdProbe::NotFound => false,
                    };

                    if recursive {
                        if has_skill {
                            // Skill directories can carry nested `subskills/*`
                            // (e.g. `design-taste-frontend/subskills/*` on Codex).
                            let subskills_dir = resolved_path.join("subskills");
                            if let NonWakingPathStatus::Resolved {
                                resolved_path: valid_subskills,
                                entry_kind: EntryKind::Other,
                                is_dir: true,
                                ..
                            } = skill_identity::resolve_path_non_waking(&subskills_dir, false, false)
                            {
                                scan_user_dir_non_waking(
                                    root,
                                    &valid_subskills,
                                    true,
                                    depth + 1,
                                    root_label,
                                    visited_dirs,
                                    incomplete_roots,
                                    out,
                                );
                            }
                        } else {
                            scan_user_dir_non_waking(
                                root,
                                &resolved_path,
                                true,
                                depth + 1,
                                root_label,
                                visited_dirs,
                                incomplete_roots,
                                out,
                            );
                        }
                    }
                }
            }
            NonWakingPathStatus::Broken { .. } | NonWakingPathStatus::MissingTail { .. } => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn inspect_link_entry_non_waking(
    root: &Path,
    entry_path: &Path,
    validated_link_path: &Path,
    rel_path: &str,
    recursive: bool,
    root_label: &str,
    incomplete_roots: &mut Vec<RootSkipReasonDto>,
    out: &mut Vec<DiskSkillCandidate>,
) {
    match skill_identity::resolve_path_non_waking(validated_link_path, true, false) {
        NonWakingPathStatus::UnavailableOffline { reason } => {
            incomplete_roots.push(skip_reason_from_offline(
                root_label,
                Some(entry_path),
                &reason,
            ));
        }
        NonWakingPathStatus::HopLimitOrLoop { .. } => {
            incomplete_roots.push(RootSkipReasonDto {
                root_label: root_label.to_string(),
                path: Some(entry_path.to_string_lossy().to_string()),
                kind: "hop_limit_or_loop".to_string(),
                message: format!(
                    "Symlink/junction chain exceeded hop limit or looped at {}",
                    entry_path.display()
                ),
            });
        }
        NonWakingPathStatus::Broken {
            first_leaf_link_target,
        } => {
            out.push(DiskSkillCandidate {
                relative_path: rel_path.to_string(),
                entry_path: entry_path.to_path_buf(),
                resolved_dir: None,
                skill_md_path: None,
                is_link: true,
                link_target: first_leaf_link_target
                    .as_deref()
                    .map(clean_link_target_display),
                is_broken: true,
            });
        }
        NonWakingPathStatus::MissingTail { .. } => {
            out.push(DiskSkillCandidate {
                relative_path: rel_path.to_string(),
                entry_path: entry_path.to_path_buf(),
                resolved_dir: None,
                skill_md_path: None,
                is_link: true,
                link_target: None,
                is_broken: true,
            });
        }
        NonWakingPathStatus::IoError(msg) => {
            incomplete_roots.push(RootSkipReasonDto {
                root_label: root_label.to_string(),
                path: Some(entry_path.to_string_lossy().to_string()),
                kind: "io_error".to_string(),
                message: msg,
            });
        }
        NonWakingPathStatus::Resolved {
            resolved_path,
            is_dir: true,
            ..
        } => {
            let link_target = Some(clean_link_target_display(&resolved_path));
            // Only treat a validated symlink/junction as a skill if it directly
            // contains `SKILL.md` — never descend into symlinked external
            // container directories.
            match find_skill_md_non_waking(&resolved_path, root_label) {
                SkillMdProbe::Found(skill_md) => {
                    out.push(DiskSkillCandidate {
                        relative_path: rel_path.to_string(),
                        entry_path: entry_path.to_path_buf(),
                        resolved_dir: Some(resolved_path.clone()),
                        skill_md_path: Some(skill_md),
                        is_link: true,
                        link_target: link_target.clone(),
                        is_broken: false,
                    });

                    // For recursive surfaces (e.g. Codex), a linked managed skill
                    // may also bundle real nested `subskills/<child>/SKILL.md`.
                    if recursive {
                        scan_linked_skill_subskills(
                            root,
                            entry_path,
                            &resolved_path,
                            root_label,
                            incomplete_roots,
                            out,
                        );
                    }
                }
                SkillMdProbe::Skipped(reason) => incomplete_roots.push(reason),
                SkillMdProbe::NotFound => {}
            }
        }
        NonWakingPathStatus::Resolved { is_dir: false, .. } => {}
    }
}

fn scan_linked_skill_subskills(
    root: &Path,
    link_entry_path: &Path,
    resolved_skill_dir: &Path,
    root_label: &str,
    incomplete_roots: &mut Vec<RootSkipReasonDto>,
    out: &mut Vec<DiskSkillCandidate>,
) {
    let subskills_real = resolved_skill_dir.join("subskills");
    let NonWakingPathStatus::Resolved {
        resolved_path: valid_subskills,
        entry_kind: EntryKind::Other,
        is_dir: true,
        ..
    } = skill_identity::resolve_path_non_waking(&subskills_real, false, false)
    else {
        return;
    };

    let Ok(entries) = std::fs::read_dir(&valid_subskills) else {
        return;
    };
    let mut children: Vec<(String, PathBuf)> = entries
        .flatten()
        .map(|entry| (entry.file_name().to_string_lossy().to_string(), entry.path()))
        .collect();
    children.sort_by(|a, b| a.0.cmp(&b.0));

    for (name, real_child) in children {
        if should_skip_dir_name(&name) {
            continue;
        }
        let NonWakingPathStatus::Resolved {
            resolved_path: valid_child,
            entry_kind: EntryKind::Other,
            is_dir: true,
            ..
        } = skill_identity::resolve_path_non_waking(&real_child, false, false)
        else {
            continue;
        };

        match find_skill_md_non_waking(&valid_child, root_label) {
            SkillMdProbe::Found(skill_md) => {
                let logical_entry_path = link_entry_path.join("subskills").join(&name);
                let rel_path = match logical_entry_path.strip_prefix(root) {
                    Ok(rel) => target_registry::normalize_relative_path(&rel.to_string_lossy()),
                    Err(_) => continue,
                };
                out.push(DiskSkillCandidate {
                    relative_path: rel_path,
                    entry_path: logical_entry_path,
                    resolved_dir: Some(valid_child),
                    skill_md_path: Some(skill_md),
                    is_link: false,
                    link_target: None,
                    is_broken: false,
                });
            }
            SkillMdProbe::Skipped(reason) => incomplete_roots.push(reason),
            SkillMdProbe::NotFound => {}
        }
    }
}

fn should_skip_dir_name(name: &str) -> bool {
    name.starts_with('.') || NON_DOT_SKIP_DIRS.contains(&name)
}

fn find_matching_targets<'a>(
    snapshot: &'a EvalStoreSnapshot,
    read_root: &SurfaceReadRoot,
    validated_root: &Path,
) -> Vec<&'a DeploymentTargetRecord> {
    snapshot
        .all_targets
        .iter()
        .filter(|target| {
            if read_root.target_id.as_deref() == Some(target.id.as_str()) {
                return true;
            }
            snapshot
                .target_effective_dirs
                .get(&target.id)
                .is_some_and(|eff| {
                    skill_identity::same_physical_dir_root_non_waking(Path::new(eff), validated_root)
                })
        })
        .collect()
}

fn resolve_primary_target_id(
    snapshot: &EvalStoreSnapshot,
    read_root: &SurfaceReadRoot,
    matched_targets: &[&DeploymentTargetRecord],
) -> Option<String> {
    if let Some(ref tid) = read_root.target_id {
        return Some(tid.clone());
    }
    if let Some(ref proj) = snapshot.project {
        if let Some(proj_target) = matched_targets
            .iter()
            .find(|t| t.kind == TargetKind::ProjectDir && t.project_id.as_deref() == Some(&proj.id))
        {
            return Some(proj_target.id.clone());
        }
    }
    matched_targets.first().map(|t| t.id.clone())
}

fn effective_deployment_path(dep: &DeploymentRecord, target_effective_dir: &str) -> PathBuf {
    let trimmed = dep.target_path.trim();
    if trimmed.is_empty() || trimmed.starts_with("global://") {
        let rel = target_registry::normalize_relative_path(&dep.relative_path);
        safety::join_rel_segments(Path::new(target_effective_dir), &rel)
    } else {
        PathBuf::from(trimmed)
    }
}

fn find_matching_deployment<'a>(
    deployments: &'a [(&'a DeploymentRecord, PathBuf)],
    entry_path: &Path,
    relative_path: &str,
    case_insensitive: bool,
    primary_target_id: Option<&str>,
) -> Option<&'a (&'a DeploymentRecord, PathBuf)> {
    let folded_rel = target_registry::fold_relative_path_for_fs(relative_path, case_insensitive);
    let mut best: Option<&'a (&'a DeploymentRecord, PathBuf)> = None;

    for pair in deployments {
        let (dep, dep_path) = pair;
        let path_match = skill_identity::same_physical_entry_non_waking(entry_path, dep_path);
        let rel_match =
            target_registry::fold_relative_path_for_fs(&dep.relative_path, case_insensitive)
                == folded_rel;
        if !(path_match || rel_match) {
            continue;
        }
        if primary_target_id.is_some_and(|pid| dep.target_id == pid) {
            return Some(pair);
        }
        if best.is_none() {
            best = Some(pair);
        }
    }
    best
}

fn find_matching_target_entry<'a>(
    entries: &[&'a TargetEntryRecord],
    entry_path: &Path,
    relative_path: &str,
    case_insensitive: bool,
) -> Option<&'a TargetEntryRecord> {
    let folded_rel = target_registry::fold_relative_path_for_fs(relative_path, case_insensitive);
    entries.iter().copied().find(|te| {
        skill_identity::same_physical_entry_non_waking(entry_path, Path::new(&te.found_path))
            || target_registry::fold_relative_path_for_fs(&te.relative_path, case_insensitive)
                == folded_rel
    })
}

fn detect_foreign_replaced(
    snapshot: &EvalStoreSnapshot,
    dep: &DeploymentRecord,
    on_disk_is_link: bool,
    resolved_dir: Option<&Path>,
) -> bool {
    if dep.status == "foreign_replaced" {
        return true;
    }
    let Some(skill) = snapshot.skills_by_id.get(&dep.skill_id) else {
        return false;
    };
    let central_path = Path::new(&skill.central_path);
    if on_disk_is_link {
        return resolved_dir.is_some_and(|resolved| {
            !skill_identity::same_physical_dir_root_non_waking(resolved, central_path)
        });
    }
    // A deployment recorded as a symlink/junction that is now a real directory on disk.
    matches!(dep.mode.as_str(), "symlink" | "junction")
}

fn load_hermes_manifest_non_waking(validated_root: &Path) -> Option<BundledManifest> {
    let path = validated_root.join(".bundled_manifest");
    match skill_identity::resolve_path_non_waking(&path, false, false) {
        NonWakingPathStatus::Resolved {
            entry_kind: EntryKind::Other,
            is_dir: false,
            ..
        } => Some(BundledManifest::load(validated_root)),
        _ => None,
    }
}

fn load_hermes_hub_lock_non_waking(validated_root: &Path) -> Option<HubLockIndex> {
    let path = validated_root.join(".hub").join("lock.json");
    match skill_identity::resolve_path_non_waking(&path, false, false) {
        NonWakingPathStatus::Resolved {
            entry_kind: EntryKind::Other,
            is_dir: false,
            ..
        } => Some(HubLockIndex::load(validated_root)),
        _ => None,
    }
}

// ── Defensive Vendor-Tier Readers ──

fn evaluate_vendor_root(
    snapshot: &EvalStoreSnapshot,
    read_root: &SurfaceReadRoot,
    rank: usize,
    root_dto: &mut EvaluatedSurfaceRootDto,
    incomplete_roots: &mut Vec<RootSkipReasonDto>,
    out_entries: &mut Vec<RawDiscoveredEntry>,
) {
    let Some(home) = snapshot.effective_home.as_deref() else {
        return;
    };

    match &read_root.root {
        SurfaceRootKind::VendorAntigravityPlugins => {
            evaluate_antigravity_plugins(
                home,
                read_root,
                rank,
                root_dto,
                incomplete_roots,
                out_entries,
            );
        }
        SurfaceRootKind::VendorSystemDir { relative_to_home } => {
            let dir = home.join(relative_to_home);
            evaluate_vendor_skill_tree(
                &dir,
                read_root,
                rank,
                OwnershipClass::VendorBundled,
                ownership_classifier::OWNER_HINT_CODEX_SYSTEM,
                2,
                root_dto,
                incomplete_roots,
                out_entries,
            );
        }
        SurfaceRootKind::VendorCodexPlugins => {
            evaluate_codex_plugins(
                home,
                read_root,
                rank,
                root_dto,
                incomplete_roots,
                out_entries,
            );
        }
        SurfaceRootKind::VendorSyncedDir { relative_to_home } => {
            let dir = home.join(relative_to_home);
            evaluate_vendor_skill_tree(
                &dir,
                read_root,
                rank,
                OwnershipClass::ThirdParty,
                ownership_classifier::OWNER_HINT_CLAUDE_SYNCED,
                2,
                root_dto,
                incomplete_roots,
                out_entries,
            );
        }
        SurfaceRootKind::VendorClaudePlugins => {
            evaluate_claude_plugins(
                home,
                read_root,
                rank,
                root_dto,
                incomplete_roots,
                out_entries,
            );
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn evaluate_vendor_skill_tree(
    root_dir: &Path,
    read_root: &SurfaceReadRoot,
    rank: usize,
    ownership_class: OwnershipClass,
    owner_hint: &str,
    max_depth: usize,
    root_dto: &mut EvaluatedSurfaceRootDto,
    incomplete_roots: &mut Vec<RootSkipReasonDto>,
    out_entries: &mut Vec<RawDiscoveredEntry>,
) {
    let validated_root = match validate_dir_root_non_waking(root_dir, &read_root.label) {
        SafeDirValidation::Ready(dir) => dir,
        SafeDirValidation::Absent => return,
        SafeDirValidation::Skipped(reason) => {
            root_dto.skip_reason = Some(reason.clone());
            incomplete_roots.push(reason);
            return;
        }
    };
    root_dto.available = true;

    let mut visited = HashSet::new();
    scan_vendor_dir_bounded(
        &validated_root,
        &validated_root,
        None,
        0,
        max_depth,
        read_root,
        rank,
        ownership_class,
        owner_hint,
        &mut visited,
        incomplete_roots,
        out_entries,
    );
}

#[allow(clippy::too_many_arguments)]
fn scan_vendor_dir_bounded(
    base_root: &Path,
    dir: &Path,
    fallback_slug: Option<&str>,
    depth: usize,
    max_depth: usize,
    read_root: &SurfaceReadRoot,
    rank: usize,
    ownership_class: OwnershipClass,
    owner_hint: &str,
    visited: &mut HashSet<PathBuf>,
    incomplete_roots: &mut Vec<RootSkipReasonDto>,
    out_entries: &mut Vec<RawDiscoveredEntry>,
) {
    let Some(canon) = skill_identity::canonicalize_dir_non_waking(dir) else {
        return;
    };
    if !visited.insert(canon) {
        return;
    }

    // Handle single-skill directories directly (e.g. `<plugin>/skills/SKILL.md`).
    if depth == 0 {
        match find_skill_md_non_waking(dir, &read_root.label) {
            SkillMdProbe::Found(skill_md) => {
                let slug = fallback_slug
                    .map(str::to_string)
                    .unwrap_or_else(|| skill_identity::folder_slug_from_path(&dir.to_string_lossy(), ""));
                push_vendor_entry(
                    &skill_md,
                    dir,
                    dir,
                    &slug,
                    &slug,
                    read_root,
                    rank,
                    ownership_class,
                    owner_hint,
                    out_entries,
                );
                return;
            }
            SkillMdProbe::Skipped(reason) => {
                incomplete_roots.push(reason);
                return;
            }
            SkillMdProbe::NotFound => {}
        }
    }

    if depth >= max_depth {
        return;
    }

    let Ok(read_entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut children: Vec<(String, PathBuf)> = read_entries
        .flatten()
        .map(|entry| (entry.file_name().to_string_lossy().to_string(), entry.path()))
        .collect();
    children.sort_by(|a, b| a.0.cmp(&b.0));

    for (name, path) in children {
        if should_skip_dir_name(&name) {
            continue;
        }
        match skill_identity::resolve_path_non_waking(&path, false, false) {
            NonWakingPathStatus::UnavailableOffline { reason } => {
                incomplete_roots.push(skip_reason_from_offline(
                    &read_root.label,
                    Some(&path),
                    &reason,
                ));
            }
            NonWakingPathStatus::HopLimitOrLoop { .. } => {
                incomplete_roots.push(RootSkipReasonDto {
                    root_label: read_root.label.clone(),
                    path: Some(path.to_string_lossy().to_string()),
                    kind: "hop_limit_or_loop".to_string(),
                    message: format!("Symlink chain exceeded hop limit at {}", path.display()),
                });
            }
            NonWakingPathStatus::Resolved {
                resolved_path,
                entry_kind,
                is_dir,
                ..
            } => {
                let is_link = matches!(entry_kind, EntryKind::Symlink | EntryKind::Junction);
                if is_link {
                    // Only inspect leaf skill links; never descend into symlinked containers.
                    match skill_identity::resolve_path_non_waking(&resolved_path, true, false) {
                        NonWakingPathStatus::UnavailableOffline { reason } => {
                            incomplete_roots.push(skip_reason_from_offline(
                                &read_root.label,
                                Some(&path),
                                &reason,
                            ));
                        }
                        NonWakingPathStatus::HopLimitOrLoop { .. } => {
                            incomplete_roots.push(RootSkipReasonDto {
                                root_label: read_root.label.clone(),
                                path: Some(path.to_string_lossy().to_string()),
                                kind: "hop_limit_or_loop".to_string(),
                                message: format!(
                                    "Symlink chain exceeded hop limit at {}",
                                    path.display()
                                ),
                            });
                        }
                        NonWakingPathStatus::Resolved {
                            resolved_path: target_dir,
                            is_dir: true,
                            ..
                        } => match find_skill_md_non_waking(&target_dir, &read_root.label) {
                            SkillMdProbe::Found(skill_md) => {
                                let rel = path
                                    .strip_prefix(base_root)
                                    .ok()
                                    .map(|r| {
                                        target_registry::normalize_relative_path(
                                            &r.to_string_lossy(),
                                        )
                                    })
                                    .unwrap_or_else(|| name.clone());
                                push_vendor_entry(
                                    &skill_md,
                                    &path,
                                    &target_dir,
                                    &name,
                                    &rel,
                                    read_root,
                                    rank,
                                    ownership_class,
                                    owner_hint,
                                    out_entries,
                                );
                            }
                            SkillMdProbe::Skipped(reason) => incomplete_roots.push(reason),
                            SkillMdProbe::NotFound => {}
                        },
                        _ => {}
                    }
                } else if is_dir {
                    match find_skill_md_non_waking(&resolved_path, &read_root.label) {
                        SkillMdProbe::Found(skill_md) => {
                            let rel = path
                                .strip_prefix(base_root)
                                .ok()
                                .map(|r| {
                                    target_registry::normalize_relative_path(&r.to_string_lossy())
                                })
                                .unwrap_or_else(|| name.clone());
                            push_vendor_entry(
                                &skill_md,
                                &path,
                                &resolved_path,
                                &name,
                                &rel,
                                read_root,
                                rank,
                                ownership_class,
                                owner_hint,
                                out_entries,
                            );
                        }
                        SkillMdProbe::Skipped(reason) => incomplete_roots.push(reason),
                        SkillMdProbe::NotFound => {
                            scan_vendor_dir_bounded(
                                base_root,
                                &resolved_path,
                                None,
                                depth + 1,
                                max_depth,
                                read_root,
                                rank,
                                ownership_class,
                                owner_hint,
                                visited,
                                incomplete_roots,
                                out_entries,
                            );
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn push_vendor_entry(
    skill_md: &Path,
    entry_path: &Path,
    resolved_dir: &Path,
    slug: &str,
    relative_path: &str,
    read_root: &SurfaceReadRoot,
    rank: usize,
    ownership_class: OwnershipClass,
    owner_hint: &str,
    out_entries: &mut Vec<RawDiscoveredEntry>,
) {
    let meta = read_frontmatter_cached(skill_md);
    let frontmatter_name = meta
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(slug)
        .to_string();
    let normalized_key = skill_identity::normalize_identity_key(&frontmatter_name);
    let description_len = meta
        .description
        .as_deref()
        .map(|d| d.trim().chars().count())
        .unwrap_or(0);

    out_entries.push(RawDiscoveredEntry {
        frontmatter_name,
        normalized_key,
        slug: slug.to_string(),
        relative_path: relative_path.to_string(),
        source_root_rank: rank,
        source_root_label: read_root.label.clone(),
        source_root_kind: read_root.root.clone(),
        target_id: None,
        deployment_id: None,
        skill_id: None,
        target_entry_id: None,
        path: entry_path.to_string_lossy().to_string(),
        resolved_target_dir: Some(resolved_dir.to_path_buf()),
        link_target: None,
        ownership_class: Some(ownership_class),
        owner_hint: Some(owner_hint.to_string()),
        description_len,
        disable_model_invocation: meta.disable_model_invocation,
        is_vendor_tier: true,
        is_foreign_replaced: false,
        is_broken: false,
        extra_remediations: Vec::new(),
    });
}

// ── Antigravity Plugins Reader ──

fn evaluate_antigravity_plugins(
    home: &Path,
    read_root: &SurfaceReadRoot,
    rank: usize,
    root_dto: &mut EvaluatedSurfaceRootDto,
    incomplete_roots: &mut Vec<RootSkipReasonDto>,
    out_entries: &mut Vec<RawDiscoveredEntry>,
) {
    let plugins_dir = home.join(".gemini").join("config").join("plugins");
    let validated_plugins_dir = match validate_dir_root_non_waking(&plugins_dir, &read_root.label) {
        SafeDirValidation::Ready(dir) => dir,
        SafeDirValidation::Absent => return,
        SafeDirValidation::Skipped(reason) => {
            root_dto.skip_reason = Some(reason.clone());
            incomplete_roots.push(reason);
            return;
        }
    };

    let config_path = home.join(".gemini").join("config").join("config.json");
    let disabled_plugins = match read_text_file_non_waking(
        &config_path,
        &read_root.label,
        MAX_VENDOR_CONFIG_BYTES,
    ) {
        SafeFileRead::NotFound => HashSet::new(),
        SafeFileRead::Skipped(reason) => {
            root_dto.skip_reason = Some(reason.clone());
            incomplete_roots.push(reason);
            return;
        }
        SafeFileRead::Content(raw) => match serde_json::from_str::<serde_json::Value>(&raw) {
            Ok(json) => parse_antigravity_disabled_plugins(&json),
            Err(err) => {
                let reason = RootSkipReasonDto {
                    root_label: read_root.label.clone(),
                    path: Some(config_path.to_string_lossy().to_string()),
                    kind: "config_parse_error".to_string(),
                    message: format!("Failed to parse Antigravity config.json: {err}"),
                };
                root_dto.skip_reason = Some(reason.clone());
                incomplete_roots.push(reason);
                return;
            }
        },
    };

    root_dto.available = true;
    let Ok(read_entries) = std::fs::read_dir(&validated_plugins_dir) else {
        return;
    };
    let mut plugin_dirs: Vec<(String, PathBuf)> = read_entries
        .flatten()
        .map(|entry| (entry.file_name().to_string_lossy().to_string(), entry.path()))
        .collect();
    plugin_dirs.sort_by(|a, b| a.0.cmp(&b.0));

    let mut visited = HashSet::new();
    for (plugin_dir_name, plugin_path) in plugin_dirs {
        if should_skip_dir_name(&plugin_dir_name) {
            continue;
        }
        if disabled_plugins.contains(&plugin_dir_name.to_ascii_lowercase()) {
            continue;
        }
        let validated_plugin = match skill_identity::resolve_path_non_waking(&plugin_path, true, false) {
            NonWakingPathStatus::Resolved {
                resolved_path,
                is_dir: true,
                ..
            } => resolved_path,
            NonWakingPathStatus::UnavailableOffline { reason } => {
                incomplete_roots.push(skip_reason_from_offline(
                    &read_root.label,
                    Some(&plugin_path),
                    &reason,
                ));
                continue;
            }
            NonWakingPathStatus::HopLimitOrLoop { .. } => {
                incomplete_roots.push(RootSkipReasonDto {
                    root_label: read_root.label.clone(),
                    path: Some(plugin_path.to_string_lossy().to_string()),
                    kind: "hop_limit_or_loop".to_string(),
                    message: format!("Plugin link exceeded hop limit at {}", plugin_path.display()),
                });
                continue;
            }
            _ => continue,
        };

        if let Some((manifest_disabled, manifest_name)) =
            inspect_antigravity_plugin_manifest(&validated_plugin, &read_root.label)
        {
            if manifest_disabled {
                continue;
            }
            if let Some(mname) = manifest_name {
                if disabled_plugins.contains(&mname.to_ascii_lowercase()) {
                    continue;
                }
            }
        }

        let skills_sub = validated_plugin.join("skills");
        let validated_skills = match validate_dir_root_non_waking(&skills_sub, &read_root.label) {
            SafeDirValidation::Ready(dir) => dir,
            SafeDirValidation::Absent => continue,
            SafeDirValidation::Skipped(reason) => {
                incomplete_roots.push(reason);
                continue;
            }
        };

        scan_vendor_dir_bounded(
            &validated_skills,
            &validated_skills,
            Some(&plugin_dir_name),
            0,
            2,
            read_root,
            rank,
            OwnershipClass::ThirdParty,
            OWNER_HINT_ANTIGRAVITY_PLUGIN,
            &mut visited,
            incomplete_roots,
            out_entries,
        );
    }
}

fn parse_antigravity_disabled_plugins(config: &serde_json::Value) -> HashSet<String> {
    let mut disabled = HashSet::new();

    for key in ["disabledPlugins", "disabled_plugins"] {
        if let Some(arr) = config.get(key).and_then(serde_json::Value::as_array) {
            for item in arr {
                if let Some(name) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    disabled.insert(name.to_ascii_lowercase());
                }
            }
        }
    }

    if let Some(plugins_obj) = config.get("plugins").and_then(serde_json::Value::as_object) {
        collect_disabled_from_plugin_map(plugins_obj, &mut disabled);
        for nested_key in ["installed", "entries"] {
            if let Some(nested) = plugins_obj
                .get(nested_key)
                .and_then(serde_json::Value::as_object)
            {
                collect_disabled_from_plugin_map(nested, &mut disabled);
            }
        }
        for list_key in ["disabled", "disabledPlugins", "disabled_plugins"] {
            if let Some(arr) = plugins_obj.get(list_key).and_then(serde_json::Value::as_array) {
                for item in arr {
                    if let Some(name) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                        disabled.insert(name.to_ascii_lowercase());
                    }
                }
            }
        }
    }

    disabled
}

fn collect_disabled_from_plugin_map(
    map: &serde_json::Map<String, serde_json::Value>,
    disabled: &mut HashSet<String>,
) {
    for (name, val) in map {
        let is_disabled = match val {
            serde_json::Value::Bool(enabled) => !*enabled,
            serde_json::Value::Object(obj) => {
                obj.get("enabled").and_then(serde_json::Value::as_bool) == Some(false)
                    || obj.get("disabled").and_then(serde_json::Value::as_bool) == Some(true)
            }
            _ => false,
        };
        if is_disabled {
            disabled.insert(name.trim().to_ascii_lowercase());
        }
    }
}

fn inspect_antigravity_plugin_manifest(
    plugin_dir: &Path,
    root_label: &str,
) -> Option<(bool, Option<String>)> {
    let candidates = [
        plugin_dir.join("plugin.json"),
        plugin_dir.join(".gemini-plugin").join("plugin.json"),
    ];
    for path in candidates {
        if let SafeFileRead::Content(raw) =
            read_text_file_non_waking(&path, root_label, MAX_VENDOR_CONFIG_BYTES)
        {
            if let Ok(json) = serde_json::from_str::<serde_json::Value>(&raw) {
                let is_disabled =
                    json.get("enabled").and_then(serde_json::Value::as_bool) == Some(false)
                        || json.get("disabled").and_then(serde_json::Value::as_bool) == Some(true);
                let name = json
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                return Some((is_disabled, name));
            }
        }
    }
    None
}

// ── Codex Plugins Reader (`config.toml` + `plugins/cache`) ──

#[derive(Debug, Clone, PartialEq, Eq)]
struct CodexPluginToggle {
    plugin_name: String,
    marketplace: Option<String>,
    enabled: bool,
}

fn evaluate_codex_plugins(
    home: &Path,
    read_root: &SurfaceReadRoot,
    rank: usize,
    root_dto: &mut EvaluatedSurfaceRootDto,
    incomplete_roots: &mut Vec<RootSkipReasonDto>,
    out_entries: &mut Vec<RawDiscoveredEntry>,
) {
    let config_path = home.join(".codex").join("config.toml");
    let toggles = match read_text_file_non_waking(
        &config_path,
        &read_root.label,
        MAX_VENDOR_CONFIG_BYTES,
    ) {
        SafeFileRead::NotFound => return,
        SafeFileRead::Skipped(reason) => {
            root_dto.skip_reason = Some(reason.clone());
            incomplete_roots.push(reason);
            return;
        }
        SafeFileRead::Content(raw) => match parse_codex_plugin_toggles(&raw) {
            Ok(parsed) => parsed,
            Err(err) => {
                let reason = RootSkipReasonDto {
                    root_label: read_root.label.clone(),
                    path: Some(config_path.to_string_lossy().to_string()),
                    kind: "config_parse_error".to_string(),
                    message: format!("Failed to parse Codex config.toml: {err}"),
                };
                root_dto.skip_reason = Some(reason.clone());
                incomplete_roots.push(reason);
                return;
            }
        },
    };

    let enabled_plugins: Vec<CodexPluginToggle> =
        toggles.into_iter().filter(|t| t.enabled).collect();

    let cache_dir = home.join(".codex").join("plugins").join("cache");
    let validated_cache = match validate_dir_root_non_waking(&cache_dir, &read_root.label) {
        SafeDirValidation::Ready(dir) => dir,
        SafeDirValidation::Absent => return,
        SafeDirValidation::Skipped(reason) => {
            root_dto.skip_reason = Some(reason.clone());
            incomplete_roots.push(reason);
            return;
        }
    };
    root_dto.available = true;

    if enabled_plugins.is_empty() {
        return;
    }

    let Ok(mkt_entries) = std::fs::read_dir(&validated_cache) else {
        return;
    };
    let mut marketplaces: Vec<(String, PathBuf)> = mkt_entries
        .flatten()
        .map(|entry| (entry.file_name().to_string_lossy().to_string(), entry.path()))
        .collect();
    marketplaces.sort_by(|a, b| a.0.cmp(&b.0));

    let mut visited = HashSet::new();
    for (mkt_name, mkt_path) in marketplaces {
        if should_skip_dir_name(&mkt_name) {
            continue;
        }
        let valid_mkt = match validate_dir_root_non_waking(&mkt_path, &read_root.label) {
            SafeDirValidation::Ready(dir) => dir,
            SafeDirValidation::Absent => continue,
            SafeDirValidation::Skipped(reason) => {
                incomplete_roots.push(reason);
                continue;
            }
        };

        let Ok(plugin_entries) = std::fs::read_dir(&valid_mkt) else {
            continue;
        };
        let mut plugins: Vec<(String, PathBuf)> = plugin_entries
            .flatten()
            .map(|entry| (entry.file_name().to_string_lossy().to_string(), entry.path()))
            .collect();
        plugins.sort_by(|a, b| a.0.cmp(&b.0));

        for (plugin_name, plugin_path) in plugins {
            if should_skip_dir_name(&plugin_name) {
                continue;
            }
            let is_enabled = enabled_plugins.iter().any(|toggle| {
                toggle.plugin_name.eq_ignore_ascii_case(&plugin_name)
                    && toggle
                        .marketplace
                        .as_deref()
                        .is_none_or(|m| m.eq_ignore_ascii_case(&mkt_name))
            });
            if !is_enabled {
                continue;
            }

            let valid_plugin = match validate_dir_root_non_waking(&plugin_path, &read_root.label) {
                SafeDirValidation::Ready(dir) => dir,
                SafeDirValidation::Absent => continue,
                SafeDirValidation::Skipped(reason) => {
                    incomplete_roots.push(reason);
                    continue;
                }
            };

            let Some(skills_dir) = select_latest_codex_plugin_skills_dir(&valid_plugin, &read_root.label)
            else {
                continue;
            };

            scan_vendor_dir_bounded(
                &skills_dir,
                &skills_dir,
                Some(&plugin_name),
                0,
                2,
                read_root,
                rank,
                OwnershipClass::ThirdParty,
                OWNER_HINT_CODEX_PLUGIN,
                &mut visited,
                incomplete_roots,
                out_entries,
            );
        }
    }
}

/// Select the single latest version directory under a Codex plugin cache folder
/// so old cached versions are never double-counted.
fn select_latest_codex_plugin_skills_dir(plugin_dir: &Path, root_label: &str) -> Option<PathBuf> {
    let direct_skills = plugin_dir.join("skills");
    if let SafeDirValidation::Ready(valid_direct) =
        validate_dir_root_non_waking(&direct_skills, root_label)
    {
        return Some(valid_direct);
    }

    let entries = std::fs::read_dir(plugin_dir).ok()?;
    let mut versions: Vec<(String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if should_skip_dir_name(&name) {
            continue;
        }
        if let SafeDirValidation::Ready(valid_ver) =
            validate_dir_root_non_waking(&entry.path(), root_label)
        {
            versions.push((name, valid_ver));
        }
    }
    versions.sort_by(|a, b| compare_version_labels(&a.0, &b.0));

    let (_, latest_dir) = versions.pop()?;
    let skills_dir = latest_dir.join("skills");
    match validate_dir_root_non_waking(&skills_dir, root_label) {
        SafeDirValidation::Ready(valid) => Some(valid),
        _ => None,
    }
}

fn compare_version_labels(a: &str, b: &str) -> std::cmp::Ordering {
    let sa = semver::Version::parse(a.trim_start_matches(['v', 'V']));
    let sb = semver::Version::parse(b.trim_start_matches(['v', 'V']));
    if let (Ok(va), Ok(vb)) = (sa, sb) {
        return va.cmp(&vb);
    }

    // Natural numeric-aware fallback for non-semver tags like `2026.10.1` vs `2026.2.1`.
    let parts_a: Vec<&str> = a.split(['.', '-', '_']).collect();
    let parts_b: Vec<&str> = b.split(['.', '-', '_']).collect();
    for (pa, pb) in parts_a.iter().zip(parts_b.iter()) {
        let ord = match (pa.parse::<u64>(), pb.parse::<u64>()) {
            (Ok(na), Ok(nb)) => na.cmp(&nb),
            _ => pa.cmp(pb),
        };
        if ord != std::cmp::Ordering::Equal {
            return ord;
        }
    }
    parts_a.len().cmp(&parts_b.len()).then_with(|| a.cmp(b))
}

/// Strictly non-secret `[plugins.*]` section parser for `~/.codex/config.toml`.
/// Ignores all non-plugin sections and never reads API keys or credentials.
fn parse_codex_plugin_toggles(raw: &str) -> Result<Vec<CodexPluginToggle>, String> {
    let mut toggles: Vec<CodexPluginToggle> = Vec::new();
    let mut current_plugin: Option<(String, Option<String>)> = None;

    for (line_idx, raw_line) in raw.lines().enumerate() {
        let line_no = line_idx + 1;
        let line = strip_toml_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }

        if line.starts_with('[') {
            if line.starts_with("[[") {
                if !line.ends_with("]]") {
                    return Err(format!("unclosed array table header on line {line_no}"));
                }
                current_plugin = None;
                continue;
            }
            if !line.ends_with(']') {
                return Err(format!("unclosed table header on line {line_no}"));
            }
            let header_body = line[1..line.len() - 1].trim();
            if header_body.is_empty() || header_body.contains('[') || header_body.contains(']') {
                return Err(format!("malformed table header on line {line_no}"));
            }
            let segments = split_toml_table_path(header_body)
                .map_err(|msg| format!("{msg} on line {line_no}"))?;
            current_plugin = match segments.as_slice() {
                [root, id] if root == "plugins" => Some(parse_codex_plugin_id(id)),
                [root, mkt, name] if root == "plugins" => {
                    Some((name.clone(), Some(mkt.clone())))
                }
                _ => None,
            };
            continue;
        }

        if let Some((ref plugin_name, ref marketplace)) = current_plugin {
            let Some((key, val)) = line.split_once('=') else {
                return Err(format!(
                    "expected key = value inside [plugins] section on line {line_no}"
                ));
            };
            if key.trim() == "enabled" {
                let enabled = parse_toml_bool(val.trim(), line_no)?;
                upsert_codex_toggle(&mut toggles, plugin_name, marketplace.as_deref(), enabled);
            }
        } else if let Some((raw_key, val)) = line.split_once('=') {
            let key_trimmed = raw_key.trim();
            if key_trimmed.starts_with("plugins.") {
                let segments = split_toml_table_path(key_trimmed)
                    .map_err(|msg| format!("{msg} on line {line_no}"))?;
                match segments.as_slice() {
                    [root, id, field] if root == "plugins" && field == "enabled" => {
                        let (plugin_name, marketplace) = parse_codex_plugin_id(id);
                        let enabled = parse_toml_bool(val.trim(), line_no)?;
                        upsert_codex_toggle(
                            &mut toggles,
                            &plugin_name,
                            marketplace.as_deref(),
                            enabled,
                        );
                    }
                    [root, mkt, name, field] if root == "plugins" && field == "enabled" => {
                        let enabled = parse_toml_bool(val.trim(), line_no)?;
                        upsert_codex_toggle(&mut toggles, name, Some(mkt.as_str()), enabled);
                    }
                    _ => {}
                }
            }
        }
    }

    Ok(toggles)
}

fn parse_toml_bool(raw: &str, line_no: usize) -> Result<bool, String> {
    match raw {
        "true" => Ok(true),
        "false" => Ok(false),
        other => Err(format!(
            "invalid boolean '{other}' for plugins enabled on line {line_no}"
        )),
    }
}

fn upsert_codex_toggle(
    toggles: &mut Vec<CodexPluginToggle>,
    plugin_name: &str,
    marketplace: Option<&str>,
    enabled: bool,
) {
    if let Some(existing) = toggles.iter_mut().find(|t| {
        t.plugin_name.eq_ignore_ascii_case(plugin_name) && t.marketplace.as_deref() == marketplace
    }) {
        existing.enabled = enabled;
    } else {
        toggles.push(CodexPluginToggle {
            plugin_name: plugin_name.to_string(),
            marketplace: marketplace.map(str::to_string),
            enabled,
        });
    }
}

fn parse_codex_plugin_id(raw_id: &str) -> (String, Option<String>) {
    if let Some((plugin, mkt)) = raw_id.rsplit_once('@') {
        if !plugin.is_empty() && !mkt.is_empty() {
            return (plugin.to_string(), Some(mkt.to_string()));
        }
    }
    (raw_id.to_string(), None)
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;

    for (idx, ch) in line.char_indices() {
        if in_double {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else {
            match ch {
                '"' => in_double = true,
                '\'' => in_single = true,
                '#' => return &line[..idx],
                _ => {}
            }
        }
    }
    line
}

fn split_toml_table_path(header: &str) -> Result<Vec<String>, String> {
    let mut parts = Vec::new();
    let mut chars = header.chars().peekable();

    while chars.peek().is_some() {
        while matches!(chars.peek(), Some(c) if c.is_whitespace()) {
            chars.next();
        }
        let Some(&next) = chars.peek() else {
            break;
        };
        let segment = if next == '"' || next == '\'' {
            let quote = chars.next().unwrap();
            let mut buf = String::new();
            let mut closed = false;
            while let Some(ch) = chars.next() {
                if quote == '"' && ch == '\\' {
                    if let Some(esc) = chars.next() {
                        buf.push(esc);
                    }
                    continue;
                }
                if ch == quote {
                    closed = true;
                    break;
                }
                buf.push(ch);
            }
            if !closed {
                return Err("unclosed quote in table header".to_string());
            }
            buf
        } else {
            let mut buf = String::new();
            while let Some(&ch) = chars.peek() {
                if ch == '.' || ch.is_whitespace() {
                    break;
                }
                buf.push(ch);
                chars.next();
            }
            buf
        };

        if segment.is_empty() {
            return Err("empty segment in table header".to_string());
        }
        parts.push(segment);

        while matches!(chars.peek(), Some(c) if c.is_whitespace()) {
            chars.next();
        }
        if let Some(&ch) = chars.peek() {
            if ch == '.' {
                chars.next();
                if chars.peek().is_none() {
                    return Err("trailing dot in table header".to_string());
                }
            } else {
                return Err(format!("unexpected character '{ch}' in table header"));
            }
        }
    }

    Ok(parts)
}

// ── Claude Code Plugins Reader (`installed_plugins.json`) ──

fn evaluate_claude_plugins(
    home: &Path,
    read_root: &SurfaceReadRoot,
    rank: usize,
    root_dto: &mut EvaluatedSurfaceRootDto,
    incomplete_roots: &mut Vec<RootSkipReasonDto>,
    out_entries: &mut Vec<RawDiscoveredEntry>,
) {
    let manifest_path = home
        .join(".claude")
        .join("plugins")
        .join("installed_plugins.json");
    let raw = match read_text_file_non_waking(
        &manifest_path,
        &read_root.label,
        MAX_VENDOR_CONFIG_BYTES,
    ) {
        SafeFileRead::NotFound => return,
        SafeFileRead::Skipped(reason) => {
            root_dto.skip_reason = Some(reason.clone());
            incomplete_roots.push(reason);
            return;
        }
        SafeFileRead::Content(content) => content,
    };

    let parsed: serde_json::Value = match serde_json::from_str(&raw) {
        Ok(val) => val,
        Err(err) => {
            let reason = RootSkipReasonDto {
                root_label: read_root.label.clone(),
                path: Some(manifest_path.to_string_lossy().to_string()),
                kind: "config_parse_error".to_string(),
                message: format!("Failed to parse Claude installed_plugins.json: {err}"),
            };
            root_dto.skip_reason = Some(reason.clone());
            incomplete_roots.push(reason);
            return;
        }
    };

    root_dto.available = true;
    let install_paths = extract_claude_plugin_install_paths(&parsed);
    let mut seen_install_dirs: Vec<PathBuf> = Vec::new();
    let mut visited = HashSet::new();

    for (plugin_label, raw_install_path) in install_paths {
        let candidate = PathBuf::from(&raw_install_path);
        let validated_install = match validate_dir_root_non_waking(&candidate, &read_root.label) {
            SafeDirValidation::Ready(dir) => dir,
            SafeDirValidation::Absent => continue,
            SafeDirValidation::Skipped(reason) => {
                incomplete_roots.push(reason);
                continue;
            }
        };

        if seen_install_dirs
            .iter()
            .any(|seen| skill_identity::same_physical_dir_root_non_waking(seen, &validated_install))
        {
            continue;
        }
        seen_install_dirs.push(validated_install.clone());

        let skills_sub = validated_install.join("skills");
        let validated_skills = match validate_dir_root_non_waking(&skills_sub, &read_root.label) {
            SafeDirValidation::Ready(dir) => dir,
            SafeDirValidation::Absent => continue,
            SafeDirValidation::Skipped(reason) => {
                incomplete_roots.push(reason);
                continue;
            }
        };

        scan_vendor_dir_bounded(
            &validated_skills,
            &validated_skills,
            plugin_label.as_deref(),
            0,
            2,
            read_root,
            rank,
            OwnershipClass::ThirdParty,
            OWNER_HINT_CLAUDE_PLUGIN,
            &mut visited,
            incomplete_roots,
            out_entries,
        );
    }
}

fn extract_claude_plugin_install_paths(root: &serde_json::Value) -> Vec<(Option<String>, String)> {
    let mut results = Vec::new();
    match root {
        serde_json::Value::Array(items) => {
            for item in items {
                push_claude_plugin_record(None, item, &mut results);
            }
        }
        serde_json::Value::Object(map) => {
            if let Some(plugins_val) = map.get("plugins") {
                match plugins_val {
                    serde_json::Value::Object(plugins_map) => {
                        let mut keys: Vec<&String> = plugins_map.keys().collect();
                        keys.sort();
                        for key in keys {
                            let val = &plugins_map[key];
                            push_claude_plugin_record(Some(key.as_str()), val, &mut results);
                        }
                    }
                    serde_json::Value::Array(items) => {
                        for item in items {
                            push_claude_plugin_record(None, item, &mut results);
                        }
                    }
                    _ => {}
                }
            } else {
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                for key in keys {
                    if key == "version" {
                        continue;
                    }
                    push_claude_plugin_record(Some(key.as_str()), &map[key], &mut results);
                }
            }
        }
        _ => {}
    }
    results
}

fn push_claude_plugin_record(
    key_hint: Option<&str>,
    val: &serde_json::Value,
    out: &mut Vec<(Option<String>, String)>,
) {
    match val {
        serde_json::Value::Array(items) => {
            for item in items {
                push_claude_plugin_record(key_hint, item, out);
            }
        }
        serde_json::Value::Object(obj) => {
            if obj.get("enabled").and_then(serde_json::Value::as_bool) == Some(false)
                || obj.get("disabled").and_then(serde_json::Value::as_bool) == Some(true)
            {
                return;
            }
            let path = obj
                .get("installPath")
                .or_else(|| obj.get("install_path"))
                .or_else(|| obj.get("path"))
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if let Some(p) = path {
                let label = obj
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .or(key_hint)
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                out.push((label, p.to_string()));
            }
        }
        _ => {}
    }
}

// ── Physical Entry Deduplication Helper ──

struct PhysicalEntryTracker {
    buckets: HashMap<String, Vec<PathBuf>>,
}

impl PhysicalEntryTracker {
    fn new() -> Self {
        Self {
            buckets: HashMap::new(),
        }
    }

    fn insert(&mut self, path: &Path, parent_memo: &mut HashMap<PathBuf, String>) -> bool {
        let bucket_key = skill_identity::physical_entry_bucket_key(path, parent_memo);
        let bucket = self.buckets.entry(bucket_key).or_default();
        if bucket
            .iter()
            .any(|existing| skill_identity::same_physical_entry_non_waking(existing, path))
        {
            return false;
        }
        bucket.push(path.to_path_buf());
        true
    }
}

// ── Hermetic Unit Tests ──

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::agent_surfaces::{ExtraReadRootOverride, SurfaceOverrideConfig, SurfaceOverridesMap};
    use crate::core::central_repo::{self, Scratch};
    use crate::core::skill_identity::{FsAccessLogGuard, OfflineRootGuard};
    use crate::core::skill_store::{ProjectRecord, SkillRecord};
    use crate::core::target_registry::{
        agent_instance_target_id, global_target_id, SHARED_USER_AGENTS_TARGET_ID,
    };
    use std::fs;

    struct RunningWslDistrosGuard;

    impl RunningWslDistrosGuard {
        fn set(distros: Vec<String>) -> Self {
            hermes_profiles::set_test_running_wsl_distros(Some(distros));
            Self
        }
    }

    impl Drop for RunningWslDistrosGuard {
        fn drop(&mut self) {
            hermes_profiles::set_test_running_wsl_distros(None);
        }
    }

    fn write_skill(dir: &Path, name: &str, desc: &str, extra_yaml: &str) {
        fs::create_dir_all(dir).unwrap();
        let content = format!(
            "---\nname: {name}\ndescription: {desc}\n{extra_yaml}---\n# {name}\n"
        );
        fs::write(dir.join("SKILL.md"), content).unwrap();
    }

    fn create_dir_link(src: &Path, dst: &Path) {
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_dir(src, dst).is_err() {
                junction::create(src, dst).unwrap();
            }
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(src, dst).unwrap();
        }
    }

    fn insert_skill(store: &SkillStore, id: &str, name: &str, central_path: &Path) {
        let now = chrono::Utc::now().timestamp_millis();
        store
            .upsert_skill(&SkillRecord {
                id: id.to_string(),
                name: name.to_string(),
                description: Some(format!("desc for {name}")),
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
                created_at: now,
                updated_at: now,
                status: "ok".to_string(),
                update_status: "local_only".to_string(),
                last_checked_at: None,
                last_check_error: None,
            })
            .unwrap();
    }

    fn insert_target(
        store: &SkillStore,
        id: &str,
        kind: TargetKind,
        agent_key: &str,
        instance_key: Option<&str>,
        project_id: Option<&str>,
        skills_dir: &Path,
        recursive: bool,
    ) {
        let now = chrono::Utc::now().timestamp_millis();
        store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: id.to_string(),
                kind,
                agent_key: agent_key.to_string(),
                instance_key: instance_key.map(str::to_string),
                project_id: project_id.map(str::to_string),
                display_name: id.to_string(),
                skills_dir: skills_dir.to_string_lossy().to_string(),
                disabled_dir: None,
                recursive_scan: recursive,
                sync_mode_override: None,
                auto_link_identical: false,
                discovery_source: "test".to_string(),
                enabled: true,
                hidden: false,
                created_at: now,
                updated_at: now,
            })
            .unwrap();
    }

    fn insert_deployment(
        store: &SkillStore,
        id: &str,
        skill_id: &str,
        target_id: &str,
        relative_path: &str,
        target_path: &Path,
        mode: &str,
    ) {
        let now = chrono::Utc::now().timestamp_millis();
        store
            .upsert_deployment(&DeploymentRecord {
                id: id.to_string(),
                skill_id: skill_id.to_string(),
                target_id: target_id.to_string(),
                relative_path: relative_path.to_string(),
                target_path: target_path.to_string_lossy().to_string(),
                mode: mode.to_string(),
                enabled: true,
                status: "ok".to_string(),
                synced_at: Some(now),
                last_error: None,
                source_hash: None,
                deployed_tree_oid: None,
            })
            .unwrap();
    }

    #[test]
    fn first_wins_by_name_shadowing_and_antigravity_plugin_filtering() {
        let scratch = Scratch::new();
        clear_frontmatter_cache();
        let home = scratch.path().join("home");
        let central = central_repo::skills_dir();
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();

        // Central managed skill deployed to ~/.gemini/skills/readable-code.
        let central_rc = central.join("readable-code");
        write_skill(&central_rc, "readable-code", "Managed readable code skill", "");
        insert_skill(&store, "sk-rc", "readable-code", &central_rc);

        let gemini_dir = home.join(".gemini").join("skills");
        let agy_dir = home.join(".gemini").join("config").join("skills");
        let shared_dir = home.join(".agents").join("skills");
        fs::create_dir_all(&gemini_dir).unwrap();
        fs::create_dir_all(&agy_dir).unwrap();
        fs::create_dir_all(&shared_dir).unwrap();

        let gemini_rc = gemini_dir.join("readable-code");
        create_dir_link(&central_rc, &gemini_rc);
        insert_target(
            &store,
            &global_target_id("gemini_cli"),
            TargetKind::GlobalAgent,
            "gemini_cli",
            None,
            None,
            &gemini_dir,
            false,
        );
        insert_deployment(
            &store,
            "dep-gem-rc",
            "sk-rc",
            &global_target_id("gemini_cli"),
            "readable-code",
            &gemini_rc,
            "symlink",
        );

        // External dev override in ~/.agents/skills/readable-code shadows ~/.gemini/skills on gemini_cli.
        let dev_checkout = scratch.path().join("dev-repo").join("readable-code");
        write_skill(
            &dev_checkout,
            "readable-code",
            "Local dev checkout readable code",
            "",
        );
        create_dir_link(&dev_checkout, &shared_dir.join("readable-code"));

        // Evaluate gemini_cli: ~/.agents/skills beats ~/.gemini/skills.
        let gem_report =
            evaluate_surface(&store, "gemini_cli", &EffectiveLoadOptions::default()).unwrap();
        assert_eq!(gem_report.counts.active_visible, 1);
        assert_eq!(gem_report.counts.shadowed, 1);
        assert_eq!(gem_report.counts.name_collisions, 1);

        let shadowed = gem_report
            .entries
            .iter()
            .find(|e| e.status == EffectiveEntryStatus::Shadowed)
            .expect("expected shadowed entry");
        assert_eq!(shadowed.estimated_tokens, 0);
        assert_eq!(shadowed.skill_id.as_deref(), Some("sk-rc"));
        assert!(shadowed
            .shadowed_by_path
            .as_deref()
            .is_some_and(|p| p.contains(".agents")));
        assert!(shadowed
            .remediations
            .iter()
            .any(|h| matches!(h, EffectiveLoadActionHint::UndeployFromTarget { skill_id, .. } if skill_id == "sk-rc")));
        assert!(shadowed
            .remediations
            .iter()
            .any(|h| matches!(h, EffectiveLoadActionHint::InspectShadowDiff { .. })));

        // Antigravity plugins: 1 enabled, 1 disabled via config.json, 1 disabled via plugin.json.
        let plugins_root = home.join(".gemini").join("config").join("plugins");
        write_skill(
            &plugins_root.join("enabled-pack/skills/alpha-plug"),
            "alpha-plug",
            "Enabled plugin skill description",
            "",
        );
        write_skill(
            &plugins_root.join("disabled-via-cfg/skills/hidden-plug"),
            "hidden-plug",
            "Should be filtered out by config.json",
            "",
        );
        write_skill(
            &plugins_root.join("disabled-via-manifest/skills/manifest-off"),
            "manifest-off",
            "Should be filtered out by plugin.json",
            "",
        );
        fs::write(
            plugins_root.join("disabled-via-manifest/plugin.json"),
            r#"{"name":"disabled-via-manifest","disabled":true}"#,
        )
        .unwrap();
        fs::write(
            home.join(".gemini").join("config").join("config.json"),
            r#"{"plugins":{"disabled-via-cfg":{"enabled":false},"enabled-pack":{"enabled":true}}}"#,
        )
        .unwrap();

        let agy_with_vendor =
            evaluate_surface(&store, "antigravity_cli", &EffectiveLoadOptions::default()).unwrap();
        assert_eq!(agy_with_vendor.budget.ceiling_tokens, Some(20_000));
        assert!(agy_with_vendor.budget.utilization_pct.is_some());
        assert!(agy_with_vendor.budget.is_estimate);
        assert!(agy_with_vendor.budget.vendor_tiers_tokens > 0);
        assert_eq!(agy_with_vendor.counts.vendor_tier_entries, 1);
        assert!(agy_with_vendor
            .entries
            .iter()
            .any(|e| e.frontmatter_name == "alpha-plug" && e.is_vendor_tier));
        assert!(!agy_with_vendor
            .entries
            .iter()
            .any(|e| e.frontmatter_name == "hidden-plug" || e.frontmatter_name == "manifest-off"));

        // Toggling include_vendor_tiers = false excludes plugin skills cleanly.
        let agy_no_vendor = evaluate_surface(
            &store,
            "antigravity_cli",
            &EffectiveLoadOptions {
                project_id: None,
                include_vendor_tiers: false,
            },
        )
        .unwrap();
        assert_eq!(agy_no_vendor.budget.vendor_tiers_tokens, 0);
        assert_eq!(agy_no_vendor.counts.vendor_tier_entries, 0);
        assert!(!agy_no_vendor
            .entries
            .iter()
            .any(|e| e.frontmatter_name == "alpha-plug"));
    }

    #[test]
    fn codex_loads_all_duplicates_compact_budget_dmi_subskills_and_latest_plugin_version() {
        let scratch = Scratch::new();
        clear_frontmatter_cache();
        let home = scratch.path().join("home");
        let project_dir = scratch.path().join("my-repo");
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();

        let now = chrono::Utc::now().timestamp_millis();
        store
            .insert_project(&ProjectRecord {
                id: "proj-1".to_string(),
                name: "my-repo".to_string(),
                path: project_dir.to_string_lossy().to_string(),
                workspace_type: "project".to_string(),
                linked_agent_key: None,
                linked_agent_name: None,
                disabled_path: None,
                sort_order: 0,
                created_at: now,
                updated_at: now,
            })
            .unwrap();

        let codex_skills = home.join(".codex").join("skills");
        // Duplicate skill in both <project>/.agents/skills/beads and ~/.codex/skills/beads.
        write_skill(
            &project_dir.join(".agents/skills/beads"),
            "beads",
            "Very long description that CompactNamePath must ignore when counting tokens",
            "",
        );
        write_skill(&codex_skills.join("beads"), "beads", "Global beads copy", "");

        // Recursive subskills under ~/.codex/skills/design-taste-frontend/subskills/*.
        write_skill(
            &codex_skills.join("design-taste-frontend"),
            "design-taste-frontend",
            "Parent design skill",
            "",
        );
        write_skill(
            &codex_skills.join("design-taste-frontend/subskills/typography"),
            "typography",
            "Nested subskill",
            "",
        );

        // Hidden via disable-model-invocation: true and allow_implicit_invocation: false.
        write_skill(
            &codex_skills.join("manual-one"),
            "manual-one",
            "Hidden by disable-model-invocation",
            "disable-model-invocation: true\n",
        );
        write_skill(
            &codex_skills.join("manual-two"),
            "manual-two",
            "Hidden by allow_implicit_invocation",
            "allow_implicit_invocation: false\n",
        );

        // Vendor .system skill.
        write_skill(
            &codex_skills.join(".system/sys-helper"),
            "sys-helper",
            "Codex built-in system skill",
            "",
        );

        // Codex plugins: two cached versions (1.2.0 and 1.10.0) -> only 1.10.0 must be counted!
        let plugin_cache = home.join(".codex/plugins/cache/local/acumatica-dev");
        write_skill(
            &plugin_cache.join("1.2.0/skills/old-only"),
            "old-only",
            "Old version must not be counted",
            "",
        );
        write_skill(
            &plugin_cache.join("1.10.0/skills/acu-modern"),
            "acu-modern",
            "Latest version skill",
            "",
        );
        fs::write(
            home.join(".codex/config.toml"),
            r#"
model = "gpt-5"

[plugins."acumatica-dev@local"]
enabled = true

[plugins."disabled-plug@local"]
enabled = false
"#,
        )
        .unwrap();

        let report = evaluate_surface(
            &store,
            "codex",
            &EffectiveLoadOptions {
                project_id: Some("proj-1".to_string()),
                include_vendor_tiers: true,
            },
        )
        .unwrap();

        assert_eq!(report.project_id.as_deref(), Some("proj-1"));
        assert_eq!(report.prompt_format, PromptListingFormat::CompactNamePath);
        assert_eq!(report.counts.duplicate_loaded, 1);
        assert_eq!(report.counts.hidden_dmi, 2);
        assert_eq!(report.counts.vendor_tier_entries, 2);

        // Duplicate beads is DuplicateLoaded and contributes tokens to budget.
        let dup_beads = report
            .entries
            .iter()
            .find(|e| e.frontmatter_name == "beads" && e.status == EffectiveEntryStatus::DuplicateLoaded)
            .expect("expected duplicate_loaded beads");
        assert!(dup_beads.estimated_tokens > 0);

        // Nested subskill discovered.
        assert!(report
            .entries
            .iter()
            .any(|e| e.frontmatter_name == "typography" && e.status == EffectiveEntryStatus::Active));

        // DMI hidden skills have 0 tokens.
        for hidden_name in ["manual-one", "manual-two"] {
            let entry = report
                .entries
                .iter()
                .find(|e| e.frontmatter_name == hidden_name)
                .expect("expected hidden entry");
            assert_eq!(entry.status, EffectiveEntryStatus::HiddenDmi);
            assert_eq!(entry.estimated_tokens, 0);
        }

        // Only latest plugin version 1.10.0 is loaded (not 1.2.0).
        assert!(report
            .entries
            .iter()
            .any(|e| e.frontmatter_name == "acu-modern" && e.is_vendor_tier));
        assert!(!report.entries.iter().any(|e| e.frontmatter_name == "old-only"));

        // CompactNamePath token count ignores huge description length.
        let active_beads = report
            .entries
            .iter()
            .find(|e| e.frontmatter_name == "beads" && e.status == EffectiveEntryStatus::Active)
            .unwrap();
        let expected_compact = estimate_tokens_from_lengths(
            PromptListingFormat::CompactNamePath,
            "beads",
            9999,
            &active_beads.path,
            Some(&home),
            Some(&project_dir),
        );
        assert_eq!(active_beads.estimated_tokens, expected_compact);

        // Empty delta preview on a project-scoped Codex report must keep token_delta == 0.
        let noop_delta =
            preview_surface_with_delta(&report, &EffectiveLoadSimulationInput::default()).unwrap();
        assert_eq!(noop_delta.token_delta, 0);
        assert!(noop_delta.newly_active.is_empty());
        assert!(noop_delta.new_duplicates.is_empty());
    }

    #[test]
    fn claude_namespaced_vendor_collisions_foreign_replaced_and_broken_link() {
        let scratch = Scratch::new();
        clear_frontmatter_cache();
        let home = scratch.path().join("home");
        let central = central_repo::skills_dir();
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();

        let claude_skills = home.join(".claude").join("skills");
        let shared_agents = home.join(".agents").join("skills");
        fs::create_dir_all(&claude_skills).unwrap();
        fs::create_dir_all(&shared_agents).unwrap();

        insert_target(
            &store,
            &global_target_id("claude_code"),
            TargetKind::GlobalAgent,
            "claude_code",
            None,
            None,
            &claude_skills,
            false,
        );

        // 1. User skill `hermes-eval` colliding by bare name with synced vendor copy.
        let central_hermes = central.join("hermes-eval");
        write_skill(&central_hermes, "hermes-eval", "User managed hermes skill", "");
        insert_skill(&store, "sk-hermes", "hermes-eval", &central_hermes);
        let user_hermes_link = claude_skills.join("hermes-eval");
        create_dir_link(&central_hermes, &user_hermes_link);
        insert_deployment(
            &store,
            "dep-hermes",
            "sk-hermes",
            &global_target_id("claude_code"),
            "hermes-eval",
            &user_hermes_link,
            "symlink",
        );

        write_skill(
            &claude_skills.join("synced/bucket-a/hermes-eval"),
            "hermes-eval",
            "Synced vendor hermes skill",
            "",
        );

        // 2. Installed plugin via installed_plugins.json (v2 array shape).
        let plugin_install = scratch.path().join("claude-plugin-install");
        write_skill(
            &plugin_install.join("skills/plugin-only"),
            "plugin-only",
            "Claude plugin skill",
            "",
        );
        let plugins_meta_dir = home.join(".claude").join("plugins");
        fs::create_dir_all(&plugins_meta_dir).unwrap();
        let installed_json = serde_json::json!({
            "version": 2,
            "plugins": {
                "demo@market": [{
                    "installPath": plugin_install.to_string_lossy().to_string(),
                    "enabled": true
                }]
            }
        });
        fs::write(
            plugins_meta_dir.join("installed_plugins.json"),
            serde_json::to_string_pretty(&installed_json).unwrap(),
        )
        .unwrap();

        // 3. Foreign-replaced managed deployment: orca-cli points to ~/.agents/skills/orca-cli instead of central.
        let central_orca = central.join("orca-cli");
        write_skill(&central_orca, "orca-cli", "Central orca copy", "");
        insert_skill(&store, "sk-orca", "orca-cli", &central_orca);
        let shared_orca = shared_agents.join("orca-cli");
        write_skill(&shared_orca, "orca-cli", "Shared orca copy", "");
        let claude_orca = claude_skills.join("orca-cli");
        create_dir_link(&shared_orca, &claude_orca);
        insert_deployment(
            &store,
            "dep-orca",
            "sk-orca",
            &global_target_id("claude_code"),
            "orca-cli",
            &claude_orca,
            "symlink",
        );

        // 4. Dangling broken link must NOT shadow a valid lower-precedence skill!
        let gone_target = scratch.path().join("deleted-skill");
        write_skill(&gone_target, "dangling-one", "Will be deleted", "");
        create_dir_link(&gone_target, &claude_skills.join("dangling-one"));
        fs::remove_dir_all(&gone_target).unwrap();
        write_skill(
            &claude_skills.join("synced/bucket-b/dangling-one"),
            "dangling-one",
            "Valid synced skill that must remain active",
            "",
        );

        let report =
            evaluate_surface(&store, "claude_code", &EffectiveLoadOptions::default()).unwrap();

        assert_eq!(report.counts.broken_links, 1);
        assert_eq!(report.counts.foreign_replaced, 1);
        assert_eq!(report.counts.name_collisions, 1);
        assert_eq!(report.counts.vendor_tier_entries, 3);

        // Both user and synced `hermes-eval` load as Active with collision flagged.
        let hermes_entries: Vec<&EffectiveSkillEntryDto> = report
            .entries
            .iter()
            .filter(|e| e.frontmatter_name == "hermes-eval")
            .collect();
        assert_eq!(hermes_entries.len(), 2);
        assert!(hermes_entries
            .iter()
            .all(|e| e.status == EffectiveEntryStatus::Active && e.has_name_collision));

        // Plugin skill loaded.
        assert!(report
            .entries
            .iter()
            .any(|e| e.frontmatter_name == "plugin-only" && e.is_vendor_tier));

        // Foreign-replaced `orca-cli` still loads Active AND carries Forget + Relink hints.
        let orca = report
            .entries
            .iter()
            .find(|e| e.frontmatter_name == "orca-cli")
            .expect("expected orca-cli");
        assert_eq!(orca.status, EffectiveEntryStatus::Active);
        assert!(orca.is_foreign_replaced);
        assert!(orca.estimated_tokens > 0);
        assert!(orca
            .remediations
            .iter()
            .any(|h| matches!(h, EffectiveLoadActionHint::ForgetDeploymentDbOnly { deployment_id, .. } if deployment_id == "dep-orca")));
        assert!(orca
            .remediations
            .iter()
            .any(|h| matches!(h, EffectiveLoadActionHint::RelinkDeployment { deployment_id, .. } if deployment_id == "dep-orca")));

        // Broken link has 0 tokens and does NOT shadow synced `dangling-one`.
        let broken = report
            .entries
            .iter()
            .find(|e| e.status == EffectiveEntryStatus::BrokenLink)
            .expect("expected broken link");
        assert_eq!(broken.estimated_tokens, 0);
        assert!(broken
            .remediations
            .iter()
            .any(|h| matches!(h, EffectiveLoadActionHint::RemoveBrokenLink { .. })));
        let valid_lower = report
            .entries
            .iter()
            .find(|e| e.frontmatter_name == "dangling-one" && e.is_vendor_tier)
            .expect("expected lower-precedence dangling-one");
        assert_eq!(valid_lower.status, EffectiveEntryStatus::Active);
    }

    #[test]
    fn non_waking_stopped_wsl_and_eighteen_hop_chain_never_touch_offline_root() {
        let scratch = Scratch::new();
        clear_frontmatter_cache();
        let _wsl_guard = RunningWslDistrosGuard::set(vec!["openclaw".to_string()]);
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();

        // 1. Stopped WSL instance target surface.
        let stopped_wsl_dir = PathBuf::from(r"\\wsl.localhost\hermes-stopped\home\me\.hermes\skills");
        let wsl_tid = agent_instance_target_id("hermes", "wsl:hermes-stopped:me");
        insert_target(
            &store,
            &wsl_tid,
            TargetKind::AgentInstance,
            "hermes",
            Some("wsl:hermes-stopped:me"),
            None,
            &stopped_wsl_dir,
            true,
        );

        let wsl_report = evaluate_surface(
            &store,
            "wsl:hermes-stopped:me:hermes",
            &EffectiveLoadOptions::default(),
        )
        .unwrap();
        assert_eq!(wsl_report.incomplete_roots.len(), 1);
        assert_eq!(wsl_report.incomplete_roots[0].kind, "wsl_stopped");
        assert!(!wsl_report.roots[0].available);

        // 2. 18-hop symlink chain terminating at an OfflineRootGuard directory.
        let offline_dir = scratch.path().join("offline-vault");
        write_skill(&offline_dir, "secret-offline", "Must never be read", "");

        let hops_dir = scratch.path().join("hops");
        fs::create_dir_all(&hops_dir).unwrap();
        let mut prev = offline_dir.clone();
        for idx in (1..=18).rev() {
            let link = hops_dir.join(format!("hop-{idx:02}"));
            create_dir_link(&prev, &link);
            prev = link;
        }

        let gemini_dir = scratch.path().join("home/.gemini/skills");
        fs::create_dir_all(&gemini_dir).unwrap();
        create_dir_link(&prev, &gemini_dir.join("deep-chain"));

        // Also add a custom root pointing straight at offline_dir via surface override.
        let mut overrides = SurfaceOverridesMap::new();
        overrides.insert(
            "gemini_cli".to_string(),
            SurfaceOverrideConfig {
                hidden: None,
                ceiling_tokens_override: None,
                extra_read_roots: vec![ExtraReadRootOverride {
                    label: "Offline Custom".to_string(),
                    path: offline_dir.to_string_lossy().to_string(),
                    recursive: false,
                }],
            },
        );
        agent_surfaces::save_surface_overrides(&store, &overrides).unwrap();

        let _offline_guard = OfflineRootGuard::new(vec![offline_dir.clone()]);
        let access_log = FsAccessLogGuard::start();

        let report =
            evaluate_surface(&store, "gemini_cli", &EffectiveLoadOptions::default()).unwrap();

        let accessed = access_log.snapshot();
        let offline_str = offline_dir.to_string_lossy();
        assert!(
            accessed.iter().all(|p| {
                let ps = p.to_string_lossy();
                !target_registry::same_platform_path(&ps, &offline_str)
                    && target_registry::strip_lexical_prefix(&ps, &offline_str).is_none()
            }),
            "Offline root must never be touched by OS syscalls; accessed: {accessed:?}"
        );
        assert!(report
            .incomplete_roots
            .iter()
            .any(|r| r.kind == "hop_limit_or_loop"));
        assert!(report
            .incomplete_roots
            .iter()
            .any(|r| r.kind == "unavailable"));
    }

    #[test]
    fn read_only_store_stat_cache_invalidation_and_delta_preview() {
        let scratch = Scratch::new();
        clear_frontmatter_cache();
        let home = scratch.path().join("home");
        let db_path = scratch.path().join("skills.db");
        let store = SkillStore::new(&db_path).unwrap();

        let shared_dir = home.join(".agents").join("skills");
        let gemini_dir = home.join(".gemini").join("skills");
        fs::create_dir_all(&shared_dir).unwrap();
        fs::create_dir_all(&gemini_dir).unwrap();

        write_skill(&gemini_dir.join("alpha"), "alpha", "Short v1", "");
        insert_target(
            &store,
            &global_target_id("gemini_cli"),
            TargetKind::GlobalAgent,
            "gemini_cli",
            None,
            None,
            &gemini_dir,
            false,
        );
        drop(store);

        // Open strictly read-only (`PRAGMA query_only = ON`).
        let ro_store = SkillStore::open_read_only(&db_path).unwrap();
        let base_v1 =
            evaluate_surface(&ro_store, "gemini_cli", &EffectiveLoadOptions::default()).unwrap();
        assert_eq!(base_v1.counts.active_visible, 1);
        assert!(frontmatter_cache_len() >= 1);
        let tokens_v1 = base_v1.budget.total_tokens;

        // Modify SKILL.md size -> stat cache invalidates immediately on next evaluation.
        write_skill(
            &gemini_dir.join("alpha"),
            "alpha",
            "Much longer description v2 that significantly increases the prompt listing token count",
            "",
        );
        let base_v2 =
            evaluate_surface(&ro_store, "gemini_cli", &EffectiveLoadOptions::default()).unwrap();
        assert!(base_v2.budget.total_tokens > tokens_v1);

        // Track 2 delta preview: simulate adding a higher-precedence `alpha` in shared:user_agents
        // (shadowing ~/.gemini/skills/alpha!) and adding a brand-new `beta` skill.
        let delta = preview_surface_with_delta(
            &base_v2,
            &EffectiveLoadSimulationInput {
                additions: vec![
                    SimulatedSkillAddition {
                        target_id: Some(SHARED_USER_AGENTS_TARGET_ID.to_string()),
                        root_path: None,
                        skill_id: Some("sk-alpha-shared".to_string()),
                        slug: "alpha".to_string(),
                        frontmatter_name: Some("alpha".to_string()),
                        description_len: 10,
                        disable_model_invocation: false,
                    },
                    SimulatedSkillAddition {
                        target_id: Some(global_target_id("gemini_cli")),
                        root_path: None,
                        skill_id: Some("sk-beta".to_string()),
                        slug: "beta".to_string(),
                        frontmatter_name: Some("beta".to_string()),
                        description_len: 40,
                        disable_model_invocation: false,
                    },
                ],
                removals: Vec::new(),
            },
        )
        .unwrap();

        assert_eq!(delta.before_tokens, base_v2.budget.total_tokens);
        assert_eq!(
            delta.token_delta,
            i64::from(delta.after_tokens) - i64::from(delta.before_tokens)
        );
        assert!(delta.newly_active.iter().any(|c| c.slug == "beta"));
        assert!(delta.newly_shadowed.iter().any(|c| c.slug == "alpha"));
        assert!(delta.new_name_collisions.iter().any(|c| c.slug == "alpha"));

        // Verify unshadowing preview when removing the higher-precedence winner.
        write_skill(&shared_dir.join("alpha"), "alpha", "Shared winner", "");
        let base_shadowed =
            evaluate_surface(&ro_store, "gemini_cli", &EffectiveLoadOptions::default()).unwrap();
        assert_eq!(base_shadowed.counts.shadowed, 1);

        let unshadow_delta = preview_surface_with_delta(
            &base_shadowed,
            &EffectiveLoadSimulationInput {
                additions: Vec::new(),
                removals: vec![SimulatedSkillRemoval {
                    target_id: Some(SHARED_USER_AGENTS_TARGET_ID.to_string()),
                    slug_or_skill_id: "alpha".to_string(),
                }],
            },
        )
        .unwrap();
        assert_eq!(unshadow_delta.newly_unshadowed.len(), 1);
        assert_eq!(unshadow_delta.newly_unshadowed[0].slug, "alpha");
    }

    #[test]
    fn unknown_project_and_malformed_vendor_configs_fail_closed_cleanly() {
        let scratch = Scratch::new();
        clear_frontmatter_cache();
        let home = scratch.path().join("home");
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();

        // Explicit missing project_id returns NotFound.
        let err = evaluate_surface(
            &store,
            "gemini_cli",
            &EffectiveLoadOptions {
                project_id: Some("does-not-exist".to_string()),
                include_vendor_tiers: true,
            },
        )
        .unwrap_err();
        assert_eq!(err.kind, crate::core::error::ErrorKind::NotFound);

        // Corrupt Antigravity config.json records config_parse_error without failing user roots.
        let agy_cfg_dir = home.join(".gemini").join("config");
        fs::create_dir_all(agy_cfg_dir.join("plugins")).unwrap();
        fs::write(agy_cfg_dir.join("config.json"), "{ not valid json").unwrap();
        write_skill(&agy_cfg_dir.join("skills/ok-skill"), "ok-skill", "Valid user skill", "");

        let agy =
            evaluate_surface(&store, "antigravity_ide", &EffectiveLoadOptions::default()).unwrap();
        assert_eq!(agy.counts.active_visible, 1);
        assert!(agy
            .incomplete_roots
            .iter()
            .any(|r| r.kind == "config_parse_error"));

        // Corrupt Codex config.toml records config_parse_error without failing user roots.
        let codex_dir = home.join(".codex");
        fs::create_dir_all(codex_dir.join("skills")).unwrap();
        fs::write(codex_dir.join("config.toml"), "[plugins.\"broken\"\nenabled = maybe\n").unwrap();
        write_skill(&codex_dir.join("skills/user-codex"), "user-codex", "Valid", "");

        let codex = evaluate_surface(&store, "codex", &EffectiveLoadOptions::default()).unwrap();
        assert_eq!(codex.counts.active_visible, 1);
        assert!(codex
            .incomplete_roots
            .iter()
            .any(|r| r.kind == "config_parse_error"));

        // Corrupt Claude installed_plugins.json records config_parse_error cleanly.
        let claude_plugins = home.join(".claude").join("plugins");
        fs::create_dir_all(&claude_plugins).unwrap();
        fs::write(claude_plugins.join("installed_plugins.json"), "{{bad").unwrap();
        let claude =
            evaluate_surface(&store, "claude_code", &EffectiveLoadOptions::default()).unwrap();
        assert!(claude
            .incomplete_roots
            .iter()
            .any(|r| r.kind == "config_parse_error"));
    }

    #[test]
    fn hermes_bundled_manifest_marks_untouched_stock_as_vendor_tier() {
        let scratch = Scratch::new();
        clear_frontmatter_cache();
        let home = scratch.path().join("home");
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();

        let hermes_dir = home.join(".hermes").join("skills");
        let stock_dir = hermes_dir.join("stock-bundled");
        write_skill(&stock_dir, "stock-bundled", "Stock Hermes skill", "");
        let edited_dir = hermes_dir.join("edited-bundled");
        write_skill(&edited_dir, "edited-bundled", "Edited Hermes skill", "");

        // Compute exact Hermes MD5 manifest entry for stock-bundled, stale hash for edited-bundled.
        let stock_md_bytes = fs::read(stock_dir.join("SKILL.md")).unwrap();
        let mut hasher_input = Vec::new();
        hasher_input.extend_from_slice(b"SKILL.md");
        hasher_input.extend_from_slice(&stock_md_bytes);
        let stock_hash = hermes_profiles::md5_hex(&hasher_input);
        fs::write(
            hermes_dir.join(".bundled_manifest"),
            format!("stock-bundled:{stock_hash}\nedited-bundled:00000000000000000000000000000000\n"),
        )
        .unwrap();

        insert_target(
            &store,
            &global_target_id("hermes"),
            TargetKind::GlobalAgent,
            "hermes",
            None,
            None,
            &hermes_dir,
            true,
        );

        let with_vendor =
            evaluate_surface(&store, "hermes", &EffectiveLoadOptions::default()).unwrap();
        let stock = with_vendor
            .entries
            .iter()
            .find(|e| e.frontmatter_name == "stock-bundled")
            .expect("stock-bundled present");
        assert!(stock.is_vendor_tier);
        let edited = with_vendor
            .entries
            .iter()
            .find(|e| e.frontmatter_name == "edited-bundled")
            .expect("edited-bundled present");
        assert!(!edited.is_vendor_tier);

        let without_vendor = evaluate_surface(
            &store,
            "hermes",
            &EffectiveLoadOptions {
                project_id: None,
                include_vendor_tiers: false,
            },
        )
        .unwrap();
        assert!(!without_vendor
            .entries
            .iter()
            .any(|e| e.frontmatter_name == "stock-bundled"));
        assert!(without_vendor
            .entries
            .iter()
            .any(|e| e.frontmatter_name == "edited-bundled"));
    }
}
