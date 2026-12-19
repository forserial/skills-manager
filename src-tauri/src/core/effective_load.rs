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
use std::fs::{File, Metadata, OpenOptions};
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
use super::skill_identity::{self, NonWakingPathStatus, PhysicalEntryId};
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
        entry_id: String,
        path: String,
    },
    ScanTarget {
        target_id: String,
        target_label: String,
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
    /// Stable resolved target-directory identity token carried into pure
    /// `preview_surface_with_delta` so unmanaged alias detection matches live
    /// evaluation without touching disk (`CODEX-W8-W2-8`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_target_identity: Option<String>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_root_path: Option<String>,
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

enum RegularFileReadError {
    NotFound,
    NotRegularFile,
    TooLarge,
    Io(std::io::Error),
}

fn open_regular_file_non_blocking(path: &Path) -> std::io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(0o4000); // O_NONBLOCK — never block on a FIFO swap
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(0x0004); // O_NONBLOCK — never block on a FIFO swap
    }
    opts.open(path)
}

/// Strictly read an already-validated regular file up to `max_bytes`.
///
/// Rejects FIFOs, sockets, device nodes, symlinks, directories, files above
/// `max_bytes`, and I/O errors without ever blocking on special files
/// (`CODEX-W8-W2-10`).
fn read_regular_file_checked(
    validated_path: &Path,
    max_bytes: u64,
    preloaded_meta: Option<&Metadata>,
) -> Result<Vec<u8>, RegularFileReadError> {
    let owned_meta;
    let meta = match preloaded_meta {
        Some(m) => m,
        None => {
            owned_meta = match std::fs::symlink_metadata(validated_path) {
                Ok(m) => m,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    return Err(RegularFileReadError::NotFound);
                }
                Err(err) => return Err(RegularFileReadError::Io(err)),
            };
            &owned_meta
        }
    };

    if !meta.file_type().is_file() {
        return Err(RegularFileReadError::NotRegularFile);
    }
    if meta.len() > max_bytes {
        return Err(RegularFileReadError::TooLarge);
    }

    let file = match open_regular_file_non_blocking(validated_path) {
        Ok(f) => f,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(RegularFileReadError::NotFound);
        }
        Err(err) => return Err(RegularFileReadError::Io(err)),
    };
    let open_meta = file.metadata().map_err(RegularFileReadError::Io)?;
    if !open_meta.file_type().is_file() {
        return Err(RegularFileReadError::NotRegularFile);
    }
    if open_meta.len() > max_bytes {
        return Err(RegularFileReadError::TooLarge);
    }

    let mut buf = Vec::with_capacity((open_meta.len() as usize).min(64 * 1024));
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(RegularFileReadError::Io)?;
    if (buf.len() as u64) > max_bytes {
        return Err(RegularFileReadError::TooLarge);
    }
    Ok(buf)
}

fn is_link_or_reparse_point(meta: &Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }
    #[cfg(not(windows))]
    {
        false
    }
}

enum SkillMdProbe {
    Found(PathBuf, Option<Metadata>),
    NotFound,
    Skipped(RootSkipReasonDto),
}

/// Locate `SKILL.md` (preferred) or `skill.md` inside an already-validated real
/// directory without re-walking ancestors on ordinary regular files, while
/// validating any symlinked marker non-waking and rejecting non-regular files
/// (`CODEX-W8-W2-10`, `CODEX-W8-W2-18`).
fn find_skill_md_non_waking(validated_dir: &Path, root_label: &str) -> SkillMdProbe {
    for candidate_name in ["SKILL.md", "skill.md"] {
        let candidate = validated_dir.join(candidate_name);
        let candidate_str = candidate.to_string_lossy();
        if let Some(reason) = skill_identity::is_offline_or_stopped_wsl_path(&candidate_str) {
            return SkillMdProbe::Skipped(skip_reason_from_offline(
                root_label,
                Some(&candidate),
                &reason,
            ));
        }

        let meta = match std::fs::symlink_metadata(&candidate) {
            Ok(m) => m,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => {
                return SkillMdProbe::Skipped(RootSkipReasonDto {
                    root_label: root_label.to_string(),
                    path: Some(candidate_str.into_owned()),
                    kind: "unreadable_skill_marker".to_string(),
                    message: format!(
                        "Failed to inspect skill marker {}: {err}",
                        candidate.display()
                    ),
                });
            }
        };

        if !is_link_or_reparse_point(&meta) {
            if meta.file_type().is_file() {
                return SkillMdProbe::Found(candidate, Some(meta));
            }
            return SkillMdProbe::Skipped(RootSkipReasonDto {
                root_label: root_label.to_string(),
                path: Some(candidate_str.into_owned()),
                kind: "unreadable_skill_marker".to_string(),
                message: format!(
                    "Skill marker is not a regular file: {}",
                    candidate.display()
                ),
            });
        }

        match skill_identity::resolve_path_non_waking(&candidate, true, false) {
            NonWakingPathStatus::Resolved {
                resolved_path,
                is_dir: false,
                ..
            } => match std::fs::symlink_metadata(&resolved_path) {
                Ok(target_meta) if target_meta.file_type().is_file() => {
                    return SkillMdProbe::Found(resolved_path, Some(target_meta));
                }
                Ok(_) => {
                    return SkillMdProbe::Skipped(RootSkipReasonDto {
                        root_label: root_label.to_string(),
                        path: Some(candidate_str.into_owned()),
                        kind: "unreadable_skill_marker".to_string(),
                        message: format!(
                            "Symlinked skill marker does not point to a regular file: {}",
                            candidate.display()
                        ),
                    });
                }
                Err(err) => {
                    return SkillMdProbe::Skipped(RootSkipReasonDto {
                        root_label: root_label.to_string(),
                        path: Some(candidate_str.into_owned()),
                        kind: "unreadable_skill_marker".to_string(),
                        message: format!(
                            "Failed to inspect resolved skill marker {}: {err}",
                            candidate.display()
                        ),
                    });
                }
            },
            NonWakingPathStatus::Resolved { is_dir: true, .. } => {
                return SkillMdProbe::Skipped(RootSkipReasonDto {
                    root_label: root_label.to_string(),
                    path: Some(candidate_str.into_owned()),
                    kind: "unreadable_skill_marker".to_string(),
                    message: format!(
                        "Skill marker resolves to a directory, not a file: {}",
                        candidate.display()
                    ),
                });
            }
            NonWakingPathStatus::UnavailableOffline { reason } => {
                return SkillMdProbe::Skipped(skip_reason_from_offline(
                    root_label,
                    Some(&candidate),
                    &reason,
                ));
            }
            NonWakingPathStatus::HopLimitOrLoop { .. } => {
                return SkillMdProbe::Skipped(RootSkipReasonDto {
                    root_label: root_label.to_string(),
                    path: Some(candidate_str.into_owned()),
                    kind: "hop_limit_or_loop".to_string(),
                    message: format!(
                        "Symlink/junction chain exceeded hop limit or looped at {}",
                        candidate.display()
                    ),
                });
            }
            NonWakingPathStatus::Broken { .. } | NonWakingPathStatus::MissingTail { .. } => {
                return SkillMdProbe::Skipped(RootSkipReasonDto {
                    root_label: root_label.to_string(),
                    path: Some(candidate_str.into_owned()),
                    kind: "unreadable_skill_marker".to_string(),
                    message: format!(
                        "Symlinked skill marker is broken/dangling: {}",
                        candidate.display()
                    ),
                });
            }
            NonWakingPathStatus::IoError(msg) => {
                return SkillMdProbe::Skipped(RootSkipReasonDto {
                    root_label: root_label.to_string(),
                    path: Some(candidate_str.into_owned()),
                    kind: "io_error".to_string(),
                    message: msg,
                });
            }
        }
    }

    SkillMdProbe::NotFound
}

/// Read and parse `SKILL.md` frontmatter from an already-validated regular file
/// path using the process-wide `(path, mtime, size)` stat cache. Fails closed
/// (`Err`) on unreadable, oversized, or non-regular files so skills with
/// unreadable `disable-model-invocation` metadata are never counted as active
/// (`CODEX-W8-W2-10`).
fn read_frontmatter_cached(
    validated_skill_md: &Path,
    preloaded_meta: Option<&Metadata>,
) -> Result<SkillMeta, String> {
    let owned_meta;
    let meta = match preloaded_meta {
        Some(m) => m,
        None => {
            owned_meta = std::fs::symlink_metadata(validated_skill_md).map_err(|err| {
                format!(
                    "Failed to stat skill marker {}: {err}",
                    validated_skill_md.display()
                )
            })?;
            &owned_meta
        }
    };
    if !meta.file_type().is_file() {
        return Err(format!(
            "Skill marker is not a regular file: {}",
            validated_skill_md.display()
        ));
    }
    let file_len = meta.len();
    if file_len > MAX_SKILL_MD_BYTES {
        return Err(format!(
            "Skill marker exceeds {MAX_SKILL_MD_BYTES}-byte limit: {}",
            validated_skill_md.display()
        ));
    }
    let modified = meta.modified().ok();

    if modified.is_some() {
        let guard = frontmatter_cache()
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        if let Some(cached) = guard.get(validated_skill_md) {
            if cached.modified == modified && cached.file_len == file_len {
                return Ok(cached.meta.clone());
            }
        }
    }

    let buf = read_regular_file_checked(validated_skill_md, MAX_SKILL_MD_BYTES, Some(meta))
        .map_err(|err| match err {
            RegularFileReadError::NotFound => {
                format!("Skill marker disappeared: {}", validated_skill_md.display())
            }
            RegularFileReadError::NotRegularFile => format!(
                "Skill marker is not a regular file: {}",
                validated_skill_md.display()
            ),
            RegularFileReadError::TooLarge => format!(
                "Skill marker exceeds {MAX_SKILL_MD_BYTES}-byte limit: {}",
                validated_skill_md.display()
            ),
            RegularFileReadError::Io(io_err) => format!(
                "Failed to read skill marker {}: {io_err}",
                validated_skill_md.display()
            ),
        })?;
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

    Ok(parsed)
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

/// Shared precedence, collision-policy, DMI, and token-accounting input consumed
/// by BOTH [`evaluate_surface_with_snapshot`] and [`preview_surface_with_delta`]
/// (`CODEX-W8-W2-8`).
struct PrecedenceInput<'a> {
    frontmatter_name: &'a str,
    normalized_key: &'a str,
    path: &'a str,
    skill_id: Option<&'a str>,
    resolved_target_identity: Option<&'a str>,
    description_len: usize,
    disable_model_invocation: bool,
    is_vendor_tier: bool,
    is_broken: bool,
}

struct PrecedenceResolution {
    status: EffectiveEntryStatus,
    shadowed_by_path: Option<String>,
    has_name_collision: bool,
    estimated_tokens: u32,
    /// When `CollisionPolicy::NamespacedVendor` flags a vendor entry colliding
    /// with a user winner, stores the user winner's path so live evaluation can
    /// attach `InspectShadowDiff`.
    vendor_collision_user_path: Option<String>,
}

struct SharedWinner {
    entry_index: usize,
    path: String,
    skill_id: Option<String>,
    resolved_target_identity: Option<String>,
}

fn precedence_entries_are_distinct(winner: &SharedWinner, candidate: &PrecedenceInput<'_>) -> bool {
    match (&winner.skill_id, candidate.skill_id) {
        (Some(wa), Some(wb)) => return wa != wb,
        (Some(_), None) | (None, Some(_)) => return true,
        (None, None) => {}
    }
    match (
        winner.resolved_target_identity.as_deref(),
        candidate.resolved_target_identity,
    ) {
        (Some(da), Some(db)) => da != db,
        _ => winner.path != candidate.path,
    }
}

/// Single shared precedence, collision, DMI, and token-budget pass used by both
/// live surface evaluation and pure delta previews (`CODEX-W8-W2-8`).
fn resolve_precedence_and_tokens(
    items: &[PrecedenceInput<'_>],
    collision_policy: CollisionPolicy,
    honors_disable_model_invocation: bool,
    prompt_format: PromptListingFormat,
    home: Option<&Path>,
    project_root: Option<&Path>,
) -> Vec<PrecedenceResolution> {
    let mut winners: HashMap<String, SharedWinner> = HashMap::new();
    let mut out: Vec<PrecedenceResolution> = Vec::with_capacity(items.len());

    for (idx, item) in items.iter().enumerate() {
        let mut shadowed_by_path = None;
        let mut has_name_collision = false;
        let mut vendor_collision_user_path = None;

        let status = if item.is_broken {
            EffectiveEntryStatus::BrokenLink
        } else {
            let dmi_hidden = honors_disable_model_invocation && item.disable_model_invocation;
            match collision_policy {
                CollisionPolicy::FirstWinsByName => {
                    if let Some(winner) = winners.get(item.normalized_key) {
                        shadowed_by_path = Some(winner.path.clone());
                        if precedence_entries_are_distinct(winner, item) {
                            has_name_collision = true;
                        }
                        EffectiveEntryStatus::Shadowed
                    } else {
                        winners.insert(
                            item.normalized_key.to_string(),
                            SharedWinner {
                                entry_index: idx,
                                path: item.path.to_string(),
                                skill_id: item.skill_id.map(str::to_string),
                                resolved_target_identity: item
                                    .resolved_target_identity
                                    .map(str::to_string),
                            },
                        );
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
                    } else if let Some(first) = winners.get(item.normalized_key) {
                        shadowed_by_path = Some(first.path.clone());
                        if precedence_entries_are_distinct(first, item) {
                            has_name_collision = true;
                        }
                        EffectiveEntryStatus::DuplicateLoaded
                    } else {
                        winners.insert(
                            item.normalized_key.to_string(),
                            SharedWinner {
                                entry_index: idx,
                                path: item.path.to_string(),
                                skill_id: item.skill_id.map(str::to_string),
                                resolved_target_identity: item
                                    .resolved_target_identity
                                    .map(str::to_string),
                            },
                        );
                        EffectiveEntryStatus::Active
                    }
                }
                CollisionPolicy::NamespacedVendor => {
                    if !item.is_vendor_tier {
                        if let Some(winner) = winners.get(item.normalized_key) {
                            shadowed_by_path = Some(winner.path.clone());
                            if precedence_entries_are_distinct(winner, item) {
                                has_name_collision = true;
                            }
                            EffectiveEntryStatus::Shadowed
                        } else {
                            winners.insert(
                                item.normalized_key.to_string(),
                                SharedWinner {
                                    entry_index: idx,
                                    path: item.path.to_string(),
                                    skill_id: item.skill_id.map(str::to_string),
                                    resolved_target_identity: item
                                        .resolved_target_identity
                                        .map(str::to_string),
                                },
                            );
                            if dmi_hidden {
                                EffectiveEntryStatus::HiddenDmi
                            } else {
                                EffectiveEntryStatus::Active
                            }
                        }
                    } else {
                        if let Some(user_winner) = winners.get(item.normalized_key) {
                            has_name_collision = true;
                            out[user_winner.entry_index].has_name_collision = true;
                            vendor_collision_user_path = Some(user_winner.path.clone());
                        }
                        if dmi_hidden {
                            EffectiveEntryStatus::HiddenDmi
                        } else {
                            EffectiveEntryStatus::Active
                        }
                    }
                }
            }
        };

        let estimated_tokens = if matches!(
            status,
            EffectiveEntryStatus::Active | EffectiveEntryStatus::DuplicateLoaded
        ) {
            estimate_tokens_from_lengths(
                prompt_format,
                item.frontmatter_name,
                item.description_len,
                item.path,
                home,
                project_root,
            )
        } else {
            0
        };

        out.push(PrecedenceResolution {
            status,
            shadowed_by_path,
            has_name_collision,
            estimated_tokens,
            vendor_collision_user_path,
        });
    }

    out
}

fn cmp_depth_first_relative_path(a: &str, b: &str) -> std::cmp::Ordering {
    let norm_a = target_registry::normalize_relative_path(a);
    let norm_b = target_registry::normalize_relative_path(b);
    let mut segs_a = norm_a.split('/').filter(|s| !s.is_empty());
    let mut segs_b = norm_b.split('/').filter(|s| !s.is_empty());
    loop {
        match (segs_a.next(), segs_b.next()) {
            (Some(sa), Some(sb)) => {
                let ord = sa.cmp(sb);
                if ord != std::cmp::Ordering::Equal {
                    return ord;
                }
            }
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (Some(_), None) => return std::cmp::Ordering::Greater,
            (None, None) => return std::cmp::Ordering::Equal,
        }
    }
}

/// Pure in-memory Track 2 simulation seam: preview how adding/removing skill
/// deployments affects token load, shadowing, duplicates, and name collisions
/// on a previously evaluated surface report.
pub fn preview_surface_with_delta(
    base: &EffectiveLoadReportDto,
    delta: &EffectiveLoadSimulationInput,
) -> Result<EffectiveLoadDeltaDto, AppError> {
    let home = effective_home_dir();
    let project_root = base
        .project_root_path
        .as_deref()
        .map(PathBuf::from)
        .or_else(|| infer_project_root_from_roots(&base.roots));

    // Preserve the exact baseline discovery order from `base.entries` so an
    // empty delta is strictly invariant (`CODEX-W8-W2-8`).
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
            resolved_target_identity: entry.resolved_target_identity.clone(),
            description_len: entry.description_len,
            disable_model_invocation: entry.disable_model_invocation,
        })
        .collect();

    for removal in &delta.removals {
        let needle = removal.slug_or_skill_id.trim();
        if needle.is_empty() {
            continue;
        }
        let norm_needle = target_registry::normalize_relative_path(needle);
        let needle_has_sep = norm_needle.contains('/');
        working.retain(|entry| {
            let target_matches = removal
                .target_id
                .as_deref()
                .is_none_or(|tid| entry.target_id.as_deref() == Some(tid));
            if !target_matches {
                return true;
            }
            let id_matches = entry.skill_id.as_deref() == Some(needle);
            let rel_matches =
                target_registry::normalize_relative_path(&entry.relative_path) == norm_needle;
            // Match strictly by skill_id, exact normalized relative_path, or
            // folder slug — NEVER by frontmatter `normalized_key` so removing
            // one colliding sibling never deletes its sibling (`AGY-W8-W2-10`,
            // `CODEX-W8-W2-8`).
            let slug_matches = !needle_has_sep && entry.slug == needle;
            !(id_matches || rel_matches || slug_matches)
        });
    }

    for addition in &delta.additions {
        let raw_slot = addition.slug.trim();
        if raw_slot.is_empty() {
            return Err(AppError::invalid_input(
                "Simulated skill addition must have a non-empty slug",
            ));
        }
        let Some(matched_root) = find_root_for_simulation(&base.roots, addition) else {
            continue;
        };
        let norm_rel = target_registry::normalize_relative_path(raw_slot);
        let leaf_slug = skill_identity::folder_slug_from_path(&norm_rel, &norm_rel);
        let fm_name = addition
            .frontmatter_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&leaf_slug)
            .to_string();
        let normalized_key = skill_identity::normalize_identity_key(&fm_name);
        let sim_path = match matched_root.path.as_deref() {
            Some(root_p) if !root_p.trim().is_empty() => {
                safety::join_rel_segments(Path::new(root_p), &norm_rel)
                    .to_string_lossy()
                    .to_string()
            }
            _ => norm_rel.clone(),
        };

        // Replace an existing entry occupying the same relative slot (or same
        // skill_id) in the same root.
        working.retain(|entry| {
            !(entry.source_root_rank == matched_root.rank
                && (target_registry::normalize_relative_path(&entry.relative_path) == norm_rel
                    || (addition.skill_id.is_some() && entry.skill_id == addition.skill_id)))
        });

        let new_entry = SimulatedEntry {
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
            slug: leaf_slug,
            relative_path: norm_rel,
            frontmatter_name: fm_name,
            normalized_key,
            path: sim_path,
            resolved_target_identity: None,
            description_len: addition.description_len,
            disable_model_invocation: addition.disable_model_invocation,
        };

        // Insert into the exact depth-first relative-path slot of `matched_root`
        // without reordering any baseline entries relative to each other.
        let insert_pos = working
            .iter()
            .position(|existing| {
                existing.source_root_rank > new_entry.source_root_rank
                    || (existing.source_root_rank == new_entry.source_root_rank
                        && cmp_depth_first_relative_path(
                            &existing.relative_path,
                            &new_entry.relative_path,
                        )
                        .is_gt())
            })
            .unwrap_or(working.len());
        working.insert(insert_pos, new_entry);
    }

    let inputs: Vec<PrecedenceInput<'_>> = working
        .iter()
        .map(|entry| PrecedenceInput {
            frontmatter_name: &entry.frontmatter_name,
            normalized_key: &entry.normalized_key,
            path: &entry.path,
            skill_id: entry.skill_id.as_deref(),
            resolved_target_identity: entry.resolved_target_identity.as_deref(),
            description_len: entry.description_len,
            disable_model_invocation: entry.disable_model_invocation,
            is_vendor_tier: entry.is_vendor_tier,
            is_broken: false,
        })
        .collect();

    let resolutions = resolve_precedence_and_tokens(
        &inputs,
        base.collision_policy,
        base.honors_disable_model_invocation,
        base.prompt_format,
        home.as_deref(),
        project_root.as_deref(),
    );

    let after_tokens: u32 = resolutions
        .iter()
        .fold(0u32, |acc, r| acc.saturating_add(r.estimated_tokens));

    let mut newly_active = Vec::new();
    let mut newly_shadowed = Vec::new();
    let mut newly_unshadowed = Vec::new();
    let mut new_duplicates = Vec::new();
    let mut new_name_collisions = Vec::new();

    for (entry, res) in working.iter().zip(resolutions.iter()) {
        let change = SimulatedEntryChangeDto {
            frontmatter_name: entry.frontmatter_name.clone(),
            normalized_key: entry.normalized_key.clone(),
            slug: entry.slug.clone(),
            path: entry.path.clone(),
            target_id: entry.target_id.clone(),
            skill_id: entry.skill_id.clone(),
            estimated_tokens: res.estimated_tokens,
        };
        let is_active = res.status == EffectiveEntryStatus::Active;
        let is_shadowed = res.status == EffectiveEntryStatus::Shadowed;
        let is_duplicate = res.status == EffectiveEntryStatus::DuplicateLoaded;

        // A `DuplicateLoaded -> Active` promotion was already active in the
        // prompt before the delta and must not be reported as `newly_active`
        // (`AGY-W8-W2-10`).
        if is_active && !entry.was_active && !entry.was_duplicate {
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
        if res.has_name_collision && !entry.had_collision {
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
    resolved_target_identity: Option<String>,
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

fn format_resolved_target_identity(
    resolved_dir_id: Option<PhysicalEntryId>,
    resolved_dir: Option<&Path>,
) -> Option<String> {
    if let Some((vol, idx)) = resolved_dir_id {
        return Some(format!("phys:{vol:016x}:{idx:016x}"));
    }
    resolved_dir.map(|dir| target_registry::normalize_platform_dir_key(&dir.to_string_lossy()))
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
    phys_id: Option<PhysicalEntryId>,
    resolved_target_identity: Option<String>,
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

    // Deduplicate identical physical directory entries (including broken links
    // and overlapping recursive user/vendor roots such as `~/.claude/skills/synced`)
    // in O(1) via `PhysicalEntryId`, without collapsing distinct symlinks in
    // separate roots that happen to point at the same central library skill
    // (`AGY-W8-W2-7`, `CODEX-W8-W2-18`). Skip OS file-ID queries when every
    // entry came from a single root's already-deduplicated walk.
    let first_rank = raw_entries.first().map(|e| e.source_root_rank);
    let needs_cross_root_dedup = raw_entries
        .iter()
        .any(|e| Some(e.source_root_rank) != first_rank);

    let deduped_entries: Vec<RawDiscoveredEntry> = if needs_cross_root_dedup {
        let mut deduped = Vec::with_capacity(raw_entries.len());
        let mut seen_physical = PhysicalEntryTracker::new();
        let mut parent_memo: HashMap<PathBuf, String> = HashMap::new();
        for entry in raw_entries {
            let entry_path = Path::new(&entry.path);
            let phys_id = entry
                .phys_id
                .or_else(|| skill_identity::physical_entry_id_under_validated_parent(entry_path));
            if !seen_physical.insert(phys_id, entry_path, &mut parent_memo) {
                continue;
            }
            deduped.push(entry);
        }
        deduped
    } else {
        raw_entries
    };

    // Apply the shared precedence, collision-policy, DMI, and token-budget pass.
    let precedence_inputs: Vec<PrecedenceInput<'_>> = deduped_entries
        .iter()
        .map(|raw| PrecedenceInput {
            frontmatter_name: &raw.frontmatter_name,
            normalized_key: &raw.normalized_key,
            path: &raw.path,
            skill_id: raw.skill_id.as_deref(),
            resolved_target_identity: raw.resolved_target_identity.as_deref(),
            description_len: raw.description_len,
            disable_model_invocation: raw.disable_model_invocation,
            is_vendor_tier: raw.is_vendor_tier,
            is_broken: raw.is_broken,
        })
        .collect();
    let resolutions = resolve_precedence_and_tokens(
        &precedence_inputs,
        surface.collision_policy,
        surface.honors_disable_model_invocation,
        surface.prompt_format,
        snapshot.effective_home.as_deref(),
        project_root,
    );

    let mut entries: Vec<EffectiveSkillEntryDto> = Vec::with_capacity(deduped_entries.len());
    let mut counts = EffectiveLoadCountsDto::default();
    let mut user_roots_tokens: u32 = 0;
    let mut vendor_tiers_tokens: u32 = 0;

    for (mut raw, res) in deduped_entries.into_iter().zip(resolutions.into_iter()) {
        if raw.is_vendor_tier {
            counts.vendor_tier_entries += 1;
        }
        if raw.is_foreign_replaced {
            counts.foreign_replaced += 1;
        }

        let mut remediations = std::mem::take(&mut raw.extra_remediations);
        match res.status {
            EffectiveEntryStatus::Active => counts.active_visible += 1,
            EffectiveEntryStatus::HiddenDmi => counts.hidden_dmi += 1,
            EffectiveEntryStatus::Shadowed => counts.shadowed += 1,
            EffectiveEntryStatus::DuplicateLoaded => counts.duplicate_loaded += 1,
            EffectiveEntryStatus::BrokenLink => counts.broken_links += 1,
            EffectiveEntryStatus::ForeignReplaced => {}
        }

        if let Some(ref winner_path) = res.shadowed_by_path {
            if res.has_name_collision {
                counts.name_collisions += 1;
            }
            push_shadow_remediations(&mut remediations, winner_path, &raw);
        } else if let Some(ref user_winner_path) = res.vendor_collision_user_path {
            if res.has_name_collision {
                counts.name_collisions += 1;
            }
            push_unique_remediation(
                &mut remediations,
                EffectiveLoadActionHint::InspectShadowDiff {
                    winner_path: user_winner_path.clone(),
                    shadowed_path: raw.path.clone(),
                },
            );
        }

        if let Some(ref skill_id) = raw.skill_id {
            push_unique_remediation(
                &mut remediations,
                EffectiveLoadActionHint::OpenSkillDetail {
                    skill_id: skill_id.clone(),
                },
            );
        }

        if raw.is_vendor_tier {
            vendor_tiers_tokens = vendor_tiers_tokens.saturating_add(res.estimated_tokens);
        } else {
            user_roots_tokens = user_roots_tokens.saturating_add(res.estimated_tokens);
        }

        if let Some(root_summary) = roots_summary.get_mut(raw.source_root_rank) {
            root_summary.total_entries += 1;
            root_summary.estimated_tokens =
                root_summary.estimated_tokens.saturating_add(res.estimated_tokens);
            match res.status {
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
            status: res.status,
            shadowed_by_path: res.shadowed_by_path,
            ownership_class: raw.ownership_class,
            owner_hint: raw.owner_hint,
            description_len: raw.description_len,
            disable_model_invocation: raw.disable_model_invocation,
            estimated_tokens: res.estimated_tokens,
            is_vendor_tier: raw.is_vendor_tier,
            is_foreign_replaced: raw.is_foreign_replaced,
            has_name_collision: res.has_name_collision,
            resolved_target_identity: raw.resolved_target_identity,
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
        project_root_path: snapshot.project.as_ref().map(|p| p.path.clone()),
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

/// Surface-format-aware token estimation delegating directly to the canonical
/// estimator in [`agent_surfaces`] (`AGY-W8-W2-11`, `CODEX-W8-W2-11`):
/// - `NameDescPath`: `ceil((name_chars + desc_chars + path_chars + 12) / 4)`
/// - `CompactNamePath`: `ceil((name_chars + compact_path_chars + 8) / 4)`
pub fn estimate_tokens_from_lengths(
    format: PromptListingFormat,
    name: &str,
    description_chars: usize,
    path: &str,
    home: Option<&Path>,
    project_root: Option<&Path>,
) -> u32 {
    let name_chars = name.trim().chars().count();
    let display_path_chars = match format {
        PromptListingFormat::NameDescPath => path.trim().chars().count(),
        PromptListingFormat::CompactNamePath => {
            compact_display_path(path, home, project_root).chars().count()
        }
    };
    agent_surfaces::estimate_entry_listing_tokens_from_char_counts(
        format,
        name_chars,
        description_chars,
        display_path_chars,
    )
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
    match skill_identity::resolve_path_non_waking(path, true, true) {
        NonWakingPathStatus::Resolved {
            resolved_path,
            is_dir: false,
            ..
        } => match read_regular_file_checked(&resolved_path, max_bytes, None) {
            Ok(buf) => SafeFileRead::Content(String::from_utf8_lossy(&buf).into_owned()),
            Err(RegularFileReadError::NotFound) => SafeFileRead::NotFound,
            Err(RegularFileReadError::NotRegularFile) => {
                SafeFileRead::Skipped(RootSkipReasonDto {
                    root_label: root_label.to_string(),
                    path: Some(path.to_string_lossy().to_string()),
                    kind: "not_a_regular_file".to_string(),
                    message: format!("Config path is not a regular file: {}", path.display()),
                })
            }
            Err(RegularFileReadError::TooLarge) => SafeFileRead::Skipped(RootSkipReasonDto {
                root_label: root_label.to_string(),
                path: Some(path.to_string_lossy().to_string()),
                kind: "config_parse_error".to_string(),
                message: format!(
                    "Config file exceeds {max_bytes}-byte limit: {}",
                    path.display()
                ),
            }),
            Err(RegularFileReadError::Io(err)) => SafeFileRead::Skipped(RootSkipReasonDto {
                root_label: root_label.to_string(),
                path: Some(path.to_string_lossy().to_string()),
                kind: "io_error".to_string(),
                message: format!("Failed to read {}: {err}", path.display()),
            }),
        },
        NonWakingPathStatus::Resolved { is_dir: true, .. } => {
            SafeFileRead::Skipped(RootSkipReasonDto {
                root_label: root_label.to_string(),
                path: Some(path.to_string_lossy().to_string()),
                kind: "not_a_regular_file".to_string(),
                message: format!("Config path is a directory, not a file: {}", path.display()),
            })
        }
        NonWakingPathStatus::MissingTail { .. } => SafeFileRead::NotFound,
        NonWakingPathStatus::Broken { .. } => SafeFileRead::Skipped(RootSkipReasonDto {
            root_label: root_label.to_string(),
            path: Some(path.to_string_lossy().to_string()),
            kind: "root_broken".to_string(),
            message: format!("Config symlink is broken/dangling: {}", path.display()),
        }),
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
    let root_read_ok = scan_user_dir_non_waking(
        &validated_root,
        &validated_root,
        recursive,
        0,
        &read_root.label,
        &mut visited_dirs,
        incomplete_roots,
        &mut discovered_disk,
    );
    if !root_read_ok {
        root_dto.available = false;
        if root_dto.skip_reason.is_none() {
            root_dto.skip_reason = incomplete_roots.last().cloned();
        }
        return;
    }

    // Build an O(D + E) per-root index once per evaluated root so every
    // discovered skill matches exact placements in O(1) and only probes
    // physical IDs lazily for potential case aliases (`CODEX-W8-W2-18`,
    // `CODEX-W8-W2-5`).
    let mut row_index = RootRowIndex::build(
        &validated_root,
        &root_deployments,
        &root_target_entries,
        case_insensitive,
    );
    let validated_root_str = validated_root.to_string_lossy().to_string();
    let mut matched_deployment_ids: HashSet<String> = HashSet::new();

    for candidate in discovered_disk {
        let mut candidate_phys_cache: Option<Option<PhysicalEntryId>> =
            candidate.phys_id.map(Some);
        let matched_dep = row_index.find_matching_deployment(
            &candidate.entry_path,
            &candidate.relative_path,
            &mut candidate_phys_cache,
            primary_target_id.as_deref(),
        );
        let matched_te = row_index.find_matching_target_entry(
            &candidate.entry_path,
            &candidate.relative_path,
            &mut candidate_phys_cache,
        );
        let candidate_phys_id = candidate_phys_cache.flatten();
        if let Some((dep, _)) = matched_dep {
            matched_deployment_ids.insert(dep.id.clone());
        }

        if candidate.is_broken {
            let mut extra_remediations = Vec::new();
            let entry_target_id = matched_dep
                .map(|(dep, _)| dep.target_id.clone())
                .or_else(|| matched_te.map(|te| te.target_id.clone()))
                .or_else(|| primary_target_id.clone());

            if let Some((dep, _)) = matched_dep {
                // Managed broken deployments cannot be removed via
                // `remove_broken_link_entry` — offer Forget + Relink only
                // (`AGY-W8-W2-7`, `CODEX-W8-W2-15`).
                extra_remediations.push(EffectiveLoadActionHint::ForgetDeploymentDbOnly {
                    deployment_id: dep.id.clone(),
                    target_id: dep.target_id.clone(),
                });
                extra_remediations.push(EffectiveLoadActionHint::RelinkDeployment {
                    deployment_id: dep.id.clone(),
                    skill_id: dep.skill_id.clone(),
                    target_id: dep.target_id.clone(),
                });
            } else if let Some(ref tid) = entry_target_id {
                if let Some(te) = matched_te.filter(|te| te.ownership_class == OwnershipClass::BrokenLink) {
                    extra_remediations.push(EffectiveLoadActionHint::RemoveBrokenLink {
                        target_id: te.target_id.clone(),
                        entry_id: te.id.clone(),
                        path: candidate.entry_path.to_string_lossy().to_string(),
                    });
                } else {
                    extra_remediations.push(EffectiveLoadActionHint::ScanTarget {
                        target_id: tid.clone(),
                        target_label: read_root.label.clone(),
                    });
                }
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
                phys_id: candidate_phys_id,
                resolved_target_identity: None,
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
        let meta = match read_frontmatter_cached(skill_md_path, candidate.skill_md_meta.as_ref()) {
            Ok(meta) => meta,
            Err(msg) => {
                // Fail closed: withhold skills whose SKILL.md could not be
                // read so `disable-model-invocation` is never misreported
                // (`CODEX-W8-W2-10`).
                incomplete_roots.push(RootSkipReasonDto {
                    root_label: read_root.label.clone(),
                    path: Some(skill_md_path.to_string_lossy().to_string()),
                    kind: "unreadable_skill_marker".to_string(),
                    message: msg,
                });
                continue;
            }
        };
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
            let needs_classifier = may_match_special_unmanaged_ownership(
                candidate.is_link,
                bundled_manifest.is_some(),
                hub_lock.is_some(),
                &validated_root_str,
                &candidate.relative_path,
                &slug,
                meta.name.as_deref(),
            );
            if needs_classifier {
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
                    }
                }
            }

            if ownership_class.is_none() {
                if let Some(te) = matched_te {
                    ownership_class = Some(te.ownership_class);
                    owner_hint = te.owner_hint.clone();
                } else if !is_foreign_replaced {
                    ownership_class = Some(OwnershipClass::AgentAuthored);
                }
            }

            if is_vendor_owned_classification(ownership_class, owner_hint.as_deref()) {
                is_vendor_tier = true;
            }
        }

        if is_vendor_tier && !include_vendor_tiers {
            continue;
        }

        let resolved_target_identity = format_resolved_target_identity(
            candidate.resolved_dir_id.or(candidate_phys_id),
            candidate.resolved_dir.as_deref(),
        );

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
            phys_id: candidate_phys_id,
            resolved_target_identity,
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
        let phys_id = skill_identity::physical_entry_id_under_validated_parent(&resolved_path);
        // Tracked deployments are remediated via Forget + Relink, never
        // `RemoveBrokenLink` (`AGY-W8-W2-7`, `CODEX-W8-W2-15`).
        let extra_remediations = vec![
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
            phys_id,
            resolved_target_identity: None,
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

fn is_vendor_owned_classification(
    ownership_class: Option<OwnershipClass>,
    owner_hint: Option<&str>,
) -> bool {
    ownership_class == Some(OwnershipClass::VendorBundled)
        || matches!(
            owner_hint,
            Some(ownership_classifier::OWNER_HINT_CLAUDE_SYNCED)
                | Some(ownership_classifier::OWNER_HINT_CODEX_SYSTEM)
        )
}

/// Fast lexical pre-filter matching the exact conditions under which
/// `ownership_classifier::classify_unmanaged_entry` can return a non-`None`
/// classification, skipping redundant ancestor walks on ordinary unmanaged
/// skill directories (`CODEX-W8-W2-18`).
fn may_match_special_unmanaged_ownership(
    is_link: bool,
    has_bundled_manifest: bool,
    has_hub_lock: bool,
    target_root_str: &str,
    relative_path: &str,
    slug: &str,
    frontmatter_name: Option<&str>,
) -> bool {
    if is_link || has_bundled_manifest || has_hub_lock {
        return true;
    }
    let norm_rel = target_registry::normalize_relative_path(relative_path);
    if norm_rel == ".system"
        || norm_rel.starts_with(".system/")
        || norm_rel == "synced"
        || norm_rel.starts_with("synced/")
    {
        return true;
    }
    let root_lower = target_root_str.replace('\\', "/").to_ascii_lowercase();
    if root_lower.ends_with("/.system") || root_lower.ends_with("/synced") {
        return true;
    }
    let slug_lower = slug.to_ascii_lowercase();
    if slug_lower.starts_with("orca-")
        || slug_lower == "orchestration"
        || slug_lower.contains("hindsight")
    {
        return true;
    }
    if let Some(fm) = frontmatter_name {
        if fm.to_ascii_lowercase().contains("hindsight") {
            return true;
        }
    }
    false
}

struct DiskSkillCandidate {
    relative_path: String,
    entry_path: PathBuf,
    phys_id: Option<PhysicalEntryId>,
    resolved_dir: Option<PathBuf>,
    resolved_dir_id: Option<PhysicalEntryId>,
    skill_md_path: Option<PathBuf>,
    skill_md_meta: Option<Metadata>,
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
) -> bool {
    if depth > MAX_RECURSIVE_SCAN_DEPTH {
        return true;
    }
    let dir_key = if depth == 0 {
        dir.to_path_buf()
    } else {
        match skill_identity::canonicalize_dir_non_waking(dir) {
            Some(canon) => canon,
            None => dir.to_path_buf(),
        }
    };
    if !visited_dirs.insert(dir_key) {
        return true;
    }

    let read_entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) => {
            incomplete_roots.push(RootSkipReasonDto {
                root_label: root_label.to_string(),
                path: Some(dir.to_string_lossy().to_string()),
                kind: "io_error".to_string(),
                message: format!("Failed to enumerate directory {}: {err}", dir.display()),
            });
            return false;
        }
    };

    let mut children: Vec<(String, PathBuf)> = Vec::new();
    for entry_res in read_entries {
        match entry_res {
            Ok(entry) => {
                children.push((entry.file_name().to_string_lossy().to_string(), entry.path()));
            }
            Err(err) => {
                incomplete_roots.push(RootSkipReasonDto {
                    root_label: root_label.to_string(),
                    path: Some(dir.to_string_lossy().to_string()),
                    kind: "io_error".to_string(),
                    message: format!("Failed to read directory entry under {}: {err}", dir.display()),
                });
            }
        }
    }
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

        let path_str = path.to_string_lossy();
        if let Some(reason) = skill_identity::is_offline_or_stopped_wsl_path(&path_str) {
            incomplete_roots.push(skip_reason_from_offline(root_label, Some(&path), &reason));
            continue;
        }

        // `dir` is already validated non-waking, so a single `symlink_metadata`
        // call classifies direct non-link children without re-walking ancestors
        // from filesystem root (`CODEX-W8-W2-18`).
        let child_meta = match std::fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => {
                incomplete_roots.push(RootSkipReasonDto {
                    root_label: root_label.to_string(),
                    path: Some(path_str.into_owned()),
                    kind: "io_error".to_string(),
                    message: format!("Failed to inspect {}: {err}", path.display()),
                });
                continue;
            }
        };

        if is_link_or_reparse_point(&child_meta) {
            match skill_identity::resolve_path_non_waking(&path, false, false) {
                NonWakingPathStatus::UnavailableOffline { reason } => {
                    incomplete_roots.push(skip_reason_from_offline(
                        root_label,
                        Some(&path),
                        &reason,
                    ));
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
                    if matches!(entry_kind, EntryKind::Symlink | EntryKind::Junction) {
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
                        inspect_plain_dir_candidate(
                            root,
                            &path,
                            &resolved_path,
                            rel_path,
                            recursive,
                            depth,
                            root_label,
                            visited_dirs,
                            incomplete_roots,
                            out,
                        );
                    }
                }
                NonWakingPathStatus::Broken { .. } | NonWakingPathStatus::MissingTail { .. } => {}
            }
        } else if child_meta.file_type().is_dir() {
            inspect_plain_dir_candidate(
                root,
                &path,
                &path,
                rel_path,
                recursive,
                depth,
                root_label,
                visited_dirs,
                incomplete_roots,
                out,
            );
        }
    }

    true
}

#[allow(clippy::too_many_arguments)]
fn inspect_plain_dir_candidate(
    root: &Path,
    entry_path: &Path,
    resolved_path: &Path,
    rel_path: String,
    recursive: bool,
    depth: usize,
    root_label: &str,
    visited_dirs: &mut HashSet<PathBuf>,
    incomplete_roots: &mut Vec<RootSkipReasonDto>,
    out: &mut Vec<DiskSkillCandidate>,
) {
    let has_skill = match find_skill_md_non_waking(resolved_path, root_label) {
        SkillMdProbe::Found(skill_md, skill_md_meta) => {
            // Defer `PhysicalEntryId` handle acquisition until a folded-path
            // candidate or multi-root dedup actually requires it (`CODEX-W8-W2-18`).
            out.push(DiskSkillCandidate {
                relative_path: rel_path,
                entry_path: entry_path.to_path_buf(),
                phys_id: None,
                resolved_dir: Some(resolved_path.to_path_buf()),
                resolved_dir_id: None,
                skill_md_path: Some(skill_md),
                skill_md_meta,
                is_link: false,
                link_target: None,
                is_broken: false,
            });
            true
        }
        SkillMdProbe::Skipped(reason) => {
            incomplete_roots.push(reason);
            // Withhold from recursion too: a broken/unreadable SKILL.md marks
            // this directory as a skill slot, not a category container.
            true
        }
        SkillMdProbe::NotFound => false,
    };

    if recursive {
        if has_skill {
            // Skill directories can carry nested `subskills/*`
            // (e.g. `design-taste-frontend/subskills/*` on Codex).
            let subskills_dir = resolved_path.join("subskills");
            if let Ok(meta) = std::fs::symlink_metadata(&subskills_dir) {
                if !is_link_or_reparse_point(&meta) && meta.file_type().is_dir() {
                    let _ = scan_user_dir_non_waking(
                        root,
                        &subskills_dir,
                        true,
                        depth + 1,
                        root_label,
                        visited_dirs,
                        incomplete_roots,
                        out,
                    );
                }
            }
        } else {
            let _ = scan_user_dir_non_waking(
                root,
                resolved_path,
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
    let link_phys_id = skill_identity::physical_entry_id_under_validated_parent(validated_link_path);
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
                phys_id: link_phys_id,
                resolved_dir: None,
                resolved_dir_id: None,
                skill_md_path: None,
                skill_md_meta: None,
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
                phys_id: link_phys_id,
                resolved_dir: None,
                resolved_dir_id: None,
                skill_md_path: None,
                skill_md_meta: None,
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
                SkillMdProbe::Found(skill_md, skill_md_meta) => {
                    let resolved_dir_id =
                        skill_identity::physical_dir_id_validated(&resolved_path);
                    out.push(DiskSkillCandidate {
                        relative_path: rel_path.to_string(),
                        entry_path: entry_path.to_path_buf(),
                        phys_id: link_phys_id,
                        resolved_dir: Some(resolved_path.clone()),
                        resolved_dir_id,
                        skill_md_path: Some(skill_md),
                        skill_md_meta,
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

    let entries = match std::fs::read_dir(&valid_subskills) {
        Ok(entries) => entries,
        Err(err) => {
            incomplete_roots.push(RootSkipReasonDto {
                root_label: root_label.to_string(),
                path: Some(valid_subskills.to_string_lossy().to_string()),
                kind: "io_error".to_string(),
                message: format!(
                    "Failed to enumerate subskills directory {}: {err}",
                    valid_subskills.display()
                ),
            });
            return;
        }
    };
    let mut children: Vec<(String, PathBuf)> = Vec::new();
    for entry_res in entries {
        match entry_res {
            Ok(entry) => {
                children.push((entry.file_name().to_string_lossy().to_string(), entry.path()));
            }
            Err(err) => {
                incomplete_roots.push(RootSkipReasonDto {
                    root_label: root_label.to_string(),
                    path: Some(valid_subskills.to_string_lossy().to_string()),
                    kind: "io_error".to_string(),
                    message: format!(
                        "Failed to read subskills entry under {}: {err}",
                        valid_subskills.display()
                    ),
                });
            }
        }
    }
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
            SkillMdProbe::Found(skill_md, skill_md_meta) => {
                let logical_entry_path = link_entry_path.join("subskills").join(&name);
                let rel_path = match logical_entry_path.strip_prefix(root) {
                    Ok(rel) => target_registry::normalize_relative_path(&rel.to_string_lossy()),
                    Err(_) => continue,
                };
                let child_id = skill_identity::physical_dir_id_validated(&valid_child);
                out.push(DiskSkillCandidate {
                    relative_path: rel_path,
                    entry_path: logical_entry_path,
                    phys_id: child_id,
                    resolved_dir: Some(valid_child),
                    resolved_dir_id: child_id,
                    skill_md_path: Some(skill_md),
                    skill_md_meta,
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

/// Exact case-preserving lexical comparison for two paths already known to live
/// under the same evaluated root (used only to avoid an extra physical-ID query
/// when exact spellings are byte-identical).
fn paths_lexically_exact_same(a: &Path, b: &Path) -> bool {
    let sa = a.to_string_lossy().replace('\\', "/");
    let sb = b.to_string_lossy().replace('\\', "/");
    sa.trim_end_matches('/') == sb.trim_end_matches('/')
}

/// O(N) per-root index over a root's registered `deployments` and
/// `target_entries`, supporting O(1) exact-relative lookup plus lazy-cached
/// confirmed `PhysicalEntryId` verification for potential case aliases
/// (`CODEX-W8-W2-18`, `CODEX-W8-W2-5`).
struct RootRowIndex<'a> {
    validated_root: &'a Path,
    case_insensitive: bool,
    deployments: &'a [(&'a DeploymentRecord, PathBuf)],
    dep_phys_cache: Vec<Option<Option<PhysicalEntryId>>>,
    dep_exact: HashMap<String, Vec<usize>>,
    dep_folded: HashMap<String, Vec<usize>>,
    target_entries: &'a [&'a TargetEntryRecord],
    te_phys_cache: Vec<Option<Option<PhysicalEntryId>>>,
    te_exact: HashMap<String, Vec<usize>>,
    te_folded: HashMap<String, Vec<usize>>,
}

impl<'a> RootRowIndex<'a> {
    fn build(
        validated_root: &'a Path,
        deployments: &'a [(&'a DeploymentRecord, PathBuf)],
        target_entries: &'a [&'a TargetEntryRecord],
        case_insensitive: bool,
    ) -> Self {
        let mut dep_exact: HashMap<String, Vec<usize>> = HashMap::with_capacity(deployments.len());
        let mut dep_folded: HashMap<String, Vec<usize>> = HashMap::with_capacity(deployments.len());
        for (idx, (dep, _)) in deployments.iter().enumerate() {
            let norm = target_registry::normalize_relative_path(&dep.relative_path);
            let folded = target_registry::fold_relative_path_for_fs(&norm, case_insensitive);
            dep_exact.entry(norm).or_default().push(idx);
            dep_folded.entry(folded).or_default().push(idx);
        }

        let mut te_exact: HashMap<String, Vec<usize>> =
            HashMap::with_capacity(target_entries.len());
        let mut te_folded: HashMap<String, Vec<usize>> =
            HashMap::with_capacity(target_entries.len());
        for (idx, te) in target_entries.iter().enumerate() {
            let norm = target_registry::normalize_relative_path(&te.relative_path);
            let folded = target_registry::fold_relative_path_for_fs(&norm, case_insensitive);
            te_exact.entry(norm).or_default().push(idx);
            te_folded.entry(folded).or_default().push(idx);
        }

        Self {
            validated_root,
            case_insensitive,
            deployments,
            dep_phys_cache: vec![None; deployments.len()],
            dep_exact,
            dep_folded,
            target_entries,
            te_phys_cache: vec![None; target_entries.len()],
            te_exact,
            te_folded,
        }
    }

    fn dep_phys_id(&mut self, idx: usize) -> Option<PhysicalEntryId> {
        if let Some(cached) = self.dep_phys_cache[idx] {
            return cached;
        }
        let dep_path = &self.deployments[idx].1;
        let resolved = if dep_path.starts_with(self.validated_root) {
            skill_identity::physical_entry_id_under_validated_parent(dep_path)
        } else {
            skill_identity::physical_entry_id_non_waking(dep_path)
        };
        self.dep_phys_cache[idx] = Some(resolved);
        resolved
    }

    fn te_phys_id(&mut self, idx: usize) -> Option<PhysicalEntryId> {
        if let Some(cached) = self.te_phys_cache[idx] {
            return cached;
        }
        let te_path = Path::new(&self.target_entries[idx].found_path);
        let resolved = if te_path.starts_with(self.validated_root) {
            skill_identity::physical_entry_id_under_validated_parent(te_path)
        } else {
            skill_identity::physical_entry_id_non_waking(te_path)
        };
        self.te_phys_cache[idx] = Some(resolved);
        resolved
    }

    fn candidate_phys_id(
        entry_path: &Path,
        cache: &mut Option<Option<PhysicalEntryId>>,
    ) -> Option<PhysicalEntryId> {
        if let Some(cached) = *cache {
            return cached;
        }
        let resolved = skill_identity::physical_entry_id_under_validated_parent(entry_path);
        *cache = Some(resolved);
        resolved
    }

    fn find_matching_deployment(
        &mut self,
        entry_path: &Path,
        relative_path: &str,
        candidate_phys_cache: &mut Option<Option<PhysicalEntryId>>,
        primary_target_id: Option<&str>,
    ) -> Option<&'a (&'a DeploymentRecord, PathBuf)> {
        let norm_rel = target_registry::normalize_relative_path(relative_path);

        // 1. Exact relative-path match first.
        if let Some(indices) = self.dep_exact.get(&norm_rel).cloned() {
            let mut best: Option<usize> = None;
            for idx in indices {
                let (dep, dep_path) = &self.deployments[idx];
                let confirmed = paths_lexically_exact_same(entry_path, dep_path) || {
                    let cand_id = Self::candidate_phys_id(entry_path, candidate_phys_cache);
                    match (cand_id, self.dep_phys_id(idx)) {
                        (Some(a), Some(b)) => a == b,
                        (None, None) => {
                            skill_identity::same_physical_entry_non_waking(entry_path, dep_path)
                        }
                        _ => false,
                    }
                };
                if !confirmed {
                    continue;
                }
                if primary_target_id.is_some_and(|pid| dep.target_id == pid) {
                    return Some(&self.deployments[idx]);
                }
                if best.is_none() {
                    best = Some(idx);
                }
            }
            if let Some(idx) = best {
                return Some(&self.deployments[idx]);
            }
        }

        // 2. Folded relative-path narrowing: ONLY accept if confirmed by an
        //    equal OS PhysicalEntryId (never override a distinct physical ID
        //    with a folded string match, keeping coexisting NTFS `Straße` and
        //    `STRASSE` strictly separate, `CODEX-W8-W2-5`).
        let folded_rel =
            target_registry::fold_relative_path_for_fs(&norm_rel, self.case_insensitive);
        if let Some(indices) = self.dep_folded.get(&folded_rel).cloned() {
            let mut best: Option<usize> = None;
            for idx in indices {
                let (dep, dep_path) = &self.deployments[idx];
                let cand_id = Self::candidate_phys_id(entry_path, candidate_phys_cache);
                let confirmed = match (cand_id, self.dep_phys_id(idx)) {
                    (Some(a), Some(b)) => a == b,
                    (None, None) => {
                        skill_identity::same_physical_entry_non_waking(entry_path, dep_path)
                    }
                    _ => false,
                };
                if !confirmed {
                    continue;
                }
                if primary_target_id.is_some_and(|pid| dep.target_id == pid) {
                    return Some(&self.deployments[idx]);
                }
                if best.is_none() {
                    best = Some(idx);
                }
            }
            if let Some(idx) = best {
                return Some(&self.deployments[idx]);
            }
        }

        None
    }

    fn find_matching_target_entry(
        &mut self,
        entry_path: &Path,
        relative_path: &str,
        candidate_phys_cache: &mut Option<Option<PhysicalEntryId>>,
    ) -> Option<&'a TargetEntryRecord> {
        let norm_rel = target_registry::normalize_relative_path(relative_path);

        // 1. Exact relative-path match first.
        if let Some(indices) = self.te_exact.get(&norm_rel).cloned() {
            for idx in indices {
                let te = self.target_entries[idx];
                let te_path = Path::new(&te.found_path);
                let confirmed = paths_lexically_exact_same(entry_path, te_path) || {
                    let cand_id = Self::candidate_phys_id(entry_path, candidate_phys_cache);
                    match (cand_id, self.te_phys_id(idx)) {
                        (Some(a), Some(b)) => a == b,
                        (None, None) => {
                            skill_identity::same_physical_entry_non_waking(entry_path, te_path)
                        }
                        _ => false,
                    }
                };
                if confirmed {
                    return Some(te);
                }
            }
        }

        // 2. Folded relative-path narrowing with mandatory confirmed physical
        //    identity equality (`CODEX-W8-W2-5`).
        let folded_rel =
            target_registry::fold_relative_path_for_fs(&norm_rel, self.case_insensitive);
        if let Some(indices) = self.te_folded.get(&folded_rel).cloned() {
            for idx in indices {
                let te = self.target_entries[idx];
                let te_path = Path::new(&te.found_path);
                let cand_id = Self::candidate_phys_id(entry_path, candidate_phys_cache);
                let confirmed = match (cand_id, self.te_phys_id(idx)) {
                    (Some(a), Some(b)) => a == b,
                    (None, None) => {
                        skill_identity::same_physical_entry_non_waking(entry_path, te_path)
                    }
                    _ => false,
                };
                if confirmed {
                    return Some(te);
                }
            }
        }

        None
    }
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
    let root_ok = scan_vendor_dir_bounded(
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
    if !root_ok {
        root_dto.available = false;
        if root_dto.skip_reason.is_none() {
            root_dto.skip_reason = incomplete_roots.last().cloned();
        }
    }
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
) -> bool {
    let Some(canon) = skill_identity::canonicalize_dir_non_waking(dir) else {
        return true;
    };
    if !visited.insert(canon) {
        return true;
    }

    // Handle single-skill directories directly (e.g. `<plugin>/skills/SKILL.md`).
    if depth == 0 {
        match find_skill_md_non_waking(dir, &read_root.label) {
            SkillMdProbe::Found(skill_md, skill_md_meta) => {
                let slug = fallback_slug
                    .map(str::to_string)
                    .unwrap_or_else(|| skill_identity::folder_slug_from_path(&dir.to_string_lossy(), ""));
                push_vendor_entry(
                    &skill_md,
                    skill_md_meta.as_ref(),
                    dir,
                    dir,
                    &slug,
                    &slug,
                    read_root,
                    rank,
                    ownership_class,
                    owner_hint,
                    incomplete_roots,
                    out_entries,
                );
                return true;
            }
            SkillMdProbe::Skipped(reason) => {
                incomplete_roots.push(reason);
                return true;
            }
            SkillMdProbe::NotFound => {}
        }
    }

    if depth >= max_depth {
        return true;
    }

    let read_entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) => {
            incomplete_roots.push(RootSkipReasonDto {
                root_label: read_root.label.clone(),
                path: Some(dir.to_string_lossy().to_string()),
                kind: "io_error".to_string(),
                message: format!("Failed to enumerate vendor directory {}: {err}", dir.display()),
            });
            return false;
        }
    };
    let mut children: Vec<(String, PathBuf)> = Vec::new();
    for entry_res in read_entries {
        match entry_res {
            Ok(entry) => {
                children.push((entry.file_name().to_string_lossy().to_string(), entry.path()));
            }
            Err(err) => {
                incomplete_roots.push(RootSkipReasonDto {
                    root_label: read_root.label.clone(),
                    path: Some(dir.to_string_lossy().to_string()),
                    kind: "io_error".to_string(),
                    message: format!(
                        "Failed to read vendor directory entry under {}: {err}",
                        dir.display()
                    ),
                });
            }
        }
    }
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
            NonWakingPathStatus::IoError(msg) => {
                incomplete_roots.push(RootSkipReasonDto {
                    root_label: read_root.label.clone(),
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
                        NonWakingPathStatus::IoError(msg) => {
                            incomplete_roots.push(RootSkipReasonDto {
                                root_label: read_root.label.clone(),
                                path: Some(path.to_string_lossy().to_string()),
                                kind: "io_error".to_string(),
                                message: msg,
                            });
                        }
                        NonWakingPathStatus::Resolved {
                            resolved_path: target_dir,
                            is_dir: true,
                            ..
                        } => match find_skill_md_non_waking(&target_dir, &read_root.label) {
                            SkillMdProbe::Found(skill_md, skill_md_meta) => {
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
                                    skill_md_meta.as_ref(),
                                    &path,
                                    &target_dir,
                                    &name,
                                    &rel,
                                    read_root,
                                    rank,
                                    ownership_class,
                                    owner_hint,
                                    incomplete_roots,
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
                        SkillMdProbe::Found(skill_md, skill_md_meta) => {
                            let rel = path
                                .strip_prefix(base_root)
                                .ok()
                                .map(|r| {
                                    target_registry::normalize_relative_path(&r.to_string_lossy())
                                })
                                .unwrap_or_else(|| name.clone());
                            push_vendor_entry(
                                &skill_md,
                                skill_md_meta.as_ref(),
                                &path,
                                &resolved_path,
                                &name,
                                &rel,
                                read_root,
                                rank,
                                ownership_class,
                                owner_hint,
                                incomplete_roots,
                                out_entries,
                            );
                        }
                        SkillMdProbe::Skipped(reason) => incomplete_roots.push(reason),
                        SkillMdProbe::NotFound => {
                            let _ = scan_vendor_dir_bounded(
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

    true
}

#[allow(clippy::too_many_arguments)]
fn push_vendor_entry(
    skill_md: &Path,
    skill_md_meta: Option<&Metadata>,
    entry_path: &Path,
    resolved_dir: &Path,
    slug: &str,
    relative_path: &str,
    read_root: &SurfaceReadRoot,
    rank: usize,
    ownership_class: OwnershipClass,
    owner_hint: &str,
    incomplete_roots: &mut Vec<RootSkipReasonDto>,
    out_entries: &mut Vec<RawDiscoveredEntry>,
) {
    let meta = match read_frontmatter_cached(skill_md, skill_md_meta) {
        Ok(meta) => meta,
        Err(msg) => {
            incomplete_roots.push(RootSkipReasonDto {
                root_label: read_root.label.clone(),
                path: Some(skill_md.to_string_lossy().to_string()),
                kind: "unreadable_skill_marker".to_string(),
                message: msg,
            });
            return;
        }
    };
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
    let phys_id = skill_identity::physical_entry_id_under_validated_parent(entry_path);
    let resolved_dir_id = if resolved_dir == entry_path {
        phys_id
    } else {
        skill_identity::physical_dir_id_validated(resolved_dir)
    };
    let resolved_target_identity =
        format_resolved_target_identity(resolved_dir_id, Some(resolved_dir));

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
        phys_id,
        resolved_target_identity,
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

    let read_entries = match std::fs::read_dir(&validated_plugins_dir) {
        Ok(entries) => entries,
        Err(err) => {
            let reason = RootSkipReasonDto {
                root_label: read_root.label.clone(),
                path: Some(validated_plugins_dir.to_string_lossy().to_string()),
                kind: "io_error".to_string(),
                message: format!(
                    "Failed to enumerate Antigravity plugins directory {}: {err}",
                    validated_plugins_dir.display()
                ),
            };
            root_dto.skip_reason = Some(reason.clone());
            incomplete_roots.push(reason);
            return;
        }
    };
    root_dto.available = true;
    let mut plugin_dirs: Vec<(String, PathBuf)> = Vec::new();
    for entry_res in read_entries {
        match entry_res {
            Ok(entry) => {
                plugin_dirs.push((entry.file_name().to_string_lossy().to_string(), entry.path()));
            }
            Err(err) => {
                incomplete_roots.push(RootSkipReasonDto {
                    root_label: read_root.label.clone(),
                    path: Some(validated_plugins_dir.to_string_lossy().to_string()),
                    kind: "io_error".to_string(),
                    message: format!(
                        "Failed to read Antigravity plugin entry under {}: {err}",
                        validated_plugins_dir.display()
                    ),
                });
            }
        }
    }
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
            NonWakingPathStatus::IoError(msg) => {
                incomplete_roots.push(RootSkipReasonDto {
                    root_label: read_root.label.clone(),
                    path: Some(plugin_path.to_string_lossy().to_string()),
                    kind: "io_error".to_string(),
                    message: msg,
                });
                continue;
            }
            _ => continue,
        };

        match inspect_antigravity_plugin_manifest(&validated_plugin, &read_root.label) {
            PluginManifestState::Absent => {}
            PluginManifestState::Loaded { disabled, name } => {
                if disabled {
                    continue;
                }
                if let Some(mname) = name {
                    if disabled_plugins.contains(&mname.to_ascii_lowercase()) {
                        continue;
                    }
                }
            }
            PluginManifestState::Inaccessible(reason) => {
                // Fail closed: withhold plugin when its manifest cannot be
                // read or parsed (`CODEX-W8-W2-10`).
                incomplete_roots.push(reason);
                continue;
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

        let _ = scan_vendor_dir_bounded(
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

enum PluginManifestState {
    Absent,
    Loaded {
        disabled: bool,
        name: Option<String>,
    },
    Inaccessible(RootSkipReasonDto),
}

fn inspect_antigravity_plugin_manifest(
    plugin_dir: &Path,
    root_label: &str,
) -> PluginManifestState {
    let candidates = [
        plugin_dir.join("plugin.json"),
        plugin_dir.join(".gemini-plugin").join("plugin.json"),
    ];
    for path in candidates {
        match read_text_file_non_waking(&path, root_label, MAX_VENDOR_CONFIG_BYTES) {
            SafeFileRead::NotFound => continue,
            SafeFileRead::Skipped(reason) => return PluginManifestState::Inaccessible(reason),
            SafeFileRead::Content(raw) => match serde_json::from_str::<serde_json::Value>(&raw) {
                Ok(json) => {
                    let is_disabled =
                        json.get("enabled").and_then(serde_json::Value::as_bool) == Some(false)
                            || json.get("disabled").and_then(serde_json::Value::as_bool)
                                == Some(true);
                    let name = json
                        .get("name")
                        .and_then(serde_json::Value::as_str)
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty());
                    return PluginManifestState::Loaded {
                        disabled: is_disabled,
                        name,
                    };
                }
                Err(err) => {
                    return PluginManifestState::Inaccessible(RootSkipReasonDto {
                        root_label: root_label.to_string(),
                        path: Some(path.to_string_lossy().to_string()),
                        kind: "config_parse_error".to_string(),
                        message: format!(
                            "Failed to parse plugin manifest {}: {err}",
                            path.display()
                        ),
                    });
                }
            },
        }
    }
    PluginManifestState::Absent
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
    let mkt_entries = match std::fs::read_dir(&validated_cache) {
        Ok(entries) => entries,
        Err(err) => {
            let reason = RootSkipReasonDto {
                root_label: read_root.label.clone(),
                path: Some(validated_cache.to_string_lossy().to_string()),
                kind: "io_error".to_string(),
                message: format!(
                    "Failed to enumerate Codex plugin cache {}: {err}",
                    validated_cache.display()
                ),
            };
            root_dto.skip_reason = Some(reason.clone());
            incomplete_roots.push(reason);
            return;
        }
    };
    root_dto.available = true;

    if enabled_plugins.is_empty() {
        return;
    }

    let mut marketplaces: Vec<(String, PathBuf)> = Vec::new();
    for entry_res in mkt_entries {
        match entry_res {
            Ok(entry) => {
                marketplaces.push((entry.file_name().to_string_lossy().to_string(), entry.path()));
            }
            Err(err) => {
                incomplete_roots.push(RootSkipReasonDto {
                    root_label: read_root.label.clone(),
                    path: Some(validated_cache.to_string_lossy().to_string()),
                    kind: "io_error".to_string(),
                    message: format!(
                        "Failed to read Codex plugin marketplace entry under {}: {err}",
                        validated_cache.display()
                    ),
                });
            }
        }
    }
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

        let plugin_entries = match std::fs::read_dir(&valid_mkt) {
            Ok(entries) => entries,
            Err(err) => {
                incomplete_roots.push(RootSkipReasonDto {
                    root_label: read_root.label.clone(),
                    path: Some(valid_mkt.to_string_lossy().to_string()),
                    kind: "io_error".to_string(),
                    message: format!(
                        "Failed to enumerate Codex marketplace {}: {err}",
                        valid_mkt.display()
                    ),
                });
                continue;
            }
        };
        let mut plugins: Vec<(String, PathBuf)> = Vec::new();
        for entry_res in plugin_entries {
            match entry_res {
                Ok(entry) => {
                    plugins.push((entry.file_name().to_string_lossy().to_string(), entry.path()));
                }
                Err(err) => {
                    incomplete_roots.push(RootSkipReasonDto {
                        root_label: read_root.label.clone(),
                        path: Some(valid_mkt.to_string_lossy().to_string()),
                        kind: "io_error".to_string(),
                        message: format!(
                            "Failed to read Codex plugin entry under {}: {err}",
                            valid_mkt.display()
                        ),
                    });
                }
            }
        }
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

            let Some(skills_dir) = select_latest_codex_plugin_skills_dir(
                &valid_plugin,
                &read_root.label,
                incomplete_roots,
            ) else {
                continue;
            };

            let _ = scan_vendor_dir_bounded(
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
/// so old cached versions are never double-counted, propagating any skipped
/// offline/hop-exceeded/unreadable version or `skills/` directories into
/// `incomplete_roots` (`AGY-W8-W2-5`).
fn select_latest_codex_plugin_skills_dir(
    plugin_dir: &Path,
    root_label: &str,
    incomplete_roots: &mut Vec<RootSkipReasonDto>,
) -> Option<PathBuf> {
    let direct_skills = plugin_dir.join("skills");
    match validate_dir_root_non_waking(&direct_skills, root_label) {
        SafeDirValidation::Ready(valid_direct) => return Some(valid_direct),
        SafeDirValidation::Skipped(reason) => {
            incomplete_roots.push(reason);
            return None;
        }
        SafeDirValidation::Absent => {}
    }

    let entries = match std::fs::read_dir(plugin_dir) {
        Ok(entries) => entries,
        Err(err) => {
            incomplete_roots.push(RootSkipReasonDto {
                root_label: root_label.to_string(),
                path: Some(plugin_dir.to_string_lossy().to_string()),
                kind: "io_error".to_string(),
                message: format!(
                    "Failed to enumerate Codex plugin versions under {}: {err}",
                    plugin_dir.display()
                ),
            });
            return None;
        }
    };
    let mut versions: Vec<(String, PathBuf)> = Vec::new();
    for entry_res in entries {
        let entry = match entry_res {
            Ok(entry) => entry,
            Err(err) => {
                incomplete_roots.push(RootSkipReasonDto {
                    root_label: root_label.to_string(),
                    path: Some(plugin_dir.to_string_lossy().to_string()),
                    kind: "io_error".to_string(),
                    message: format!(
                        "Failed to read Codex plugin version entry under {}: {err}",
                        plugin_dir.display()
                    ),
                });
                continue;
            }
        };
        let name = entry.file_name().to_string_lossy().to_string();
        if should_skip_dir_name(&name) {
            continue;
        }
        match validate_dir_root_non_waking(&entry.path(), root_label) {
            SafeDirValidation::Ready(valid_ver) => versions.push((name, valid_ver)),
            SafeDirValidation::Skipped(reason) => incomplete_roots.push(reason),
            SafeDirValidation::Absent => {}
        }
    }
    versions.sort_by(|a, b| compare_version_labels(&a.0, &b.0));

    let (_, latest_dir) = versions.pop()?;
    let skills_dir = latest_dir.join("skills");
    match validate_dir_root_non_waking(&skills_dir, root_label) {
        SafeDirValidation::Ready(valid) => Some(valid),
        SafeDirValidation::Skipped(reason) => {
            incomplete_roots.push(reason);
            None
        }
        SafeDirValidation::Absent => None,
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

/// Complete, spec-aware non-secret TOML document parser for `~/.codex/config.toml`
/// (`AGY-W8-W2-5`, `CODEX-W8-W2-9`).
///
/// Properly handles multiline basic/literal strings (`"""..."""`, `'''...'''`),
/// multiline arrays, inline tables (`{ enabled = true }`), quoted table keys
/// containing brackets (`[projects."C:\\work\\repo[1]"]`), and dotted keys,
/// while discarding all non-plugin values/secrets immediately.
fn parse_codex_plugin_toggles(raw: &str) -> Result<Vec<CodexPluginToggle>, String> {
    let mut parser = TomlDocumentParser::new(raw);
    parser.parse_plugin_toggles()
}

enum TomlVal {
    Bool(bool),
    InlineTable(Vec<(Vec<String>, TomlVal)>),
    Other,
}

struct TomlDocumentParser<'a> {
    src: &'a str,
    pos: usize,
    line: usize,
}

impl<'a> TomlDocumentParser<'a> {
    fn new(src: &'a str) -> Self {
        let pos = if src.starts_with('\u{feff}') {
            '\u{feff}'.len_utf8()
        } else {
            0
        };
        Self { src, pos, line: 1 }
    }

    fn rest(&self) -> &'a str {
        &self.src[self.pos..]
    }

    fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn starts_with(&self, pat: &str) -> bool {
        self.rest().starts_with(pat)
    }

    fn bump(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += ch.len_utf8();
        if ch == '\n' {
            self.line += 1;
        }
        Some(ch)
    }

    fn advance_bytes(&mut self, n: usize) {
        for ch in self.src[self.pos..self.pos + n].chars() {
            if ch == '\n' {
                self.line += 1;
            }
        }
        self.pos += n;
    }

    fn skip_inline_ws(&mut self) {
        while matches!(self.peek(), Some(' ' | '\t')) {
            self.bump();
        }
    }

    fn skip_comment(&mut self) {
        if self.peek() == Some('#') {
            while let Some(ch) = self.peek() {
                if ch == '\n' {
                    break;
                }
                self.bump();
            }
        }
    }

    fn skip_ws_and_comments(&mut self) {
        loop {
            match self.peek() {
                Some(' ' | '\t' | '\r' | '\n') => {
                    self.bump();
                }
                Some('#') => self.skip_comment(),
                _ => break,
            }
        }
    }

    fn expect_eol_or_eof(&mut self) -> Result<(), String> {
        self.skip_inline_ws();
        self.skip_comment();
        match self.peek() {
            None => Ok(()),
            Some('\n') => {
                self.bump();
                Ok(())
            }
            Some('\r') => {
                self.bump();
                if self.peek() == Some('\n') {
                    self.bump();
                }
                Ok(())
            }
            Some(ch) => Err(format!(
                "unexpected trailing character '{ch}' on line {}",
                self.line
            )),
        }
    }

    fn parse_plugin_toggles(&mut self) -> Result<Vec<CodexPluginToggle>, String> {
        let mut toggles: Vec<CodexPluginToggle> = Vec::new();
        let mut current_table: Vec<String> = Vec::new();

        loop {
            self.skip_ws_and_comments();
            let Some(ch) = self.peek() else {
                break;
            };

            if ch == '[' {
                let header_line = self.line;
                let is_array_table = self.starts_with("[[");
                if is_array_table {
                    self.advance_bytes(2);
                } else {
                    self.bump();
                }
                self.skip_inline_ws();
                let table_path = self.parse_key_path()?;
                self.skip_inline_ws();
                if is_array_table {
                    if !self.starts_with("]]") {
                        return Err(format!(
                            "unclosed array table header on line {header_line}"
                        ));
                    }
                    self.advance_bytes(2);
                } else if self.peek() == Some(']') {
                    self.bump();
                } else {
                    return Err(format!("unclosed table header on line {header_line}"));
                }
                self.expect_eol_or_eof()?;
                current_table = if is_array_table {
                    // Array-of-tables headers are never Codex `[plugins.*]` tables.
                    Vec::new()
                } else {
                    table_path
                };
                continue;
            }

            let stmt_line = self.line;
            let key_path = self.parse_key_path()?;
            self.skip_inline_ws();
            if self.peek() != Some('=') {
                return Err(format!("expected '=' after key on line {stmt_line}"));
            }
            self.bump();
            self.skip_inline_ws();
            let val = self.parse_value()?;
            self.expect_eol_or_eof()?;

            let mut full_path = Vec::with_capacity(current_table.len() + key_path.len());
            full_path.extend(current_table.iter().cloned());
            full_path.extend(key_path);
            apply_codex_plugin_assignment(&full_path, val, stmt_line, &mut toggles)?;
        }

        Ok(toggles)
    }

    fn parse_key_path(&mut self) -> Result<Vec<String>, String> {
        let mut parts = Vec::new();
        loop {
            self.skip_inline_ws();
            let seg = match self.peek() {
                Some('"') => self.parse_basic_string(false)?,
                Some('\'') => self.parse_literal_string(false)?,
                Some(_) => self.parse_bare_key()?,
                None => return Err(format!("unexpected end of input in key on line {}", self.line)),
            };
            parts.push(seg);
            self.skip_inline_ws();
            if self.peek() == Some('.') {
                self.bump();
                continue;
            }
            break;
        }
        Ok(parts)
    }

    fn parse_bare_key(&mut self) -> Result<String, String> {
        let start = self.pos;
        while let Some(ch) = self.peek() {
            if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
                self.bump();
            } else {
                break;
            }
        }
        if self.pos == start {
            return Err(format!("expected key on line {}", self.line));
        }
        Ok(self.src[start..self.pos].to_string())
    }

    fn parse_basic_string(&mut self, discard_body: bool) -> Result<String, String> {
        let start_line = self.line;
        debug_assert_eq!(self.peek(), Some('"'));
        self.bump();
        let mut out = String::new();
        while let Some(ch) = self.bump() {
            match ch {
                '"' => return Ok(out),
                '\n' | '\r' => {
                    return Err(format!("unclosed basic string on line {start_line}"));
                }
                '\\' => {
                    let escaped = self.parse_basic_escape(start_line)?;
                    if !discard_body {
                        out.push(escaped);
                    }
                }
                c => {
                    if !discard_body {
                        out.push(c);
                    }
                }
            }
        }
        Err(format!("unclosed basic string on line {start_line}"))
    }

    fn parse_basic_escape(&mut self, start_line: usize) -> Result<char, String> {
        let Some(esc) = self.bump() else {
            return Err(format!("unterminated escape sequence on line {start_line}"));
        };
        match esc {
            'b' => Ok('\u{0008}'),
            't' => Ok('\t'),
            'n' => Ok('\n'),
            'f' => Ok('\u{000c}'),
            'r' => Ok('\r'),
            '"' => Ok('"'),
            '\\' => Ok('\\'),
            'u' => self.parse_unicode_escape(4, start_line),
            'U' => self.parse_unicode_escape(8, start_line),
            other => Err(format!(
                "invalid escape sequence '\\{other}' on line {start_line}"
            )),
        }
    }

    fn parse_unicode_escape(&mut self, digits: usize, start_line: usize) -> Result<char, String> {
        let mut hex = String::with_capacity(digits);
        for _ in 0..digits {
            match self.bump() {
                Some(ch) if ch.is_ascii_hexdigit() => hex.push(ch),
                _ => {
                    return Err(format!(
                        "invalid unicode escape sequence on line {start_line}"
                    ));
                }
            }
        }
        let code = u32::from_str_radix(&hex, 16)
            .map_err(|_| format!("invalid unicode escape on line {start_line}"))?;
        char::from_u32(code).ok_or_else(|| format!("invalid unicode scalar on line {start_line}"))
    }

    fn parse_literal_string(&mut self, discard_body: bool) -> Result<String, String> {
        let start_line = self.line;
        debug_assert_eq!(self.peek(), Some('\''));
        self.bump();
        let start = self.pos;
        while let Some(ch) = self.bump() {
            match ch {
                '\'' => {
                    let end = self.pos - 1;
                    return Ok(if discard_body {
                        String::new()
                    } else {
                        self.src[start..end].to_string()
                    });
                }
                '\n' | '\r' => {
                    return Err(format!("unclosed literal string on line {start_line}"));
                }
                _ => {}
            }
        }
        Err(format!("unclosed literal string on line {start_line}"))
    }

    fn skip_multiline_basic_string(&mut self) -> Result<(), String> {
        let start_line = self.line;
        self.advance_bytes(3); // `"""`
        if self.peek() == Some('\r') {
            self.bump();
            if self.peek() == Some('\n') {
                self.bump();
            }
        } else if self.peek() == Some('\n') {
            self.bump();
        }

        while self.pos < self.src.len() {
            if self.starts_with("\"\"\"") {
                self.advance_bytes(3);
                // TOML allows 1 or 2 additional quotes right before the closing `"""`.
                for _ in 0..2 {
                    if self.peek() == Some('"') {
                        self.bump();
                    } else {
                        break;
                    }
                }
                return Ok(());
            }
            let ch = self.bump().unwrap();
            if ch == '\\' {
                // Line-ending backslash trims trailing whitespace and newlines.
                let mut saw_newline = false;
                let saved_pos = self.pos;
                let saved_line = self.line;
                while matches!(self.peek(), Some(' ' | '\t')) {
                    self.bump();
                }
                if matches!(self.peek(), Some('\r' | '\n')) {
                    saw_newline = true;
                    while matches!(self.peek(), Some(' ' | '\t' | '\r' | '\n')) {
                        self.bump();
                    }
                }
                if !saw_newline {
                    self.pos = saved_pos;
                    self.line = saved_line;
                    let _ = self.parse_basic_escape(start_line)?;
                }
            }
        }
        Err(format!(
            "unclosed multiline basic string starting on line {start_line}"
        ))
    }

    fn skip_multiline_literal_string(&mut self) -> Result<(), String> {
        let start_line = self.line;
        self.advance_bytes(3); // `'''`
        if self.peek() == Some('\r') {
            self.bump();
            if self.peek() == Some('\n') {
                self.bump();
            }
        } else if self.peek() == Some('\n') {
            self.bump();
        }

        while self.pos < self.src.len() {
            if self.starts_with("'''") {
                self.advance_bytes(3);
                for _ in 0..2 {
                    if self.peek() == Some('\'') {
                        self.bump();
                    } else {
                        break;
                    }
                }
                return Ok(());
            }
            self.bump();
        }
        Err(format!(
            "unclosed multiline literal string starting on line {start_line}"
        ))
    }

    fn parse_value(&mut self) -> Result<TomlVal, String> {
        self.skip_inline_ws();
        if self.starts_with("\"\"\"") {
            self.skip_multiline_basic_string()?;
            return Ok(TomlVal::Other);
        }
        if self.starts_with("'''") {
            self.skip_multiline_literal_string()?;
            return Ok(TomlVal::Other);
        }
        match self.peek() {
            Some('"') => {
                let _ = self.parse_basic_string(true)?;
                Ok(TomlVal::Other)
            }
            Some('\'') => {
                let _ = self.parse_literal_string(true)?;
                Ok(TomlVal::Other)
            }
            Some('[') => {
                self.skip_array()?;
                Ok(TomlVal::Other)
            }
            Some('{') => self.parse_inline_table(),
            Some(_) => self.parse_bare_scalar(),
            None => Err(format!("expected value on line {}", self.line)),
        }
    }

    fn skip_array(&mut self) -> Result<(), String> {
        let start_line = self.line;
        self.bump(); // `[`
        loop {
            self.skip_ws_and_comments();
            if self.peek() == Some(']') {
                self.bump();
                return Ok(());
            }
            if self.peek().is_none() {
                return Err(format!("unclosed array starting on line {start_line}"));
            }
            let _ = self.parse_value()?;
            self.skip_ws_and_comments();
            match self.peek() {
                Some(',') => {
                    self.bump();
                }
                Some(']') => {
                    self.bump();
                    return Ok(());
                }
                Some(ch) => {
                    return Err(format!(
                        "expected ',' or ']' in array on line {}, found '{ch}'",
                        self.line
                    ));
                }
                None => {
                    return Err(format!("unclosed array starting on line {start_line}"));
                }
            }
        }
    }

    fn parse_inline_table(&mut self) -> Result<TomlVal, String> {
        let start_line = self.line;
        self.bump(); // `{`
        let mut pairs = Vec::new();
        loop {
            self.skip_ws_and_comments();
            if self.peek() == Some('}') {
                self.bump();
                return Ok(TomlVal::InlineTable(pairs));
            }
            if self.peek().is_none() {
                return Err(format!(
                    "unclosed inline table starting on line {start_line}"
                ));
            }
            let key = self.parse_key_path()?;
            self.skip_inline_ws();
            if self.peek() != Some('=') {
                return Err(format!(
                    "expected '=' inside inline table on line {}",
                    self.line
                ));
            }
            self.bump();
            self.skip_inline_ws();
            let val = self.parse_value()?;
            pairs.push((key, val));
            self.skip_ws_and_comments();
            match self.peek() {
                Some(',') => {
                    self.bump();
                }
                Some('}') => {
                    self.bump();
                    return Ok(TomlVal::InlineTable(pairs));
                }
                Some(ch) => {
                    return Err(format!(
                        "expected ',' or '}}' in inline table on line {}, found '{ch}'",
                        self.line
                    ));
                }
                None => {
                    return Err(format!(
                        "unclosed inline table starting on line {start_line}"
                    ));
                }
            }
        }
    }

    fn parse_bare_scalar(&mut self) -> Result<TomlVal, String> {
        let start = self.pos;
        while let Some(ch) = self.peek() {
            if matches!(ch, '\r' | '\n' | '#' | ',' | ']' | '}') {
                break;
            }
            self.bump();
        }
        let token = self.src[start..self.pos].trim();
        if token.is_empty() {
            return Err(format!("expected value on line {}", self.line));
        }
        match token {
            "true" => Ok(TomlVal::Bool(true)),
            "false" => Ok(TomlVal::Bool(false)),
            _ => Ok(TomlVal::Other),
        }
    }
}

fn apply_codex_plugin_assignment(
    full_path: &[String],
    val: TomlVal,
    line_no: usize,
    toggles: &mut Vec<CodexPluginToggle>,
) -> Result<(), String> {
    if full_path.first().map(String::as_str) != Some("plugins") {
        return Ok(());
    }

    match val {
        TomlVal::InlineTable(entries) => {
            for (sub_key, sub_val) in entries {
                let mut child_path = Vec::with_capacity(full_path.len() + sub_key.len());
                child_path.extend(full_path.iter().cloned());
                child_path.extend(sub_key);
                apply_codex_plugin_assignment(&child_path, sub_val, line_no, toggles)?;
            }
            Ok(())
        }
        other => match full_path {
            [root, id, field] if root == "plugins" && field == "enabled" => {
                let TomlVal::Bool(enabled) = other else {
                    return Err(format!(
                        "invalid non-boolean value for plugins enabled on line {line_no}"
                    ));
                };
                let (plugin_name, marketplace) = parse_codex_plugin_id(id);
                upsert_codex_toggle(toggles, &plugin_name, marketplace.as_deref(), enabled);
                Ok(())
            }
            [root, mkt, name, field] if root == "plugins" && field == "enabled" => {
                let TomlVal::Bool(enabled) = other else {
                    return Err(format!(
                        "invalid non-boolean value for plugins enabled on line {line_no}"
                    ));
                };
                upsert_codex_toggle(toggles, name, Some(mkt.as_str()), enabled);
                Ok(())
            }
            _ => Ok(()),
        },
    }
}

fn upsert_codex_toggle(
    toggles: &mut Vec<CodexPluginToggle>,
    plugin_name: &str,
    marketplace: Option<&str>,
    enabled: bool,
) {
    if let Some(existing) = toggles.iter_mut().find(|t| {
        let mkt_eq = match (t.marketplace.as_deref(), marketplace) {
            (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
            (None, None) => true,
            _ => false,
        };
        t.plugin_name.eq_ignore_ascii_case(plugin_name) && mkt_eq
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

        let _ = scan_vendor_dir_bounded(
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

/// O(1) physical directory-entry deduplicator keyed by OS [`PhysicalEntryId`],
/// falling back to bucketed `same_physical_entry_non_waking` only on
/// filesystems without stable file IDs (`CODEX-W8-W2-18`).
struct PhysicalEntryTracker {
    seen_ids: HashSet<PhysicalEntryId>,
    fallback_buckets: HashMap<String, Vec<PathBuf>>,
}

impl PhysicalEntryTracker {
    fn new() -> Self {
        Self {
            seen_ids: HashSet::new(),
            fallback_buckets: HashMap::new(),
        }
    }

    fn insert(
        &mut self,
        phys_id: Option<PhysicalEntryId>,
        path: &Path,
        parent_memo: &mut HashMap<PathBuf, String>,
    ) -> bool {
        if let Some(id) = phys_id {
            return self.seen_ids.insert(id);
        }
        let bucket_key = skill_identity::physical_entry_bucket_key(path, parent_memo);
        let bucket = self.fallback_buckets.entry(bucket_key).or_default();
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

        // Unscanned unmanaged broken link has 0 tokens, does NOT shadow synced
        // `dangling-one`, and advises `ScanTarget` (never unusable `RemoveBrokenLink`).
        let broken = report
            .entries
            .iter()
            .find(|e| e.status == EffectiveEntryStatus::BrokenLink)
            .expect("expected broken link");
        assert_eq!(broken.estimated_tokens, 0);
        assert!(broken
            .remediations
            .iter()
            .any(|h| matches!(h, EffectiveLoadActionHint::ScanTarget { target_id, .. } if target_id == &global_target_id("claude_code"))));
        assert!(!broken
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

    fn insert_target_entry(
        store: &SkillStore,
        id: &str,
        target_id: &str,
        relative_path: &str,
        found_path: &Path,
        ownership_class: OwnershipClass,
    ) {
        store
            .upsert_target_entry(&TargetEntryRecord {
                id: id.to_string(),
                target_id: target_id.to_string(),
                relative_path: relative_path.to_string(),
                found_path: found_path.to_string_lossy().to_string(),
                frontmatter_name: None,
                fingerprint: None,
                ownership_class,
                matched_skill_id: None,
                user_disposition: target_registry::UserDisposition::Inbox,
                owner_hint: None,
                link_target: None,
                first_seen_at: 1,
                last_seen_at: 1,
            })
            .unwrap();
    }

    fn host_fs_supports_distinct_siblings(dir: &Path, a: &str, b: &str) -> bool {
        let pa = dir.join(a);
        let pb = dir.join(b);
        let _ = fs::create_dir_all(&pa);
        let _ = fs::create_dir_all(&pb);
        let distinct = match (
            skill_identity::physical_entry_id_for_test(&pa),
            skill_identity::physical_entry_id_for_test(&pb),
        ) {
            (Some(ia), Some(ib)) => ia != ib,
            _ => false,
        };
        let _ = fs::remove_dir_all(&pa);
        let _ = fs::remove_dir_all(&pb);
        distinct
    }

    #[test]
    fn r1_codex18_warm_150_skills_with_target_entries_and_deployments_is_fast_and_consistent() {
        let scratch = Scratch::new();
        clear_frontmatter_cache();
        let home = scratch.path().join("home");
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();

        let central = central_repo::skills_dir();
        let gemini_dir = home.join(".gemini").join("skills");
        fs::create_dir_all(&gemini_dir).unwrap();
        let tid = global_target_id("gemini_cli");
        insert_target(
            &store,
            &tid,
            TargetKind::GlobalAgent,
            "gemini_cli",
            None,
            None,
            &gemini_dir,
            false,
        );

        for idx in 0..150usize {
            let slug = format!("skill-{idx:03}");
            let entry_dir = gemini_dir.join(&slug);
            write_skill(
                &entry_dir,
                &slug,
                &format!("Description for skill number {idx:03} in warm-budget benchmark"),
                "",
            );
            if idx % 3 == 0 {
                let cdir = central.join(&slug);
                write_skill(&cdir, &slug, "Central copy", "");
                let sid = format!("sk-{idx:03}");
                insert_skill(&store, &sid, &slug, &cdir);
                insert_deployment(
                    &store,
                    &format!("dep-{idx:03}"),
                    &sid,
                    &tid,
                    &slug,
                    &entry_dir,
                    "copy",
                );
            }
            insert_target_entry(
                &store,
                &format!("te-{idx:03}"),
                &tid,
                &slug,
                &entry_dir,
                OwnershipClass::AgentAuthored,
            );
        }

        let cold_start = std::time::Instant::now();
        let cold =
            evaluate_surface(&store, "gemini_cli", &EffectiveLoadOptions::default()).unwrap();
        let cold_ms = cold_start.elapsed().as_millis();

        let warm_start = std::time::Instant::now();
        let warm =
            evaluate_surface(&store, "gemini_cli", &EffectiveLoadOptions::default()).unwrap();
        let warm_ms = warm_start.elapsed().as_millis();
        eprintln!(
            "[r1_codex18_150_skills] cold={}ms warm={}ms entries={}",
            cold_ms,
            warm_ms,
            warm.entries.len()
        );

        assert_eq!(cold.counts.active_visible, 150);
        assert_eq!(warm.counts, cold.counts);
        assert_eq!(warm.budget, cold.budget);
        assert_eq!(warm.entries.len(), cold.entries.len());
        assert_eq!(warm.entries, cold.entries);
        // Every registered skill must match its exact deployment or target_entry row.
        assert_eq!(
            warm.entries.iter().filter(|e| e.deployment_id.is_some()).count(),
            50
        );
        assert_eq!(
            warm.entries.iter().filter(|e| e.target_entry_id.is_some()).count(),
            150
        );
        // O(N) indexing keeps even unoptimized debug test runs well under 500 ms
        // (down from the pre-fix >300s O(N^2) timeout).
        assert!(
            warm_ms < 500,
            "warm 150-skill evaluation took {warm_ms}ms (expected <500ms in debug; cold={cold_ms}ms)"
        );
    }

    #[test]
    fn r1_codex5_coexisting_strasse_ntfs_siblings_stay_distinct_while_case_alias_matches() {
        let scratch = Scratch::new();
        clear_frontmatter_cache();
        let home = scratch.path().join("home");
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();

        let central = central_repo::skills_dir();
        let gemini_dir = home.join(".gemini").join("skills");
        fs::create_dir_all(&gemini_dir).unwrap();
        let tid = global_target_id("gemini_cli");
        insert_target(
            &store,
            &tid,
            TargetKind::GlobalAgent,
            "gemini_cli",
            None,
            None,
            &gemini_dir,
            false,
        );

        // 1. Coexisting `Straße` and `STRASSE` siblings (on NTFS/ext4).
        let probe_dir = scratch.path().join("probe-siblings");
        fs::create_dir_all(&probe_dir).unwrap();
        if host_fs_supports_distinct_siblings(&probe_dir, "Straße", "STRASSE") {
            let strasse_lower = gemini_dir.join("Straße");
            let strasse_upper = gemini_dir.join("STRASSE");
            write_skill(&strasse_lower, "strasse-one", "First distinct sibling", "");
            write_skill(&strasse_upper, "strasse-two", "Second distinct sibling", "");

            let central_s1 = central.join("strasse-one");
            write_skill(&central_s1, "strasse-one", "Central", "");
            insert_skill(&store, "sk-strasse", "strasse-one", &central_s1);
            insert_deployment(
                &store,
                "dep-strasse",
                "sk-strasse",
                &tid,
                "Straße",
                &strasse_lower,
                "symlink",
            );
            insert_target_entry(
                &store,
                "te-strasse",
                &tid,
                "Straße",
                &strasse_lower,
                OwnershipClass::AgentAuthored,
            );

            let report =
                evaluate_surface(&store, "gemini_cli", &EffectiveLoadOptions::default()).unwrap();
            let e_lower = report
                .entries
                .iter()
                .find(|e| e.slug == "Straße")
                .expect("Straße entry");
            let e_upper = report
                .entries
                .iter()
                .find(|e| e.slug == "STRASSE")
                .expect("STRASSE entry");

            assert_eq!(e_lower.deployment_id.as_deref(), Some("dep-strasse"));
            assert_eq!(e_lower.target_entry_id.as_deref(), Some("te-strasse"));
            assert_eq!(
                e_upper.deployment_id, None,
                "STRASSE must NEVER inherit Straße's deployment_id"
            );
            assert_eq!(
                e_upper.target_entry_id, None,
                "STRASSE must NEVER inherit Straße's target_entry_id"
            );
            assert!(
                !e_upper.is_foreign_replaced,
                "STRASSE must NEVER inherit Straße's foreign_replaced status"
            );
        }

        // 2. Genuine case alias (`DemoSkill` on disk vs `demoskill` in DB) on case-insensitive FS.
        if target_registry::dir_uses_case_insensitive_fs(&gemini_dir.to_string_lossy()) {
            let demo_disk = gemini_dir.join("DemoSkill");
            write_skill(&demo_disk, "demo-skill", "Case alias test", "");
            let central_demo = central.join("demo-skill");
            write_skill(&central_demo, "demo-skill", "Central demo", "");
            insert_skill(&store, "sk-demo", "demo-skill", &central_demo);
            insert_deployment(
                &store,
                "dep-demo",
                "sk-demo",
                &tid,
                "demoskill",
                &gemini_dir.join("demoskill"),
                "copy",
            );
            insert_target_entry(
                &store,
                "te-demo",
                &tid,
                "demoskill",
                &gemini_dir.join("demoskill"),
                OwnershipClass::AgentAuthored,
            );

            let report =
                evaluate_surface(&store, "gemini_cli", &EffectiveLoadOptions::default()).unwrap();
            let demo = report
                .entries
                .iter()
                .find(|e| e.slug.eq_ignore_ascii_case("DemoSkill"))
                .expect("DemoSkill entry");
            assert_eq!(
                demo.deployment_id.as_deref(),
                Some("dep-demo"),
                "genuine case alias must confirm via equal PhysicalEntryId"
            );
            assert_eq!(demo.target_entry_id.as_deref(), Some("te-demo"));
        }
    }

    #[test]
    fn r1_agy7_codex15_broken_link_hints_alias_dedup_and_recursive_claude_synced_dedup() {
        let scratch = Scratch::new();
        clear_frontmatter_cache();
        let home = scratch.path().join("home");
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();

        let central = central_repo::skills_dir();
        let claude_dir = home.join(".claude").join("skills");
        fs::create_dir_all(&claude_dir).unwrap();
        let claude_tid = global_target_id("claude_code");
        // Enable `recursive_scan = true` on `global:claude_code` so user root
        // overlaps `VendorSyncedDir` (`~/.claude/skills/synced`).
        insert_target(
            &store,
            &claude_tid,
            TargetKind::GlobalAgent,
            "claude_code",
            None,
            None,
            &claude_dir,
            true,
        );

        // A. Synced skill under `~/.claude/skills/synced/` must be counted ONCE
        //    as vendor-tier with ZERO self-collision.
        write_skill(
            &claude_dir.join("synced/bucket-a/synced-one"),
            "synced-one",
            "Synced vendor skill",
            "",
        );

        // B. Managed broken deployment -> ONLY Forget + Relink, ZERO RemoveBrokenLink.
        let central_managed = central.join("managed-broken");
        write_skill(&central_managed, "managed-broken", "Central", "");
        insert_skill(&store, "sk-mb", "managed-broken", &central_managed);
        let gone_managed = scratch.path().join("gone-managed");
        write_skill(&gone_managed, "managed-broken", "Gone", "");
        let managed_link = claude_dir.join("managed-broken");
        create_dir_link(&gone_managed, &managed_link);
        fs::remove_dir_all(&gone_managed).unwrap();
        insert_deployment(
            &store,
            "dep-mb",
            "sk-mb",
            &claude_tid,
            "managed-broken",
            &managed_link,
            "symlink",
        );

        // C. Scanned unmanaged broken link -> RemoveBrokenLink with real non-empty entry_id.
        let gone_scanned = scratch.path().join("gone-scanned");
        write_skill(&gone_scanned, "unmanaged-scanned", "Gone", "");
        let scanned_link = claude_dir.join("unmanaged-scanned");
        create_dir_link(&gone_scanned, &scanned_link);
        fs::remove_dir_all(&gone_scanned).unwrap();
        insert_target_entry(
            &store,
            "te-broken-1",
            &claude_tid,
            "unmanaged-scanned",
            &scanned_link,
            OwnershipClass::BrokenLink,
        );

        // D. Unscanned unmanaged broken link -> ScanTarget, ZERO RemoveBrokenLink.
        let gone_unscanned = scratch.path().join("gone-unscanned");
        write_skill(&gone_unscanned, "unmanaged-unscanned", "Gone", "");
        let unscanned_link = claude_dir.join("unmanaged-unscanned");
        create_dir_link(&gone_unscanned, &unscanned_link);
        fs::remove_dir_all(&gone_unscanned).unwrap();

        // E. Alias the exact same Claude skills dir via a custom extra read root
        //    so broken links would be seen twice if not deduplicated.
        let alias_claude_dir = scratch.path().join("claude-alias");
        create_dir_link(&claude_dir, &alias_claude_dir);
        let mut overrides = SurfaceOverridesMap::new();
        overrides.insert(
            "claude_code".to_string(),
            SurfaceOverrideConfig {
                hidden: None,
                ceiling_tokens_override: None,
                extra_read_roots: vec![ExtraReadRootOverride {
                    label: "Claude Alias".to_string(),
                    path: alias_claude_dir.to_string_lossy().to_string(),
                    recursive: false,
                }],
            },
        );
        agent_surfaces::save_surface_overrides(&store, &overrides).unwrap();

        let report =
            evaluate_surface(&store, "claude_code", &EffectiveLoadOptions::default()).unwrap();

        // Synced skill counted exactly once, marked vendor-tier, no self-collision.
        let synced_matches: Vec<_> = report
            .entries
            .iter()
            .filter(|e| e.frontmatter_name == "synced-one")
            .collect();
        assert_eq!(
            synced_matches.len(),
            1,
            "recursive global:claude_code + VendorSyncedDir must not double-count synced/"
        );
        assert!(synced_matches[0].is_vendor_tier);
        assert!(!synced_matches[0].has_name_collision);

        // Broken links deduplicated across aliased roots (3 distinct links, not 6).
        assert_eq!(report.counts.broken_links, 3);

        // Managed broken deployment emits ONLY Forget + Relink (zero RemoveBrokenLink).
        let managed = report
            .entries
            .iter()
            .find(|e| e.slug == "managed-broken")
            .expect("managed-broken");
        assert!(managed
            .remediations
            .iter()
            .any(|h| matches!(h, EffectiveLoadActionHint::ForgetDeploymentDbOnly { deployment_id, .. } if deployment_id == "dep-mb")));
        assert!(managed
            .remediations
            .iter()
            .any(|h| matches!(h, EffectiveLoadActionHint::RelinkDeployment { deployment_id, .. } if deployment_id == "dep-mb")));
        assert!(!managed
            .remediations
            .iter()
            .any(|h| matches!(h, EffectiveLoadActionHint::RemoveBrokenLink { .. })));

        // Scanned unmanaged broken link emits RemoveBrokenLink with usable entry_id.
        let scanned = report
            .entries
            .iter()
            .find(|e| e.slug == "unmanaged-scanned")
            .expect("unmanaged-scanned");
        assert!(scanned
            .remediations
            .iter()
            .any(|h| matches!(h, EffectiveLoadActionHint::RemoveBrokenLink { entry_id, .. } if entry_id == "te-broken-1")));

        // Unscanned unmanaged broken link emits ScanTarget (zero RemoveBrokenLink).
        let unscanned = report
            .entries
            .iter()
            .find(|e| e.slug == "unmanaged-unscanned")
            .expect("unmanaged-unscanned");
        assert!(unscanned
            .remediations
            .iter()
            .any(|h| matches!(h, EffectiveLoadActionHint::ScanTarget { target_id, .. } if target_id == &claude_tid)));
        assert!(!unscanned
            .remediations
            .iter()
            .any(|h| matches!(h, EffectiveLoadActionHint::RemoveBrokenLink { .. })));
    }

    #[test]
    fn r1_agy10_codex8_preview_empty_delta_invariance_exact_slot_removal_and_duplicate_promotion() {
        let scratch = Scratch::new();
        clear_frontmatter_cache();
        let home = scratch.path().join("home");
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();

        // 1. Codex recursive root with `a-category/zulu` and `beta` sharing frontmatter `name: shared`.
        let codex_dir = home.join(".codex").join("skills");
        write_skill(
            &codex_dir.join("a-category/zulu"),
            "shared",
            "Nested winner in depth-first order",
            "",
        );
        write_skill(
            &codex_dir.join("beta"),
            "shared",
            "Top-level duplicate in depth-first order",
            "",
        );
        let codex_tid = global_target_id("codex");
        insert_target(
            &store,
            &codex_tid,
            TargetKind::GlobalAgent,
            "codex",
            None,
            None,
            &codex_dir,
            true,
        );

        let codex_base =
            evaluate_surface(&store, "codex", &EffectiveLoadOptions::default()).unwrap();
        assert_eq!(codex_base.counts.active_visible, 1);
        assert_eq!(codex_base.counts.duplicate_loaded, 1);
        assert_eq!(
            codex_base
                .entries
                .iter()
                .find(|e| e.relative_path == "a-category/zulu")
                .unwrap()
                .status,
            EffectiveEntryStatus::Active
        );

        // Empty delta must report ZERO changes and ZERO token delta!
        let empty_delta =
            preview_surface_with_delta(&codex_base, &EffectiveLoadSimulationInput::default())
                .unwrap();
        assert_eq!(empty_delta.token_delta, 0);
        assert!(empty_delta.newly_active.is_empty());
        assert!(empty_delta.newly_shadowed.is_empty());
        assert!(empty_delta.newly_unshadowed.is_empty());
        assert!(empty_delta.new_duplicates.is_empty());
        assert!(empty_delta.new_name_collisions.is_empty());

        // Removing the first Codex duplicate (`a-category/zulu`) promotes `beta`
        // from `DuplicateLoaded -> Active` WITHOUT flagging `beta` as `newly_active`!
        let codex_remove_first = preview_surface_with_delta(
            &codex_base,
            &EffectiveLoadSimulationInput {
                additions: Vec::new(),
                removals: vec![SimulatedSkillRemoval {
                    target_id: Some(codex_tid.clone()),
                    slug_or_skill_id: "a-category/zulu".to_string(),
                }],
            },
        )
        .unwrap();
        assert!(
            codex_remove_first.newly_active.is_empty(),
            "DuplicateLoaded -> Active promotion must NOT appear in newly_active: {:?}",
            codex_remove_first.newly_active
        );

        // 2. Gemini with sibling slugs `alpha` and `beta` both declaring `name: shared`.
        let gemini_dir = home.join(".gemini").join("skills");
        write_skill(
            &gemini_dir.join("alpha"),
            "shared",
            "First sibling winning by slug order",
            "",
        );
        write_skill(
            &gemini_dir.join("beta"),
            "shared",
            "Second sibling shadowed by alpha",
            "",
        );
        let gemini_tid = global_target_id("gemini_cli");
        insert_target(
            &store,
            &gemini_tid,
            TargetKind::GlobalAgent,
            "gemini_cli",
            None,
            None,
            &gemini_dir,
            false,
        );

        let gemini_base =
            evaluate_surface(&store, "gemini_cli", &EffectiveLoadOptions::default()).unwrap();
        assert_eq!(gemini_base.counts.active_visible, 1);
        assert_eq!(gemini_base.counts.shadowed, 1);

        let gemini_delta = preview_surface_with_delta(
            &gemini_base,
            &EffectiveLoadSimulationInput {
                additions: Vec::new(),
                removals: vec![SimulatedSkillRemoval {
                    target_id: Some(gemini_tid),
                    slug_or_skill_id: "alpha".to_string(),
                }],
            },
        )
        .unwrap();
        assert_eq!(
            gemini_delta.newly_unshadowed.len(),
            1,
            "removing slug `alpha` must preserve sibling `beta` and unshadow it"
        );
        assert_eq!(gemini_delta.newly_unshadowed[0].slug, "beta");

        // Deleting `alpha` on disk and re-evaluating must match `preview_surface_with_delta` exactly!
        fs::remove_dir_all(gemini_dir.join("alpha")).unwrap();
        let gemini_fresh =
            evaluate_surface(&store, "gemini_cli", &EffectiveLoadOptions::default()).unwrap();
        assert_eq!(gemini_delta.after_tokens, gemini_fresh.budget.total_tokens);
    }

    #[test]
    fn r1_agy5_codex9_codex_toml_multiline_brackets_inline_tables_and_incomplete_versions() {
        let scratch = Scratch::new();
        clear_frontmatter_cache();
        let home = scratch.path().join("home");
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();

        let codex_dir = home.join(".codex");
        fs::create_dir_all(codex_dir.join("skills")).unwrap();

        let complex_toml = r#"
model = "gpt-5.4"
developer_instructions = """
[CRITICAL]
Follow project rules carefully.
[ALSO_A_BRACKET_LINE]
"""

[mcp_servers.foo]
args = [
  ["--flag", "value"],
  "--verbose",
]

[projects."C:\\work\\repo[1]"]
trust_level = "trusted"

[plugins]
"p1@local" = { enabled = true }
"p2@local" = { enabled = true }

[plugins."p2@Local"]
enabled = false
"#;
        fs::write(codex_dir.join("config.toml"), complex_toml).unwrap();

        // Populate p1@local (enabled) and p2@local (disabled by case-insensitive override).
        let p1_v1 = codex_dir.join("plugins/cache/local/p1/1.0.0/skills/p1-skill");
        write_skill(&p1_v1, "p1-skill", "Enabled via inline table", "");
        let p2_v1 = codex_dir.join("plugins/cache/local/p2/1.0.0/skills/p2-skill");
        write_skill(&p2_v1, "p2-skill", "Disabled via case-insensitive marketplace", "");

        // Also place an 18-hop version dir inside p1 so select_latest_codex_plugin_skills_dir
        // propagates the hop-limit skip into `incomplete_roots`.
        let p1_root = codex_dir.join("plugins/cache/local/p1");
        let hops_dir = scratch.path().join("codex-ver-hops");
        fs::create_dir_all(&hops_dir).unwrap();
        let mut prev = scratch.path().join("codex-ver-target");
        fs::create_dir_all(&prev).unwrap();
        for idx in (1..=18).rev() {
            let link = hops_dir.join(format!("h-{idx:02}"));
            create_dir_link(&prev, &link);
            prev = link;
        }
        create_dir_link(&prev, &p1_root.join("9.9.9"));

        let report =
            evaluate_surface(&store, "codex", &EffectiveLoadOptions::default()).unwrap();
        assert!(
            !report
                .incomplete_roots
                .iter()
                .any(|r| r.kind == "config_parse_error"),
            "valid multiline/bracketed TOML must not trigger config_parse_error: {:?}",
            report.incomplete_roots
        );
        assert!(
            report
                .entries
                .iter()
                .any(|e| e.frontmatter_name == "p1-skill" && e.is_vendor_tier),
            "inline-table enabled p1@local must load"
        );
        assert!(
            !report
                .entries
                .iter()
                .any(|e| e.frontmatter_name == "p2-skill"),
            "case-insensitive marketplace override p2@Local enabled=false must suppress p2"
        );
        assert!(
            report
                .incomplete_roots
                .iter()
                .any(|r| r.kind == "hop_limit_or_loop"),
            "18-hop version dir under Codex plugin cache must propagate to incomplete_roots: {:?}",
            report.incomplete_roots
        );
    }

    #[test]
    fn r1_codex10_fail_closed_unreadable_configs_manifests_skill_md_and_non_regular_files() {
        let scratch = Scratch::new();
        clear_frontmatter_cache();
        let home = scratch.path().join("home");
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();

        // 1. Directory at Antigravity `config.json` path (non-regular file) -> withholds plugins + incomplete_roots.
        let agy_cfg_dir = home.join(".gemini").join("config");
        let agy_plugins = agy_cfg_dir.join("plugins");
        write_skill(
            &agy_plugins.join("good-plugin/skills/plug-skill"),
            "plug-skill",
            "Must be withheld when config.json is unreadable",
            "",
        );
        fs::create_dir_all(agy_cfg_dir.join("config.json")).unwrap();
        let agy_dir_cfg =
            evaluate_surface(&store, "antigravity_ide", &EffectiveLoadOptions::default()).unwrap();
        assert!(
            !agy_dir_cfg
                .entries
                .iter()
                .any(|e| e.frontmatter_name == "plug-skill"),
            "non-regular config.json must withhold Antigravity plugins"
        );
        assert!(agy_dir_cfg
            .incomplete_roots
            .iter()
            .any(|r| r.kind == "not_a_regular_file"));

        // 2. Replace config.json with valid JSON, break one plugin's `plugin.json` -> withholds only that plugin.
        fs::remove_dir_all(agy_cfg_dir.join("config.json")).unwrap();
        fs::write(agy_cfg_dir.join("config.json"), "{}").unwrap();
        write_skill(
            &agy_plugins.join("bad-manifest-plugin/skills/bad-plug-skill"),
            "bad-plug-skill",
            "Must be withheld on malformed plugin.json",
            "",
        );
        fs::write(
            agy_plugins.join("bad-manifest-plugin/plugin.json"),
            "{ broken json",
        )
        .unwrap();

        let agy_bad_manifest =
            evaluate_surface(&store, "antigravity_ide", &EffectiveLoadOptions::default()).unwrap();
        assert!(agy_bad_manifest
            .entries
            .iter()
            .any(|e| e.frontmatter_name == "plug-skill"));
        assert!(
            !agy_bad_manifest
                .entries
                .iter()
                .any(|e| e.frontmatter_name == "bad-plug-skill"),
            "malformed per-plugin manifest must fail closed and withhold that plugin"
        );
        assert!(agy_bad_manifest
            .incomplete_roots
            .iter()
            .any(|r| r.kind == "config_parse_error"));

        // 3. Oversized (>2 MiB) SKILL.md and directory-at-SKILL.md -> withheld + `unreadable_skill_marker`.
        let gemini_dir = home.join(".gemini").join("skills");
        let huge_dir = gemini_dir.join("huge-skill");
        fs::create_dir_all(&huge_dir).unwrap();
        let huge_content = format!(
            "---\nname: huge-skill\ndisable-model-invocation: true\n---\n{}",
            "x".repeat((MAX_SKILL_MD_BYTES as usize) + 64)
        );
        fs::write(huge_dir.join("SKILL.md"), huge_content).unwrap();

        let nonreg_dir = gemini_dir.join("nonreg-skill");
        fs::create_dir_all(nonreg_dir.join("SKILL.md")).unwrap();

        let gemini_report =
            evaluate_surface(&store, "gemini_cli", &EffectiveLoadOptions::default()).unwrap();
        assert!(
            !gemini_report
                .entries
                .iter()
                .any(|e| e.slug == "huge-skill" || e.slug == "nonreg-skill"),
            "unreadable/oversized/non-regular SKILL.md must be withheld from active entries"
        );
        let marker_skips = gemini_report
            .incomplete_roots
            .iter()
            .filter(|r| r.kind == "unreadable_skill_marker")
            .count();
        assert!(
            marker_skips >= 2,
            "expected >=2 unreadable_skill_marker incomplete_roots, got: {:?}",
            gemini_report.incomplete_roots
        );

        // 4. On Unix, verify a real FIFO at SKILL.md returns promptly without blocking!
        #[cfg(unix)]
        {
            let fifo_skill_dir = gemini_dir.join("fifo-skill");
            fs::create_dir_all(&fifo_skill_dir).unwrap();
            let fifo_path = fifo_skill_dir.join("SKILL.md");
            let status = std::process::Command::new("mkfifo")
                .arg(&fifo_path)
                .status()
                .expect("mkfifo available on unix");
            assert!(status.success());

            let start = std::time::Instant::now();
            let fifo_report =
                evaluate_surface(&store, "gemini_cli", &EffectiveLoadOptions::default()).unwrap();
            assert!(
                start.elapsed() < std::time::Duration::from_secs(2),
                "FIFO SKILL.md must return promptly without blocking"
            );
            assert!(!fifo_report.entries.iter().any(|e| e.slug == "fifo-skill"));
            assert!(fifo_report
                .incomplete_roots
                .iter()
                .any(|r| r.kind == "unreadable_skill_marker"));
        }
    }

    #[test]
    fn r1_agy11_codex11_token_estimator_parity_with_agent_surfaces() {
        let scratch = Scratch::new();
        clear_frontmatter_cache();
        let home = scratch.path().join("home");
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();

        // 1. Direct formula parity on ASCII and multi-byte Unicode (CJK + accented).
        for (name, desc, path) in [
            ("readable-code", "Improve readability", "/tmp/skills/readable-code"),
            ("日本語スキル", "説明テキスト für Straße", "~/.codex/skills/日本語スキル"),
            ("compact-proj", "Ignored in compact", ".codex/skills/compact-proj"),
        ] {
            let expected_full = agent_surfaces::estimate_entry_listing_tokens(
                PromptListingFormat::NameDescPath,
                name,
                desc,
                path,
            );
            let actual_full = estimate_tokens_from_lengths(
                PromptListingFormat::NameDescPath,
                name,
                desc.trim().chars().count(),
                path,
                None,
                None,
            );
            assert_eq!(actual_full, expected_full, "NameDescPath parity for {name}");

            let expected_compact = agent_surfaces::estimate_entry_listing_tokens(
                PromptListingFormat::CompactNamePath,
                name,
                desc,
                path,
            );
            let actual_compact = estimate_tokens_from_lengths(
                PromptListingFormat::CompactNamePath,
                name,
                desc.trim().chars().count(),
                path,
                None,
                None,
            );
            assert_eq!(
                actual_compact, expected_compact,
                "CompactNamePath parity for {name}"
            );
        }

        // 2. End-to-end parity across live evaluation and preview on a project-relative Codex skill.
        let project_root = scratch.path().join("my-proj");
        let proj_skill_dir = project_root.join(".agents/skills/unicode-日本語");
        write_skill(&proj_skill_dir, "unicode-日本語", "Ignored description", "");
        store
            .insert_project(&ProjectRecord {
                id: "proj-parity".to_string(),
                name: "my-proj".to_string(),
                path: project_root.to_string_lossy().to_string(),
                disabled_path: None,
                workspace_type: "project".to_string(),
                linked_agent_key: None,
                linked_agent_name: None,
                sort_order: 0,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();

        let report = evaluate_surface(
            &store,
            "codex",
            &EffectiveLoadOptions {
                project_id: Some("proj-parity".to_string()),
                include_vendor_tiers: false,
            },
        )
        .unwrap();
        let entry = report
            .entries
            .iter()
            .find(|e| e.frontmatter_name == "unicode-日本語")
            .expect("unicode-日本語 entry");
        let expected_proj_compact = agent_surfaces::estimate_entry_listing_tokens(
            PromptListingFormat::CompactNamePath,
            "unicode-日本語",
            "Ignored description",
            ".agents/skills/unicode-日本語",
        );
        assert_eq!(entry.estimated_tokens, expected_proj_compact);

        // Preview on empty delta agrees identically with live evaluation.
        let delta =
            preview_surface_with_delta(&report, &EffectiveLoadSimulationInput::default()).unwrap();
        assert_eq!(delta.after_tokens, expected_proj_compact);
        assert_eq!(delta.token_delta, 0);

        let _ = home;
    }
}
