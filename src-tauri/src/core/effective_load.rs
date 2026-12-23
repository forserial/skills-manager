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
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{File, Metadata, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use super::agent_surfaces::{
    self, AgentSurfaceSpec, CollisionPolicy, PromptListingFormat, SurfaceReadRoot, SurfaceRootKind,
};
use super::central_repo;
use super::deployment_diagnostics;
use super::error::AppError;
use super::hermes_profiles::{self, BundledManifest, HubLockIndex};
use super::ownership_classifier::{
    self, clean_link_target_display, OwnershipContext, UnmanagedEntryInput,
};
use super::skill_identity::{self, NonWakingPathStatus, PhysicalEntryId};
use super::skill_metadata;
use super::skill_store::{ProjectRecord, SkillStore};
use super::sync_engine::EntryKind;
use super::target_registry::{
    self, effective_home_dir, DeploymentRecord, DeploymentTargetRecord, OwnershipClass,
    StoredBrokenLinkIdentity, TargetEntryRecord, TargetKind,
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
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_link_target: Option<String>,
        #[serde(default)]
        expect_broken_link: bool,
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
    /// Display names of bound presets supplying this skill on the entry's root
    /// target (`target_id`), empty when unbound, unmanaged, or ad-hoc (`Wave 2`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub preset_provenance: Vec<String>,
    /// IDs of bound presets supplying this skill on the entry's root target.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bound_preset_ids: Vec<String>,
    /// True when the entry's root target has `>= 1` bound preset, the entry is
    /// a managed deployment on that target, and no bound preset supplies it
    /// (nor is it explicitly excluded).
    #[serde(default)]
    pub is_ad_hoc_on_bound_target: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remediations: Vec<EffectiveLoadActionHint>,
}

/// Immutable home/project prefix snapshot captured during live surface
/// evaluation so [`preview_surface_with_delta`] computes `CompactNamePath`
/// display paths in pure memory with zero filesystem or canonicalization
/// syscalls (`CODEX-W8-W3-5`, `CODEX-W8-W3-11`, `AGY-W8-W3-3`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayCompactionSnapshot {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_project_root: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_project_root: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_home: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_home: Option<String>,
}

/// Strictly read-only, non-waking `SKILL.md` comparison between two skill paths
/// for the Effective Load compare modal (`CODEX-W8-W3-12`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompareEffectiveSkillPathsDto {
    pub left_path: String,
    pub right_path: String,
    pub left_exists: bool,
    pub right_exists: bool,
    pub identical_content: bool,
    /// Tri-state verdict: `"identical"`, `"different"`, or `"incomplete"`.
    pub comparison_status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub right_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub right_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left_excerpt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub right_excerpt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_compaction: Option<DisplayCompactionSnapshot>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_path: Option<String>,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FastFileStat {
    file_len: u64,
    modified_stamp: Option<(u64, u32)>,
    is_dir: bool,
    is_reparse: bool,
    is_file: bool,
}

#[cfg(windows)]
fn stat_path_wide_ptr_no_follow(wide_ptr: *const u16) -> std::io::Result<FastFileStat> {
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileAttributesExW, GetFileExInfoStandard, WIN32_FILE_ATTRIBUTE_DATA,
    };
    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

    let mut data: WIN32_FILE_ATTRIBUTE_DATA = unsafe { std::mem::zeroed() };
    // SAFETY: `wide_ptr` is NUL-terminated UTF-16 valid for the call and
    // `data` is a valid out-pointer. `GetFileAttributesExW` queries attributes,
    // size, and mtime without opening a handle (`CODEX-W8-W2-18`).
    let ok = unsafe {
        GetFileAttributesExW(
            wide_ptr,
            GetFileExInfoStandard,
            &mut data as *mut _ as *mut _,
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    let attrs = data.dwFileAttributes;
    let is_reparse = (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0;
    let is_dir = (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0;
    let is_file = !is_reparse && !is_dir;
    let file_len = (u64::from(data.nFileSizeHigh) << 32) | u64::from(data.nFileSizeLow);
    let filetime =
        (u64::from(data.ftLastWriteTime.dwHighDateTime) << 32)
            | u64::from(data.ftLastWriteTime.dwLowDateTime);
    Ok(FastFileStat {
        file_len,
        modified_stamp: Some((filetime, 0)),
        is_dir,
        is_reparse,
        is_file,
    })
}

#[cfg(windows)]
fn stat_path_fast_no_follow(path: &Path) -> std::io::Result<FastFileStat> {
    use std::os::windows::ffi::OsStrExt;

    let mut stack_buf = [0u16; 512];
    let mut heap_buf: Vec<u16> = Vec::new();
    let mut len = 0usize;
    let mut overflow = false;
    for u in path.as_os_str().encode_wide() {
        if len + 1 < stack_buf.len() {
            stack_buf[len] = u;
            len += 1;
        } else {
            overflow = true;
            break;
        }
    }
    let wide_ptr = if !overflow {
        stack_buf[len] = 0;
        stack_buf.as_ptr()
    } else {
        heap_buf.extend(path.as_os_str().encode_wide());
        heap_buf.push(0);
        heap_buf.as_ptr()
    };

    stat_path_wide_ptr_no_follow(wide_ptr)
}

#[cfg(windows)]
fn encode_wide_dir_prefix(dir: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    let mut buf: Vec<u16> = dir.as_os_str().encode_wide().collect();
    if !matches!(buf.last(), Some(&0x005C) | Some(&0x002F)) {
        buf.push(b'\\' as u16);
    }
    buf
}

#[cfg(windows)]
fn stat_wide_child_with_suffix(
    wide_dir_prefix: &[u16],
    child_name_os: &std::ffi::OsStr,
    suffix: &[u16],
) -> std::io::Result<FastFileStat> {
    use std::os::windows::ffi::OsStrExt;

    let mut stack_buf = [0u16; 512];
    let mut heap_buf: Vec<u16> = Vec::new();
    let prefix_len = wide_dir_prefix.len();

    let mut pos = prefix_len;
    let mut overflow = prefix_len + suffix.len() > stack_buf.len();
    if !overflow {
        stack_buf[..prefix_len].copy_from_slice(wide_dir_prefix);
        for u in child_name_os.encode_wide() {
            if pos + suffix.len() < stack_buf.len() {
                stack_buf[pos] = u;
                pos += 1;
            } else {
                overflow = true;
                break;
            }
        }
    }

    let wide_ptr = if !overflow {
        stack_buf[pos..pos + suffix.len()].copy_from_slice(suffix);
        stack_buf.as_ptr()
    } else {
        heap_buf.extend_from_slice(wide_dir_prefix);
        heap_buf.extend(child_name_os.encode_wide());
        heap_buf.extend_from_slice(suffix);
        heap_buf.as_ptr()
    };

    stat_path_wide_ptr_no_follow(wide_ptr)
}

#[cfg(windows)]
fn find_skill_md_with_wide_prefix(
    wide_dir_prefix: &[u16],
    child_path: &Path,
    root_label: &str,
) -> SkillMdProbe {
    const UPPER_SUFFIX: [u16; 10] = [
        b'\\' as u16,
        b'S' as u16,
        b'K' as u16,
        b'I' as u16,
        b'L' as u16,
        b'L' as u16,
        b'.' as u16,
        b'm' as u16,
        b'd' as u16,
        0,
    ];
    const LOWER_SUFFIX: [u16; 10] = [
        b'\\' as u16,
        b's' as u16,
        b'k' as u16,
        b'i' as u16,
        b'l' as u16,
        b'l' as u16,
        b'.' as u16,
        b'm' as u16,
        b'd' as u16,
        0,
    ];

    let Some(child_name_os) = child_path.file_name() else {
        return find_skill_md_non_waking(child_path, root_label);
    };

    match stat_wide_child_with_suffix(wide_dir_prefix, child_name_os, &UPPER_SUFFIX) {
        Ok(stat) if !stat.is_reparse && stat.is_file => {
            SkillMdProbe::Found(child_path.join("SKILL.md"), Some(stat))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            // Preserve lowercase `skill.md` discovery on case-sensitive NTFS
            // folders and WSL UNC roots (`AGY-PR2-1`).
            match stat_wide_child_with_suffix(wide_dir_prefix, child_name_os, &LOWER_SUFFIX) {
                Ok(stat) if !stat.is_reparse && stat.is_file => {
                    SkillMdProbe::Found(child_path.join("skill.md"), Some(stat))
                }
                Err(lower_err) if lower_err.kind() == std::io::ErrorKind::NotFound => {
                    SkillMdProbe::NotFound
                }
                _ => find_skill_md_non_waking(child_path, root_label),
            }
        }
        _ => find_skill_md_non_waking(child_path, root_label),
    }
}

struct StatBatchWork {
    #[cfg(windows)]
    wide_dir_prefix: Vec<u16>,
    items: Vec<(usize, PathBuf)>,
    root_label: String,
    wsl_probe_pass: Option<hermes_profiles::WslProbePass>,
    cursor: std::sync::atomic::AtomicUsize,
    results: Mutex<Vec<(usize, SkillMdProbe)>>,
    completed: std::sync::atomic::AtomicUsize,
    done: std::sync::mpsc::SyncSender<()>,
}

/// Panic-safe RAII completion guard for a stat-pool worker processing a batch
/// (`AGY-PR2-3`): flushes any already-probed results and accounts for every
/// claimed item in `work.completed` on normal return OR thread unwind so the
/// caller's `done_rx.recv()` can never deadlock.
struct WorkerBatchGuard<'a> {
    work: &'a StatBatchWork,
    claimed: usize,
    local: Vec<(usize, SkillMdProbe)>,
}

impl<'a> WorkerBatchGuard<'a> {
    fn new(work: &'a StatBatchWork) -> Self {
        Self {
            work,
            claimed: 0,
            local: Vec::new(),
        }
    }

    fn record_claim(&mut self, count: usize) {
        self.claimed += count;
    }

    fn push_result(&mut self, idx: usize, probe: SkillMdProbe) {
        self.local.push((idx, probe));
    }
}

impl Drop for WorkerBatchGuard<'_> {
    fn drop(&mut self) {
        if !self.local.is_empty() {
            let mut guard = self
                .work
                .results
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.extend(self.local.drain(..));
        }
        if self.claimed > 0 {
            let prev = self
                .work
                .completed
                .fetch_add(self.claimed, std::sync::atomic::Ordering::AcqRel);
            if prev + self.claimed >= self.work.items.len() {
                let _ = self.work.done.try_send(());
            }
            self.claimed = 0;
        }
    }
}

struct StatWorkerPool {
    senders: Vec<std::sync::mpsc::SyncSender<std::sync::Arc<StatBatchWork>>>,
}

static STAT_WORKER_POOL: OnceLock<Mutex<StatWorkerPool>> = OnceLock::new();

fn stat_worker_pool() -> &'static Mutex<StatWorkerPool> {
    STAT_WORKER_POOL.get_or_init(|| {
        const WORKER_COUNT: usize = 12;
        let mut senders = Vec::with_capacity(WORKER_COUNT);
        for _ in 0..WORKER_COUNT {
            let (tx, rx) = std::sync::mpsc::sync_channel::<std::sync::Arc<StatBatchWork>>(4);
            let _ = std::thread::Builder::new()
                .name("sm-eval-stat".to_string())
                .spawn(move || {
                    while let Ok(work) = rx.recv() {
                        let run_batch = || {
                            const CHUNK: usize = 2;
                            let total = work.items.len();
                            let mut batch_guard = WorkerBatchGuard::new(&work);
                            loop {
                                let start = work
                                    .cursor
                                    .fetch_add(CHUNK, std::sync::atomic::Ordering::Relaxed);
                                if start >= total {
                                    break;
                                }
                                let end = (start + CHUNK).min(total);
                                batch_guard.record_claim(end - start);
                                for i in start..end {
                                    let (idx, ref child_path) = work.items[i];
                                    #[cfg(windows)]
                                    let probe = find_skill_md_with_wide_prefix(
                                        &work.wide_dir_prefix,
                                        child_path,
                                        &work.root_label,
                                    );
                                    #[cfg(not(windows))]
                                    let probe =
                                        find_skill_md_non_waking(child_path, &work.root_label);
                                    batch_guard.push_result(idx, probe);
                                }
                            }
                        };
                        if let Some(pass) = work.wsl_probe_pass.clone() {
                            hermes_profiles::with_shared_wsl_probe_pass(pass, run_batch);
                        } else {
                            run_batch();
                        }
                    }
                });
            senders.push(tx);
        }
        Mutex::new(StatWorkerPool { senders })
    })
}

fn probe_plain_dirs_parallel(
    #[cfg_attr(not(windows), allow(unused_variables))] parent_dir: &Path,
    resolved_children: &[(String, PathBuf, DirChildKind)],
    plain_indices: &[usize],
    root_label: &str,
    preprobed_plain: &mut [Option<SkillMdProbe>],
) {
    let total = plain_indices.len();
    if total == 0 {
        return;
    }
    let items: Vec<(usize, PathBuf)> = plain_indices
        .iter()
        .map(|&idx| (idx, resolved_children[idx].1.clone()))
        .collect();
    let (done_tx, done_rx) = std::sync::mpsc::sync_channel(1);
    let work = std::sync::Arc::new(StatBatchWork {
        #[cfg(windows)]
        wide_dir_prefix: encode_wide_dir_prefix(parent_dir),
        items,
        root_label: root_label.to_string(),
        wsl_probe_pass: hermes_profiles::current_wsl_probe_pass(),
        cursor: std::sync::atomic::AtomicUsize::new(0),
        results: Mutex::new(Vec::with_capacity(total)),
        completed: std::sync::atomic::AtomicUsize::new(0),
        done: done_tx,
    });

    if let Ok(pool) = stat_worker_pool().try_lock() {
        let worker_count = pool.senders.len().min(total.div_ceil(12)).max(2);
        for w in 0..worker_count {
            let _ = pool.senders[w].try_send(std::sync::Arc::clone(&work));
        }
    }

    // Calling thread participates in the same AtomicUsize work-stealing loop
    // and completion is tracked by completed item count (never waiting for
    // sleeping workers that grabbed 0 items).
    const CHUNK: usize = 2;
    let mut main_done = 0usize;
    loop {
        let start = work
            .cursor
            .fetch_add(CHUNK, std::sync::atomic::Ordering::Relaxed);
        if start >= total {
            break;
        }
        let end = (start + CHUNK).min(total);
        for i in start..end {
            let (idx, ref child_path) = work.items[i];
            #[cfg(windows)]
            let probe =
                find_skill_md_with_wide_prefix(&work.wide_dir_prefix, child_path, root_label);
            #[cfg(not(windows))]
            let probe = find_skill_md_non_waking(child_path, root_label);
            preprobed_plain[idx] = Some(probe);
            main_done += 1;
        }
    }

    let finished = if main_done > 0 {
        work.completed
            .fetch_add(main_done, std::sync::atomic::Ordering::AcqRel)
            + main_done
    } else {
        work.completed.load(std::sync::atomic::Ordering::Acquire)
    };
    if finished < total {
        let _ = done_rx.recv();
    }

    let mut results = work.results.lock().unwrap_or_else(|e| e.into_inner());
    for (idx, probe) in results.drain(..) {
        preprobed_plain[idx] = Some(probe);
    }
}

#[cfg(not(windows))]
fn stat_path_fast_no_follow(path: &Path) -> std::io::Result<FastFileStat> {
    let meta = std::fs::symlink_metadata(path)?;
    let ft = meta.file_type();
    let is_reparse = ft.is_symlink();
    let is_dir = ft.is_dir();
    let is_file = ft.is_file();
    let modified_stamp = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| (d.as_secs(), d.subsec_nanos()));
    Ok(FastFileStat {
        file_len: meta.len(),
        modified_stamp,
        is_dir,
        is_reparse,
        is_file,
    })
}

#[derive(Debug, Clone)]
struct CachedSkillFrontmatter {
    modified_stamp: Option<(u64, u32)>,
    file_len: u64,
    name: Option<String>,
    description_len: usize,
    disable_model_invocation: bool,
}

#[derive(Debug, Clone)]
struct ParsedSkillHeader {
    name: Option<String>,
    description_len: usize,
    disable_model_invocation: bool,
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

enum SkillMdProbe {
    Found(PathBuf, Option<FastFileStat>),
    NotFound,
    Skipped(RootSkipReasonDto),
}

/// Locate `SKILL.md` (preferred) or `skill.md` inside an already-validated real
/// directory using one lightweight no-handle stat (`GetFileAttributesExW` on
/// Windows, `lstat` on Unix) for ordinary regular files, while validating any
/// symlinked marker non-waking and rejecting non-regular files (`CODEX-W8-W2-10`,
/// `CODEX-W8-W2-18`).
fn find_skill_md_non_waking(validated_dir: &Path, root_label: &str) -> SkillMdProbe {
    let candidate_names: &[&str] = &["SKILL.md", "skill.md"];

    for candidate_name in candidate_names {
        let candidate = validated_dir.join(candidate_name);
        if skill_identity::has_test_offline_roots() {
            let candidate_str = candidate.to_string_lossy();
            if let Some(reason) = skill_identity::is_offline_or_stopped_wsl_path(&candidate_str) {
                return SkillMdProbe::Skipped(skip_reason_from_offline(
                    root_label,
                    Some(&candidate),
                    &reason,
                ));
            }
        }

        let stat = match stat_path_fast_no_follow(&candidate) {
            Ok(s) => s,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => {
                return SkillMdProbe::Skipped(RootSkipReasonDto {
                    root_label: root_label.to_string(),
                    path: Some(candidate.to_string_lossy().into_owned()),
                    kind: "unreadable_skill_marker".to_string(),
                    message: format!(
                        "Failed to inspect skill marker {}: {err}",
                        candidate.display()
                    ),
                });
            }
        };

        if !stat.is_reparse {
            if stat.is_file {
                return SkillMdProbe::Found(candidate, Some(stat));
            }
            return SkillMdProbe::Skipped(RootSkipReasonDto {
                root_label: root_label.to_string(),
                path: Some(candidate.to_string_lossy().into_owned()),
                kind: "unreadable_skill_marker".to_string(),
                message: format!(
                    "Skill marker is not a regular file: {}",
                    candidate.display()
                ),
            });
        }

        let candidate_str = candidate.to_string_lossy();

        match skill_identity::resolve_path_non_waking(&candidate, true, false) {
            NonWakingPathStatus::Resolved {
                resolved_path,
                is_dir: false,
                ..
            } => match stat_path_fast_no_follow(&resolved_path) {
                Ok(target_stat) if target_stat.is_file => {
                    return SkillMdProbe::Found(resolved_path, Some(target_stat));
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

enum FrontmatterFence<'a> {
    None,
    Closed(&'a str),
    Unclosed(&'a str),
}

fn inspect_yaml_frontmatter_fence(content: &str) -> FrontmatterFence<'_> {
    let text = content.strip_prefix('\u{feff}').unwrap_or(content);
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut cursor = 0usize;
    let mut yaml_start: Option<usize> = None;

    while cursor < len {
        let line_start = cursor;
        let line_end = match bytes[cursor..].iter().position(|&b| b == b'\n') {
            Some(rel) => {
                cursor += rel + 1;
                line_start + rel
            }
            None => {
                cursor = len;
                len
            }
        };

        let raw_line = &text[line_start..line_end];
        let line_body = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let fence = line_body.trim_end_matches([' ', '\t']);

        match yaml_start {
            None => {
                if line_body.trim().is_empty() {
                    continue;
                }
                if fence != "---" {
                    return FrontmatterFence::None;
                }
                yaml_start = Some(cursor);
            }
            Some(start) => {
                if fence == "---" || fence == "..." {
                    return FrontmatterFence::Closed(&text[start..line_start]);
                }
            }
        }
    }

    match yaml_start {
        Some(start) => FrontmatterFence::Unclosed(&text[start..]),
        None => FrontmatterFence::None,
    }
}

fn strip_yaml_inline_comment(line: &str) -> &str {
    let mut chars = line.char_indices().peekable();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut prev_was_ws = true;

    while let Some((idx, ch)) = chars.next() {
        if in_single {
            if ch == '\'' {
                if matches!(chars.peek(), Some(&(_, '\''))) {
                    chars.next();
                } else {
                    in_single = false;
                    prev_was_ws = false;
                }
            }
            continue;
        }
        if in_double {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
                prev_was_ws = false;
            }
            continue;
        }

        if ch == '#' && prev_was_ws {
            return line[..idx].trim_end_matches([' ', '\t', '\r']);
        }
        match ch {
            '\'' => {
                in_single = true;
                prev_was_ws = false;
            }
            '"' => {
                in_double = true;
                prev_was_ws = false;
            }
            ' ' | '\t' => prev_was_ws = true,
            _ => prev_was_ws = false,
        }
    }

    line.trim_end_matches([' ', '\t', '\r'])
}

fn is_invocation_directive_key(raw_key: &str) -> bool {
    let key = raw_key.trim();
    key.eq_ignore_ascii_case("disable-model-invocation")
        || key.eq_ignore_ascii_case("disable_model_invocation")
        || key.eq_ignore_ascii_case("allow-implicit-invocation")
        || key.eq_ignore_ascii_case("allow_implicit_invocation")
}

fn is_yaml_mapping_colon_boundary(after_colon: &str) -> bool {
    after_colon.is_empty() || matches!(after_colon.as_bytes()[0], b' ' | b'\t' | b'[' | b'{')
}

fn is_flow_mapping_colon_boundary(after_colon: &str) -> bool {
    after_colon.is_empty()
        || matches!(
            after_colon.as_bytes()[0],
            b' ' | b'\t' | b',' | b'}' | b']' | b'[' | b'{'
        )
}

fn strip_yaml_node_properties(raw: &str) -> &str {
    let mut rest = raw.trim_start_matches([' ', '\t']);
    let mut saw_anchor = false;
    let mut saw_tag = false;

    for _ in 0..2 {
        if let Some(after_amp) = rest.strip_prefix('&') {
            if saw_anchor {
                break;
            }
            let end = after_amp
                .find(|c: char| matches!(c, ' ' | '\t' | ',' | '[' | ']' | '{' | '}'))
                .unwrap_or(after_amp.len());
            if end == 0 {
                break;
            }
            let tail = &after_amp[end..];
            if !tail.is_empty() && !matches!(tail.as_bytes()[0], b' ' | b'\t') {
                break;
            }
            saw_anchor = true;
            rest = tail.trim_start_matches([' ', '\t']);
            continue;
        }

        if let Some(after_bang) = rest.strip_prefix('!') {
            if saw_tag {
                break;
            }
            let after_tag = if let Some(after_lt) = after_bang.strip_prefix('<') {
                let Some(close_idx) = after_lt.find('>') else {
                    break;
                };
                if close_idx == 0
                    || after_lt[..close_idx]
                        .chars()
                        .any(|c| matches!(c, ' ' | '\t'))
                {
                    break;
                }
                &after_lt[close_idx + 1..]
            } else {
                let end = after_bang
                    .find(|c: char| matches!(c, ' ' | '\t' | ',' | '[' | ']' | '{' | '}'))
                    .unwrap_or(after_bang.len());
                &after_bang[end..]
            };
            if !after_tag.is_empty() && !matches!(after_tag.as_bytes()[0], b' ' | b'\t') {
                break;
            }
            saw_tag = true;
            rest = after_tag.trim_start_matches([' ', '\t']);
            continue;
        }

        break;
    }

    rest
}

/// YAML 1.2 §7.3.3 (`ns-plain-first`): in block context, `-`, `?`, and `:`
/// begin an unquoted plain scalar when followed by a non-whitespace character,
/// and act as structural indicators only at end-of-input or before whitespace.
fn is_yaml_plain_scalar_start(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    match first {
        '-' | '?' | ':' => matches!(chars.next(), Some(next) if !matches!(next, ' ' | '\t')),
        '#' | '\'' | '"' | '{' | '[' | '}' | ']' | ',' | '&' | '!' | '*' | '|' | '>' | '%'
        | '@' | '`' => false,
        _ => true,
    }
}

fn parse_yaml_mapping_key_value_raw(line: &str) -> Option<(String, bool, &str)> {
    let trimmed = line.trim_start_matches([' ', '\t']);
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }

    if let Some(after_quote) = trimmed.strip_prefix('\'') {
        let mut key = String::new();
        let mut chars = after_quote.char_indices().peekable();
        while let Some((idx, ch)) = chars.next() {
            if ch == '\'' {
                if matches!(chars.peek(), Some(&(_, '\''))) {
                    chars.next();
                    key.push('\'');
                } else {
                    let rest = after_quote[idx + 1..].trim_start_matches([' ', '\t']);
                    let after_colon = rest.strip_prefix(':')?;
                    if !is_yaml_mapping_colon_boundary(after_colon) {
                        return None;
                    }
                    return Some((key, true, after_colon));
                }
            } else {
                key.push(ch);
            }
        }
        return None;
    }

    if let Some(after_quote) = trimmed.strip_prefix('"') {
        let mut key = String::new();
        let mut escaped = false;
        for (idx, ch) in after_quote.char_indices() {
            if escaped {
                key.push(ch);
                escaped = false;
                continue;
            }
            if ch == '\\' {
                escaped = true;
                continue;
            }
            if ch == '"' {
                let rest = after_quote[idx + 1..].trim_start_matches([' ', '\t']);
                let after_colon = rest.strip_prefix(':')?;
                if !is_yaml_mapping_colon_boundary(after_colon) {
                    return None;
                }
                return Some((key, true, after_colon));
            }
            key.push(ch);
        }
        return None;
    }

    if !is_yaml_plain_scalar_start(trimmed) {
        return None;
    }

    let mut prev_was_ws = false;
    for (idx, ch) in trimmed.char_indices() {
        if ch == '#' && prev_was_ws {
            return None;
        }
        if ch == ':' {
            let after_colon = &trimmed[idx + 1..];
            if is_yaml_mapping_colon_boundary(after_colon) {
                let key = trimmed[..idx].trim_end_matches([' ', '\t']);
                if key.is_empty() {
                    return None;
                }
                return Some((key.to_string(), false, after_colon));
            }
        }
        prev_was_ws = matches!(ch, ' ' | '\t');
    }

    None
}

fn is_plausible_frontmatter_key(key: &str) -> bool {
    let trimmed = key.trim();
    let rest = trimmed.strip_prefix(['?', ':', '-']).unwrap_or(trimmed);
    let mut chars = rest.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphanumeric() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

fn is_yaml_block_scalar_header(after_colon: &str) -> bool {
    let trimmed = after_colon.trim();
    let Some(rest) = trimmed
        .strip_prefix('|')
        .or_else(|| trimmed.strip_prefix('>'))
    else {
        return false;
    };
    rest.chars().all(|c| matches!(c, '+' | '-' | '1'..='9'))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum YamlQuoteState {
    None,
    Single,
    Double,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum YamlFlowContainer {
    Map {
        expecting_key: bool,
        is_target_scope: bool,
        is_root_map: bool,
        pending_policy_value: bool,
    },
    Seq,
}

fn parse_quoted_flow_token(text: &str) -> (Option<String>, usize, Option<YamlQuoteState>) {
    if let Some(after_quote) = text.strip_prefix('\'') {
        let mut token = String::new();
        let mut chars = after_quote.char_indices().peekable();
        while let Some((idx, ch)) = chars.next() {
            if ch == '\'' {
                if matches!(chars.peek(), Some(&(_, '\''))) {
                    chars.next();
                    token.push('\'');
                } else {
                    return (Some(token), 1 + idx + 1, None);
                }
            } else {
                token.push(ch);
            }
        }
        return (None, text.len(), Some(YamlQuoteState::Single));
    }

    if let Some(after_quote) = text.strip_prefix('"') {
        let mut token = String::new();
        let mut escaped = false;
        for (idx, ch) in after_quote.char_indices() {
            if escaped {
                token.push(ch);
                escaped = false;
                continue;
            }
            if ch == '\\' {
                escaped = true;
                continue;
            }
            if ch == '"' {
                return (Some(token), 1 + idx + 1, None);
            }
            token.push(ch);
        }
        return (None, text.len(), Some(YamlQuoteState::Double));
    }

    (None, 0, None)
}

/// Advance `quote_state` and `flow_stack` across a single line (or value tail),
/// returning `true` if an invocation directive key is declared inside a target-
/// scope flow mapping (root `{ ... }` or top-level `policy: { ... }`).
fn scan_yaml_flow_chars(
    text: &str,
    quote_state: &mut YamlQuoteState,
    flow_stack: &mut Vec<YamlFlowContainer>,
) -> bool {
    let mut cursor = 0usize;
    let len = text.len();
    let mut prev_was_ws = true;
    let mut at_scalar_start = true;

    while cursor < len {
        match *quote_state {
            YamlQuoteState::Single => {
                let mut chars = text[cursor..].char_indices().peekable();
                let mut closed_at = None;
                while let Some((rel, ch)) = chars.next() {
                    if ch == '\'' {
                        if matches!(chars.peek(), Some(&(_, '\''))) {
                            chars.next();
                        } else {
                            closed_at = Some(cursor + rel + 1);
                            break;
                        }
                    }
                }
                let Some(next_pos) = closed_at else {
                    return false;
                };
                *quote_state = YamlQuoteState::None;
                cursor = next_pos;
                prev_was_ws = false;
                at_scalar_start = false;
                if flow_stack.is_empty() {
                    return false;
                }
                continue;
            }
            YamlQuoteState::Double => {
                let mut escaped = false;
                let mut closed_at = None;
                for (rel, ch) in text[cursor..].char_indices() {
                    if escaped {
                        escaped = false;
                    } else if ch == '\\' {
                        escaped = true;
                    } else if ch == '"' {
                        closed_at = Some(cursor + rel + 1);
                        break;
                    }
                }
                let Some(next_pos) = closed_at else {
                    return false;
                };
                *quote_state = YamlQuoteState::None;
                cursor = next_pos;
                prev_was_ws = false;
                at_scalar_start = false;
                if flow_stack.is_empty() {
                    return false;
                }
                continue;
            }
            YamlQuoteState::None => {}
        }

        if flow_stack.is_empty() {
            return false;
        }

        let rest = &text[cursor..];
        let trimmed = rest.trim_start_matches([' ', '\t']);
        let ws_skipped = rest.len() - trimmed.len();
        if ws_skipped > 0 {
            cursor += ws_skipped;
            prev_was_ws = true;
        }
        if cursor >= len {
            return false;
        }

        let rest = &text[cursor..];
        let ch = rest.chars().next().unwrap();

        if ch == '#' && prev_was_ws {
            return false;
        }

        if at_scalar_start && matches!(ch, '&' | '!') {
            let after_props = strip_yaml_node_properties(rest);
            let props_len = rest.len() - after_props.len();
            if props_len > 0 {
                cursor += props_len;
                prev_was_ws = true;
                continue;
            }
        }

        let expecting_map_key = matches!(
            flow_stack.last(),
            Some(YamlFlowContainer::Map {
                expecting_key: true,
                ..
            })
        );

        if expecting_map_key {
            match ch {
                '}' => {
                    flow_stack.pop();
                    cursor += 1;
                    prev_was_ws = false;
                    at_scalar_start = false;
                }
                ',' => {
                    cursor += 1;
                    prev_was_ws = false;
                    at_scalar_start = true;
                }
                '{' => {
                    flow_stack.push(YamlFlowContainer::Map {
                        expecting_key: true,
                        is_target_scope: false,
                        is_root_map: false,
                        pending_policy_value: false,
                    });
                    cursor += 1;
                    prev_was_ws = false;
                    at_scalar_start = true;
                }
                '[' => {
                    flow_stack.push(YamlFlowContainer::Seq);
                    cursor += 1;
                    prev_was_ws = false;
                    at_scalar_start = true;
                }
                '\'' | '"' => {
                    let (maybe_key, consumed, unclosed_quote) = parse_quoted_flow_token(rest);
                    cursor += consumed;
                    prev_was_ws = false;
                    if let Some(q) = unclosed_quote {
                        *quote_state = q;
                        if let Some(YamlFlowContainer::Map { expecting_key, .. }) =
                            flow_stack.last_mut()
                        {
                            *expecting_key = false;
                        }
                        return false;
                    }
                    let after_ws = text[cursor..].trim_start_matches([' ', '\t']);
                    let ws_len = text[cursor..].len() - after_ws.len();
                    if after_ws.starts_with(':') {
                        if let Some(key) = maybe_key {
                            if let Some(YamlFlowContainer::Map {
                                expecting_key,
                                is_target_scope,
                                is_root_map,
                                pending_policy_value,
                            }) = flow_stack.last_mut()
                            {
                                if *is_target_scope && is_invocation_directive_key(&key) {
                                    return true;
                                }
                                *pending_policy_value =
                                    *is_root_map && key.eq_ignore_ascii_case("policy");
                                *expecting_key = false;
                            }
                        }
                        cursor += ws_len + 1;
                        prev_was_ws = false;
                        at_scalar_start = true;
                    }
                }
                _ => {
                    let mut end = rest.len();
                    let mut found_colon = false;
                    let mut key_prev_ws = false;
                    for (rel, c) in rest.char_indices() {
                        if c == ':' && is_flow_mapping_colon_boundary(&rest[rel + 1..]) {
                            end = rel;
                            found_colon = true;
                            break;
                        }
                        if matches!(c, ',' | '}' | ']' | '{' | '[') || (c == '#' && key_prev_ws) {
                            end = rel;
                            break;
                        }
                        key_prev_ws = matches!(c, ' ' | '\t');
                    }
                    let key = rest[..end].trim_end_matches([' ', '\t']);
                    if found_colon {
                        if let Some(YamlFlowContainer::Map {
                            expecting_key,
                            is_target_scope,
                            is_root_map,
                            pending_policy_value,
                        }) = flow_stack.last_mut()
                        {
                            if *is_target_scope && is_invocation_directive_key(key) {
                                return true;
                            }
                            *pending_policy_value =
                                *is_root_map && key.eq_ignore_ascii_case("policy");
                            *expecting_key = false;
                        }
                        cursor += end + 1;
                        prev_was_ws = false;
                        at_scalar_start = true;
                    } else if end > 0 {
                        cursor += end;
                        prev_was_ws = false;
                        at_scalar_start = false;
                    } else {
                        cursor += ch.len_utf8();
                        prev_was_ws = false;
                        at_scalar_start = false;
                    }
                }
            }
            continue;
        }

        match ch {
            '\'' if at_scalar_start => {
                *quote_state = YamlQuoteState::Single;
                cursor += 1;
                prev_was_ws = false;
                at_scalar_start = false;
            }
            '"' if at_scalar_start => {
                *quote_state = YamlQuoteState::Double;
                cursor += 1;
                prev_was_ws = false;
                at_scalar_start = false;
            }
            '{' => {
                let child_is_policy = match flow_stack.last_mut() {
                    Some(YamlFlowContainer::Map {
                        pending_policy_value,
                        ..
                    }) => std::mem::take(pending_policy_value),
                    _ => false,
                };
                flow_stack.push(YamlFlowContainer::Map {
                    expecting_key: true,
                    is_target_scope: child_is_policy,
                    is_root_map: false,
                    pending_policy_value: false,
                });
                cursor += 1;
                prev_was_ws = false;
                at_scalar_start = true;
            }
            '[' => {
                if let Some(YamlFlowContainer::Map {
                    pending_policy_value,
                    ..
                }) = flow_stack.last_mut()
                {
                    *pending_policy_value = false;
                }
                flow_stack.push(YamlFlowContainer::Seq);
                cursor += 1;
                prev_was_ws = false;
                at_scalar_start = true;
            }
            '}' => {
                if matches!(flow_stack.last(), Some(YamlFlowContainer::Map { .. })) {
                    flow_stack.pop();
                }
                cursor += 1;
                prev_was_ws = false;
                at_scalar_start = false;
            }
            ']' => {
                if matches!(flow_stack.last(), Some(YamlFlowContainer::Seq)) {
                    flow_stack.pop();
                }
                cursor += 1;
                prev_was_ws = false;
                at_scalar_start = false;
            }
            ',' => {
                if let Some(YamlFlowContainer::Map {
                    expecting_key,
                    pending_policy_value,
                    ..
                }) = flow_stack.last_mut()
                {
                    *expecting_key = true;
                    *pending_policy_value = false;
                }
                cursor += 1;
                prev_was_ws = false;
                at_scalar_start = true;
            }
            _ => {
                if let Some(YamlFlowContainer::Map {
                    pending_policy_value,
                    ..
                }) = flow_stack.last_mut()
                {
                    *pending_policy_value = false;
                }
                cursor += ch.len_utf8();
                prev_was_ws = false;
                at_scalar_start = false;
            }
        }
    }

    false
}

/// Inspect a YAML block value tail so multiline quoted scalars and flow
/// collections propagate state onto subsequent lines without mistaking an
/// apostrophe inside a plain scalar (e.g. `Don't`) for a quoted string.
fn scan_yaml_block_value(
    raw_value: &str,
    is_policy_value: bool,
    quote_state: &mut YamlQuoteState,
    flow_stack: &mut Vec<YamlFlowContainer>,
) -> bool {
    let trimmed = strip_yaml_node_properties(raw_value);
    let Some(first) = trimmed.chars().next() else {
        return false;
    };
    match first {
        '"' => {
            *quote_state = YamlQuoteState::Double;
            scan_yaml_flow_chars(&trimmed[1..], quote_state, flow_stack)
        }
        '\'' => {
            *quote_state = YamlQuoteState::Single;
            scan_yaml_flow_chars(&trimmed[1..], quote_state, flow_stack)
        }
        '{' => {
            flow_stack.push(YamlFlowContainer::Map {
                expecting_key: true,
                is_target_scope: is_policy_value,
                is_root_map: false,
                pending_policy_value: false,
            });
            scan_yaml_flow_chars(&trimmed[1..], quote_state, flow_stack)
        }
        '[' => {
            flow_stack.push(YamlFlowContainer::Seq);
            scan_yaml_flow_chars(&trimmed[1..], quote_state, flow_stack)
        }
        _ => false,
    }
}

fn yaml_mapping_declares_invocation_key(map: &serde_yaml::Mapping) -> bool {
    for (key_val, val) in map {
        let Some(key) = key_val.as_str() else {
            continue;
        };
        if is_invocation_directive_key(key) {
            return true;
        }
        if key.eq_ignore_ascii_case("policy") {
            if let Some(policy_map) = val.as_mapping() {
                if policy_map
                    .keys()
                    .filter_map(|k| k.as_str())
                    .any(is_invocation_directive_key)
                {
                    return true;
                }
            }
        }
    }
    false
}

fn is_yaml_explicit_key_indicator(s: &str) -> Option<&str> {
    if s == "?" {
        Some("")
    } else {
        s.strip_prefix("? ").or_else(|| s.strip_prefix("?\t"))
    }
}

fn is_yaml_explicit_value_indicator(s: &str) -> Option<&str> {
    if s == ":" {
        Some("")
    } else {
        s.strip_prefix(": ").or_else(|| s.strip_prefix(":\t"))
    }
}

fn parse_yaml_scalar_key(raw: &str) -> Option<(String, bool)> {
    let after_props = strip_yaml_node_properties(raw);
    if after_props.is_empty() || after_props.starts_with('#') {
        return None;
    }
    if after_props.starts_with('\'') || after_props.starts_with('"') {
        let (maybe_key, consumed, unclosed) = parse_quoted_flow_token(after_props);
        if unclosed.is_some() {
            return None;
        }
        let trailing = strip_yaml_inline_comment(&after_props[consumed..]).trim();
        if trailing.is_empty() {
            return maybe_key.map(|k| (k, true));
        }
        return None;
    }
    let no_comment = strip_yaml_inline_comment(after_props).trim();
    if no_comment.is_empty() {
        return None;
    }
    if !is_yaml_plain_scalar_start(no_comment) {
        return None;
    }
    if parse_yaml_mapping_key_value_raw(no_comment).is_some() {
        return None;
    }
    Some((no_comment.to_string(), false))
}

#[derive(Debug, Clone, Copy)]
struct PendingExplicitEntry {
    indent: usize,
    key_is_root_policy: bool,
    awaiting_bare_key: bool,
}

fn scan_yaml_inline_tail(
    raw_tail: &str,
    parent_indent: usize,
    is_policy_value: bool,
    awaiting_indented_value: &mut Option<(usize, bool)>,
    block_scalar_parent_indent: &mut Option<usize>,
    quote_state: &mut YamlQuoteState,
    flow_stack: &mut Vec<YamlFlowContainer>,
) -> bool {
    let after_props = strip_yaml_node_properties(raw_tail);
    let no_comment = strip_yaml_inline_comment(after_props).trim();
    if no_comment.is_empty() {
        *awaiting_indented_value = Some((parent_indent, is_policy_value));
        false
    } else if is_yaml_block_scalar_header(no_comment) {
        *awaiting_indented_value = None;
        *block_scalar_parent_indent = Some(parent_indent);
        false
    } else {
        scan_yaml_block_value(after_props, is_policy_value, quote_state, flow_stack)
    }
}

/// Cross-line YAML context scanner used for malformed entries that
/// `serde_yaml::from_str` cannot parse. Preserves quote state, block scalars,
/// explicit `?` / `:` block-mapping entries, and flow collections across
/// newlines so multiline descriptions never look like top-level keys, while
/// still detecting root and `policy` invocation directives in malformed or
/// unclosed frontmatter.
fn yaml_fallback_declares_invocation_key(body: &str, is_unclosed_fence: bool) -> bool {
    let mut quote_state = YamlQuoteState::None;
    let mut flow_stack: Vec<YamlFlowContainer> = Vec::new();
    let mut block_scalar_parent_indent: Option<usize> = None;
    let mut in_policy_block: Option<Option<usize>> = None;
    let mut allow_indentless_seq_at_col0 = false;
    // `(parent_indent, is_direct_root_policy_value)` for an empty-valued
    // mapping key or bare sequence item whose value starts on a later line.
    let mut awaiting_indented_value: Option<(usize, bool)> = None;
    let mut pending_explicit_entry: Option<PendingExplicitEntry> = None;

    for raw_line in body.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);

        if quote_state != YamlQuoteState::None || !flow_stack.is_empty() {
            if scan_yaml_flow_chars(line, &mut quote_state, &mut flow_stack) {
                return true;
            }
            continue;
        }

        let trimmed_start = line.trim_start_matches([' ', '\t']);
        if trimmed_start.is_empty() || trimmed_start.starts_with('#') {
            continue;
        }
        let indent = line.len() - trimmed_start.len();

        if let Some(parent_indent) = block_scalar_parent_indent {
            if indent > parent_indent {
                continue;
            }
            block_scalar_parent_indent = None;
        }

        let after_props = strip_yaml_node_properties(trimmed_start);
        if indent == 0 && after_props.starts_with('{') {
            in_policy_block = None;
            allow_indentless_seq_at_col0 = false;
            awaiting_indented_value = None;
            pending_explicit_entry = None;
            flow_stack.push(YamlFlowContainer::Map {
                expecting_key: true,
                is_target_scope: true,
                is_root_map: true,
                pending_policy_value: false,
            });
            if scan_yaml_flow_chars(&after_props[1..], &mut quote_state, &mut flow_stack) {
                return true;
            }
            continue;
        }

        let is_seq_item = trimmed_start == "-"
            || trimmed_start.starts_with("- ")
            || trimmed_start.starts_with("-\t");
        if is_seq_item {
            awaiting_indented_value = None;
            if let Some(entry) = pending_explicit_entry.as_mut() {
                if indent < entry.indent {
                    pending_explicit_entry = None;
                } else {
                    entry.awaiting_bare_key = false;
                }
            }
            // A `-` at column 0, directly under `policy:` before any block
            // mapping key, or dedented outside `policy:` means `policy` is a
            // sequence (or has ended), not a direct `policy` mapping.
            if indent == 0
                || matches!(in_policy_block, Some(None))
                || matches!(in_policy_block, Some(Some(p_indent)) if indent < p_indent)
            {
                in_policy_block = None;
            }
            if indent == 0 && is_unclosed_fence && !allow_indentless_seq_at_col0 {
                return false;
            }
            let after_dash = trimmed_start[1..].trim_start_matches([' ', '\t']);
            let after_dash_props = strip_yaml_node_properties(after_dash);
            let tail = match parse_yaml_mapping_key_value_raw(after_dash_props) {
                Some((_, _, val)) => val,
                None => after_dash_props,
            };
            if scan_yaml_inline_tail(
                tail,
                indent,
                false,
                &mut awaiting_indented_value,
                &mut block_scalar_parent_indent,
                &mut quote_state,
                &mut flow_stack,
            ) {
                return true;
            }
            continue;
        }

        if indent == 0 {
            if let Some(key_rest) = is_yaml_explicit_key_indicator(trimmed_start) {
                in_policy_block = None;
                allow_indentless_seq_at_col0 = false;
                awaiting_indented_value = None;

                let key_after_props = strip_yaml_node_properties(key_rest);
                let key_no_comment = strip_yaml_inline_comment(key_after_props).trim();
                if key_no_comment.is_empty() {
                    pending_explicit_entry = Some(PendingExplicitEntry {
                        indent: 0,
                        key_is_root_policy: false,
                        awaiting_bare_key: true,
                    });
                    awaiting_indented_value = Some((0, false));
                    allow_indentless_seq_at_col0 = true;
                } else {
                    let mut key_is_root_policy = false;
                    if let Some((key, was_quoted)) = parse_yaml_scalar_key(key_after_props) {
                        if is_unclosed_fence && !was_quoted && !is_plausible_frontmatter_key(&key) {
                            return false;
                        }
                        if is_invocation_directive_key(&key) {
                            return true;
                        }
                        key_is_root_policy = key.eq_ignore_ascii_case("policy");
                    }
                    pending_explicit_entry = Some(PendingExplicitEntry {
                        indent: 0,
                        key_is_root_policy,
                        awaiting_bare_key: false,
                    });
                    let tail = match parse_yaml_mapping_key_value_raw(key_after_props) {
                        Some((_, _, sub_val)) => sub_val,
                        None => key_after_props,
                    };
                    if scan_yaml_inline_tail(
                        tail,
                        0,
                        false,
                        &mut awaiting_indented_value,
                        &mut block_scalar_parent_indent,
                        &mut quote_state,
                        &mut flow_stack,
                    ) {
                        return true;
                    }
                }
                continue;
            }

            if let Some(val_rest) = is_yaml_explicit_value_indicator(trimmed_start) {
                let is_policy = pending_explicit_entry
                    .is_some_and(|entry| entry.indent == 0 && entry.key_is_root_policy);
                pending_explicit_entry = None;
                in_policy_block = None;
                allow_indentless_seq_at_col0 = false;
                awaiting_indented_value = None;

                let val_after_props = strip_yaml_node_properties(val_rest);
                let val_no_comment = strip_yaml_inline_comment(val_after_props).trim();
                if val_no_comment.is_empty() {
                    awaiting_indented_value = Some((0, is_policy));
                    allow_indentless_seq_at_col0 = true;
                    if is_policy {
                        in_policy_block = Some(None);
                    }
                } else if is_yaml_block_scalar_header(val_no_comment) {
                    block_scalar_parent_indent = Some(0);
                } else if let Some((sub_key, _, sub_val)) =
                    parse_yaml_mapping_key_value_raw(val_after_props)
                {
                    let sub_indent = line.len() - val_after_props.len();
                    if is_policy {
                        if is_invocation_directive_key(&sub_key) {
                            return true;
                        }
                        in_policy_block = Some(Some(sub_indent));
                    }
                    if scan_yaml_inline_tail(
                        sub_val,
                        sub_indent,
                        false,
                        &mut awaiting_indented_value,
                        &mut block_scalar_parent_indent,
                        &mut quote_state,
                        &mut flow_stack,
                    ) {
                        return true;
                    }
                } else if scan_yaml_block_value(
                    val_after_props,
                    is_policy,
                    &mut quote_state,
                    &mut flow_stack,
                ) {
                    return true;
                }
                continue;
            }

            pending_explicit_entry = None;
            in_policy_block = None;
            allow_indentless_seq_at_col0 = false;
            awaiting_indented_value = None;

            if let Some((key, was_quoted, raw_val)) = parse_yaml_mapping_key_value_raw(line) {
                if is_unclosed_fence && !was_quoted && !is_plausible_frontmatter_key(&key) {
                    return false;
                }
                if is_invocation_directive_key(&key) {
                    return true;
                }
                let val_after_props = strip_yaml_node_properties(raw_val);
                let val_no_comment = strip_yaml_inline_comment(val_after_props).trim();
                let is_policy = key.eq_ignore_ascii_case("policy");
                if val_no_comment.is_empty() {
                    awaiting_indented_value = Some((0, is_policy));
                    allow_indentless_seq_at_col0 = true;
                    if is_policy {
                        in_policy_block = Some(None);
                    }
                } else if is_yaml_block_scalar_header(val_no_comment) {
                    block_scalar_parent_indent = Some(0);
                } else if scan_yaml_block_value(
                    val_after_props,
                    is_policy,
                    &mut quote_state,
                    &mut flow_stack,
                ) {
                    return true;
                }
                continue;
            }

            if is_unclosed_fence {
                return false;
            }
            if after_props.starts_with('"')
                || after_props.starts_with('\'')
                || after_props.starts_with('[')
            {
                let _ = scan_yaml_block_value(after_props, false, &mut quote_state, &mut flow_stack);
            }
            continue;
        }

        if pending_explicit_entry.is_some_and(|entry| indent < entry.indent) {
            pending_explicit_entry = None;
        }

        let consumed_props = after_props.len() < trimmed_start.len();
        let after_props_no_comment = strip_yaml_inline_comment(after_props).trim();
        if awaiting_indented_value.is_some() && consumed_props && after_props_no_comment.is_empty()
        {
            continue;
        }

        let was_awaiting_indented_value = awaiting_indented_value.take();
        let is_direct_policy_value =
            was_awaiting_indented_value.is_some_and(|(_, is_direct_policy)| is_direct_policy);

        if let Some(key_rest) = is_yaml_explicit_key_indicator(after_props) {
            // `?` proves this indented block is a YAML block mapping, never a
            // scalar or sequence, so lock `policy:` mapping indentation here.
            let in_direct_policy_scope = match in_policy_block {
                Some(None) => {
                    in_policy_block = Some(Some(indent));
                    true
                }
                Some(Some(policy_indent)) if indent < policy_indent => {
                    in_policy_block = None;
                    false
                }
                Some(Some(policy_indent)) => indent == policy_indent,
                None => false,
            };

            let key_after_props = strip_yaml_node_properties(key_rest);
            let key_no_comment = strip_yaml_inline_comment(key_after_props).trim();
            if key_no_comment.is_empty() {
                pending_explicit_entry = Some(PendingExplicitEntry {
                    indent,
                    key_is_root_policy: false,
                    awaiting_bare_key: in_direct_policy_scope,
                });
                awaiting_indented_value = Some((indent, false));
            } else {
                if let Some((key, _)) = parse_yaml_scalar_key(key_after_props) {
                    if in_direct_policy_scope && is_invocation_directive_key(&key) {
                        return true;
                    }
                }
                pending_explicit_entry = Some(PendingExplicitEntry {
                    indent,
                    key_is_root_policy: false,
                    awaiting_bare_key: false,
                });
                awaiting_indented_value = Some((indent, false));
                let tail = match parse_yaml_mapping_key_value_raw(key_after_props) {
                    Some((_, _, sub_val)) => sub_val,
                    None => key_after_props,
                };
                if scan_yaml_inline_tail(
                    tail,
                    indent,
                    false,
                    &mut awaiting_indented_value,
                    &mut block_scalar_parent_indent,
                    &mut quote_state,
                    &mut flow_stack,
                ) {
                    return true;
                }
            }
            continue;
        }

        if let Some(val_rest) = is_yaml_explicit_value_indicator(after_props) {
            if pending_explicit_entry.is_some_and(|entry| entry.indent == indent) {
                pending_explicit_entry = None;
            }
            match in_policy_block {
                Some(None) => in_policy_block = Some(Some(indent)),
                Some(Some(policy_indent)) if indent < policy_indent => in_policy_block = None,
                _ => {}
            }

            let val_after_props = strip_yaml_node_properties(val_rest);
            let tail = match parse_yaml_mapping_key_value_raw(val_after_props) {
                Some((_, _, sub_val)) => sub_val,
                None => val_after_props,
            };
            if scan_yaml_inline_tail(
                tail,
                indent,
                false,
                &mut awaiting_indented_value,
                &mut block_scalar_parent_indent,
                &mut quote_state,
                &mut flow_stack,
            ) {
                return true;
            }
            continue;
        }

        // Check pending indented flow collections and block-scalar headers
        // before attempting block mapping key parsing so `{...}` directly under
        // `policy:` preserves immediate policy scope without leaking to sequence
        // items or nested subkeys.
        if after_props.starts_with('{') || after_props.starts_with('[') {
            if let Some(entry) = pending_explicit_entry.as_mut() {
                if indent > entry.indent {
                    entry.awaiting_bare_key = false;
                }
            }
            if is_direct_policy_value || matches!(in_policy_block, Some(None)) {
                in_policy_block = None;
            }
            if scan_yaml_block_value(
                after_props,
                is_direct_policy_value,
                &mut quote_state,
                &mut flow_stack,
            ) {
                return true;
            }
            continue;
        }

        if let Some((parent_indent, _)) = was_awaiting_indented_value {
            if is_yaml_block_scalar_header(after_props_no_comment) {
                if let Some(entry) = pending_explicit_entry.as_mut() {
                    if indent > entry.indent {
                        entry.awaiting_bare_key = false;
                    }
                }
                if is_direct_policy_value {
                    in_policy_block = None;
                }
                block_scalar_parent_indent = Some(parent_indent);
                continue;
            }
        }

        if let Some((key, _, raw_val)) = parse_yaml_mapping_key_value_raw(after_props) {
            if let Some(entry) = pending_explicit_entry.as_mut() {
                if indent > entry.indent {
                    entry.awaiting_bare_key = false;
                }
            }
            let in_direct_policy_scope = match in_policy_block {
                Some(None) => {
                    in_policy_block = Some(Some(indent));
                    true
                }
                Some(Some(policy_indent)) if indent < policy_indent => {
                    in_policy_block = None;
                    false
                }
                Some(Some(policy_indent)) => indent == policy_indent,
                None => false,
            };
            if in_direct_policy_scope && is_invocation_directive_key(&key) {
                return true;
            }
            if scan_yaml_inline_tail(
                raw_val,
                indent,
                false,
                &mut awaiting_indented_value,
                &mut block_scalar_parent_indent,
                &mut quote_state,
                &mut flow_stack,
            ) {
                return true;
            }
        } else {
            if let Some(entry) = pending_explicit_entry.as_mut() {
                if entry.awaiting_bare_key && indent > entry.indent {
                    entry.awaiting_bare_key = false;
                    if let Some((key, _)) = parse_yaml_scalar_key(after_props) {
                        if is_invocation_directive_key(&key) {
                            return true;
                        }
                        if entry.indent == 0 && key.eq_ignore_ascii_case("policy") {
                            entry.key_is_root_policy = true;
                        }
                    }
                }
            }
            if is_direct_policy_value || matches!(in_policy_block, Some(None)) {
                in_policy_block = None;
            }
            if was_awaiting_indented_value.is_some()
                && scan_yaml_block_value(after_props, false, &mut quote_state, &mut flow_stack)
            {
                return true;
            }
        }
    }

    false
}

/// Split malformed YAML frontmatter at top-level (`indent == 0`) entry
/// boundaries without breaking open quotes, flow collections, block scalars,
/// indentless sequences owned by a column-0 key, or `? ... / : ...` pairs.
/// Stops before Markdown prose when `is_unclosed_fence` is `true`.
fn partition_yaml_top_level_entries(body: &str, is_unclosed_fence: bool) -> Vec<&str> {
    let mut entries: Vec<&str> = Vec::new();
    let mut current_entry_start: Option<usize> = None;

    let mut quote_state = YamlQuoteState::None;
    let mut flow_stack: Vec<YamlFlowContainer> = Vec::new();
    let mut block_scalar_parent_indent: Option<usize> = None;
    let mut awaiting_indented_value: Option<(usize, bool)> = None;
    let mut allow_indentless_seq_at_col0 = false;
    let mut pending_root_explicit_key = false;
    let mut in_root_seq = false;

    let bytes = body.as_bytes();
    let len = bytes.len();
    let mut cursor = 0usize;

    while cursor < len {
        let line_start = cursor;
        let line_end = match bytes[cursor..].iter().position(|&b| b == b'\n') {
            Some(rel) => {
                cursor += rel + 1;
                line_start + rel
            }
            None => {
                cursor = len;
                len
            }
        };
        let raw_line = &body[line_start..line_end];
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);

        if quote_state != YamlQuoteState::None || !flow_stack.is_empty() {
            let _ = scan_yaml_flow_chars(line, &mut quote_state, &mut flow_stack);
            continue;
        }

        let trimmed_start = line.trim_start_matches([' ', '\t']);
        if trimmed_start.is_empty() || trimmed_start.starts_with('#') {
            continue;
        }
        let indent = line.len() - trimmed_start.len();

        if let Some(parent_indent) = block_scalar_parent_indent {
            if indent > parent_indent {
                continue;
            }
            block_scalar_parent_indent = None;
        }

        let after_props = strip_yaml_node_properties(trimmed_start);
        let is_seq_item = trimmed_start == "-"
            || trimmed_start.starts_with("- ")
            || trimmed_start.starts_with("-\t");

        if indent == 0 {
            if after_props.starts_with('{') {
                if let Some(start) = current_entry_start.replace(line_start) {
                    entries.push(&body[start..line_start]);
                }
                allow_indentless_seq_at_col0 = false;
                pending_root_explicit_key = false;
                awaiting_indented_value = None;
                in_root_seq = false;
                flow_stack.push(YamlFlowContainer::Map {
                    expecting_key: true,
                    is_target_scope: false,
                    is_root_map: false,
                    pending_policy_value: false,
                });
                let _ = scan_yaml_flow_chars(&after_props[1..], &mut quote_state, &mut flow_stack);
                continue;
            }

            if is_seq_item {
                if !allow_indentless_seq_at_col0 {
                    if is_unclosed_fence {
                        if let Some(start) = current_entry_start.take() {
                            entries.push(&body[start..line_start]);
                        }
                        break;
                    }
                    if !in_root_seq {
                        if let Some(start) = current_entry_start.replace(line_start) {
                            entries.push(&body[start..line_start]);
                        }
                        in_root_seq = true;
                        pending_root_explicit_key = false;
                    }
                }
                awaiting_indented_value = None;
                let after_dash = trimmed_start[1..].trim_start_matches([' ', '\t']);
                let after_dash_props = strip_yaml_node_properties(after_dash);
                let tail = match parse_yaml_mapping_key_value_raw(after_dash_props) {
                    Some((_, _, val)) => val,
                    None => after_dash_props,
                };
                let _ = scan_yaml_inline_tail(
                    tail,
                    0,
                    false,
                    &mut awaiting_indented_value,
                    &mut block_scalar_parent_indent,
                    &mut quote_state,
                    &mut flow_stack,
                );
                continue;
            }

            in_root_seq = false;

            if let Some(key_rest) = is_yaml_explicit_key_indicator(trimmed_start) {
                let key_after_props = strip_yaml_node_properties(key_rest);
                if let Some((key, was_quoted)) = parse_yaml_scalar_key(key_after_props) {
                    if is_unclosed_fence && !was_quoted && !is_plausible_frontmatter_key(&key) {
                        if let Some(start) = current_entry_start.take() {
                            entries.push(&body[start..line_start]);
                        }
                        break;
                    }
                }
                if let Some(start) = current_entry_start.replace(line_start) {
                    entries.push(&body[start..line_start]);
                }
                pending_root_explicit_key = true;
                awaiting_indented_value = None;

                let key_no_comment = strip_yaml_inline_comment(key_after_props).trim();
                allow_indentless_seq_at_col0 = key_no_comment.is_empty();
                let tail = match parse_yaml_mapping_key_value_raw(key_after_props) {
                    Some((_, _, sub_val)) => sub_val,
                    None => key_after_props,
                };
                let _ = scan_yaml_inline_tail(
                    tail,
                    0,
                    false,
                    &mut awaiting_indented_value,
                    &mut block_scalar_parent_indent,
                    &mut quote_state,
                    &mut flow_stack,
                );
                continue;
            }

            if let Some(val_rest) = is_yaml_explicit_value_indicator(trimmed_start) {
                if pending_root_explicit_key {
                    pending_root_explicit_key = false;
                } else if let Some(start) = current_entry_start.replace(line_start) {
                    entries.push(&body[start..line_start]);
                }
                awaiting_indented_value = None;

                let val_after_props = strip_yaml_node_properties(val_rest);
                let val_no_comment = strip_yaml_inline_comment(val_after_props).trim();
                allow_indentless_seq_at_col0 = val_no_comment.is_empty();
                let tail = match parse_yaml_mapping_key_value_raw(val_after_props) {
                    Some((_, _, sub_val)) => sub_val,
                    None => val_after_props,
                };
                let _ = scan_yaml_inline_tail(
                    tail,
                    0,
                    false,
                    &mut awaiting_indented_value,
                    &mut block_scalar_parent_indent,
                    &mut quote_state,
                    &mut flow_stack,
                );
                continue;
            }

            pending_root_explicit_key = false;
            allow_indentless_seq_at_col0 = false;
            awaiting_indented_value = None;

            if let Some((key, was_quoted, raw_val)) = parse_yaml_mapping_key_value_raw(line) {
                if is_unclosed_fence && !was_quoted && !is_plausible_frontmatter_key(&key) {
                    if let Some(start) = current_entry_start.take() {
                        entries.push(&body[start..line_start]);
                    }
                    break;
                }
                if let Some(start) = current_entry_start.replace(line_start) {
                    entries.push(&body[start..line_start]);
                }
                let val_after_props = strip_yaml_node_properties(raw_val);
                let val_no_comment = strip_yaml_inline_comment(val_after_props).trim();
                allow_indentless_seq_at_col0 = val_no_comment.is_empty();
                let _ = scan_yaml_inline_tail(
                    raw_val,
                    0,
                    false,
                    &mut awaiting_indented_value,
                    &mut block_scalar_parent_indent,
                    &mut quote_state,
                    &mut flow_stack,
                );
                continue;
            }

            if is_unclosed_fence {
                if let Some(start) = current_entry_start.take() {
                    entries.push(&body[start..line_start]);
                }
                break;
            }
            if let Some(start) = current_entry_start.replace(line_start) {
                entries.push(&body[start..line_start]);
            }
            if after_props.starts_with('"')
                || after_props.starts_with('\'')
                || after_props.starts_with('[')
            {
                let _ = scan_yaml_block_value(after_props, false, &mut quote_state, &mut flow_stack);
            }
            continue;
        }

        if current_entry_start.is_none() {
            current_entry_start = Some(line_start);
        }

        if is_seq_item {
            awaiting_indented_value = None;
            let after_dash = trimmed_start[1..].trim_start_matches([' ', '\t']);
            let after_dash_props = strip_yaml_node_properties(after_dash);
            let tail = match parse_yaml_mapping_key_value_raw(after_dash_props) {
                Some((_, _, val)) => val,
                None => after_dash_props,
            };
            let _ = scan_yaml_inline_tail(
                tail,
                indent,
                false,
                &mut awaiting_indented_value,
                &mut block_scalar_parent_indent,
                &mut quote_state,
                &mut flow_stack,
            );
            continue;
        }

        let consumed_props = after_props.len() < trimmed_start.len();
        let after_props_no_comment = strip_yaml_inline_comment(after_props).trim();
        if awaiting_indented_value.is_some() && consumed_props && after_props_no_comment.is_empty()
        {
            continue;
        }

        let was_awaiting_indented_value = awaiting_indented_value.take();

        if let Some(rest) = is_yaml_explicit_key_indicator(after_props)
            .or_else(|| is_yaml_explicit_value_indicator(after_props))
        {
            let rest_after_props = strip_yaml_node_properties(rest);
            let tail = match parse_yaml_mapping_key_value_raw(rest_after_props) {
                Some((_, _, sub_val)) => sub_val,
                None => rest_after_props,
            };
            let _ = scan_yaml_inline_tail(
                tail,
                indent,
                false,
                &mut awaiting_indented_value,
                &mut block_scalar_parent_indent,
                &mut quote_state,
                &mut flow_stack,
            );
            continue;
        }

        if after_props.starts_with('{') || after_props.starts_with('[') {
            let _ = scan_yaml_block_value(after_props, false, &mut quote_state, &mut flow_stack);
            continue;
        }

        if let Some((parent_indent, _)) = was_awaiting_indented_value {
            if is_yaml_block_scalar_header(after_props_no_comment) {
                block_scalar_parent_indent = Some(parent_indent);
                continue;
            }
        }

        if let Some((_, _, raw_val)) = parse_yaml_mapping_key_value_raw(after_props) {
            let _ = scan_yaml_inline_tail(
                raw_val,
                indent,
                false,
                &mut awaiting_indented_value,
                &mut block_scalar_parent_indent,
                &mut quote_state,
                &mut flow_stack,
            );
        } else if was_awaiting_indented_value.is_some() {
            let _ = scan_yaml_block_value(after_props, false, &mut quote_state, &mut flow_stack);
        }
    }

    if let Some(start) = current_entry_start {
        entries.push(&body[start..len]);
    }
    entries
}

fn format_yaml_slice_as_seq_item(slice: &str, ensure_trailing_newline: bool) -> String {
    let has_trailing_nl = slice.ends_with('\n');
    let mut out = String::with_capacity(slice.len() + 32);
    out.push_str("-\n");
    let mut first = true;
    for raw_line in slice.split_terminator('\n') {
        if !first {
            out.push('\n');
        }
        first = false;
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if !line.is_empty() {
            out.push_str("  ");
            out.push_str(line);
        }
    }
    if has_trailing_nl || ensure_trailing_newline {
        out.push('\n');
    }
    out
}

/// When whole-document `serde_yaml::from_str` fails (e.g. an unrelated sibling
/// field like `other: one: two` is malformed), evaluate every valid top-level
/// entry (and cross-entry `&anchor` / `*alias` pairs strictly in source order)
/// with `serde_yaml` itself for exact YAML 1.2 parity, and run the stateful
/// fallback scanner only on entries whose own syntax failed `serde_yaml`.
///
/// Preceding anchor-defining slices and each candidate `*alias` slice are
/// wrapped as separate elements of a synthetic YAML block sequence (`-\n  ...`)
/// so distinct typed keys (`'1'` vs `1`, `'true'` vs `true`, `'null'` vs
/// `null`, `1.0` vs `1`), duplicate keys, and root flow mappings never collide
/// while preserving document-scoped YAML 1.2 source-order anchor rebinding.
fn partition_and_check_valid_yaml_entries(body: &str, is_unclosed_fence: bool) -> bool {
    let slices = partition_yaml_top_level_entries(body, is_unclosed_fence);
    if slices.is_empty() {
        return false;
    }

    let mut preceding_anchor_items: Vec<String> = Vec::new();

    for slice in slices {
        if let Ok(val) = serde_yaml::from_str::<serde_yaml::Value>(slice) {
            if val
                .as_mapping()
                .is_some_and(yaml_mapping_declares_invocation_key)
            {
                return true;
            }
            if slice.contains('&') {
                preceding_anchor_items.push(format_yaml_slice_as_seq_item(slice, true));
            }
            continue;
        }

        if slice.contains('*') && !preceding_anchor_items.is_empty() {
            let candidate_item = format_yaml_slice_as_seq_item(slice, false);
            let mut seq_doc = String::with_capacity(
                preceding_anchor_items
                    .iter()
                    .map(String::len)
                    .sum::<usize>()
                    + candidate_item.len(),
            );
            for item in &preceding_anchor_items {
                seq_doc.push_str(item);
            }
            seq_doc.push_str(&candidate_item);

            if let Ok(serde_yaml::Value::Sequence(items)) =
                serde_yaml::from_str::<serde_yaml::Value>(&seq_doc)
            {
                if items
                    .last()
                    .and_then(serde_yaml::Value::as_mapping)
                    .is_some_and(yaml_mapping_declares_invocation_key)
                {
                    return true;
                }
                if slice.contains('&') {
                    let mut item = candidate_item;
                    if !item.ends_with('\n') {
                        item.push('\n');
                    }
                    preceding_anchor_items.push(item);
                }
                continue;
            }
        }

        if yaml_fallback_declares_invocation_key(slice, is_unclosed_fence) {
            return true;
        }
    }

    false
}

/// Strictly validate declared invocation-gating fields in `SKILL.md` YAML
/// frontmatter (`CODEX-W8-W2-10`): if `disable-model-invocation` /
/// `disable_model_invocation` or `allow_implicit_invocation` /
/// `allow-implicit-invocation` (top-level or under `policy`) is declared with a
/// non-boolean value, inside malformed YAML, or inside an unclosed frontmatter
/// fence, fail closed instead of falling back to defaults and miscounting the
/// skill as visible. Prose horizontal rules, values, and `#` comments that
/// merely mention those names are never flagged.
fn validate_skill_md_invocation_frontmatter(content: &str) -> Result<(), String> {
    let yaml_str = match inspect_yaml_frontmatter_fence(content) {
        FrontmatterFence::None => return Ok(()),
        FrontmatterFence::Unclosed(body) => {
            let declares_invocation = match serde_yaml::from_str::<serde_yaml::Value>(body) {
                Ok(val) => val
                    .as_mapping()
                    .is_some_and(yaml_mapping_declares_invocation_key),
                Err(_) => partition_and_check_valid_yaml_entries(body, true),
            };
            if declares_invocation {
                return Err(
                    "SKILL.md frontmatter declares invocation metadata inside an unclosed '---' fence"
                        .to_string(),
                );
            }
            return Ok(());
        }
        FrontmatterFence::Closed(body) => body,
    };

    let yaml = match serde_yaml::from_str::<serde_yaml::Value>(yaml_str) {
        Ok(val) => val,
        Err(err) => {
            if partition_and_check_valid_yaml_entries(yaml_str, false) {
                return Err(format!(
                    "SKILL.md frontmatter declares invalid invocation metadata: {err}"
                ));
            }
            return Ok(());
        }
    };
    if yaml.is_null() {
        return Ok(());
    }
    let Some(map) = yaml.as_mapping() else {
        if yaml_fallback_declares_invocation_key(yaml_str, false) {
            return Err(
                "SKILL.md frontmatter with invocation metadata must be a YAML mapping".to_string(),
            );
        }
        return Ok(());
    };

    for (key_val, val) in map {
        let Some(key) = key_val.as_str() else {
            continue;
        };
        if is_invocation_directive_key(key) && val.as_bool().is_none() {
            return Err(format!(
                "SKILL.md frontmatter declares non-boolean '{key}'"
            ));
        }
        if key.eq_ignore_ascii_case("policy") {
            if let Some(policy_map) = val.as_mapping() {
                for (pkey_val, pval) in policy_map {
                    let Some(pkey) = pkey_val.as_str() else {
                        continue;
                    };
                    if (pkey.eq_ignore_ascii_case("allow_implicit_invocation")
                        || pkey.eq_ignore_ascii_case("allow-implicit-invocation"))
                        && pval.as_bool().is_none()
                    {
                        return Err(format!(
                            "SKILL.md frontmatter declares non-boolean 'policy.{pkey}'"
                        ));
                    }
                }
            }
        }
    }

    Ok(())
}

/// Read and parse `SKILL.md` frontmatter from an already-validated regular file
/// path using the process-wide `(path, mtime, size)` stat cache. Fails closed
/// (`Err((kind, msg))`) on unreadable, oversized, non-regular files, or
/// non-boolean invocation metadata (`CODEX-W8-W2-10`, `CODEX-W8-W2-18`).
fn read_frontmatter_cached(
    validated_skill_md: &Path,
    preloaded_stat: Option<FastFileStat>,
) -> Result<ParsedSkillHeader, (&'static str, String)> {
    let stat = match preloaded_stat {
        Some(s) => s,
        None => stat_path_fast_no_follow(validated_skill_md).map_err(|err| {
            (
                "unreadable_skill_marker",
                format!(
                    "Failed to stat skill marker {}: {err}",
                    validated_skill_md.display()
                ),
            )
        })?,
    };
    if !stat.is_file {
        return Err((
            "unreadable_skill_marker",
            format!(
                "Skill marker is not a regular file: {}",
                validated_skill_md.display()
            ),
        ));
    }
    if stat.file_len > MAX_SKILL_MD_BYTES {
        return Err((
            "unreadable_skill_marker",
            format!(
                "Skill marker exceeds {MAX_SKILL_MD_BYTES}-byte limit: {}",
                validated_skill_md.display()
            ),
        ));
    }

    if stat.modified_stamp.is_some() {
        let guard = frontmatter_cache()
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        if let Some(cached) = guard.get(validated_skill_md) {
            if cached.modified_stamp == stat.modified_stamp && cached.file_len == stat.file_len {
                return Ok(ParsedSkillHeader {
                    name: cached.name.clone(),
                    description_len: cached.description_len,
                    disable_model_invocation: cached.disable_model_invocation,
                });
            }
        }
    }

    read_frontmatter_uncached_and_store(validated_skill_md, stat)
}

fn read_frontmatter_uncached_and_store(
    validated_skill_md: &Path,
    stat: FastFileStat,
) -> Result<ParsedSkillHeader, (&'static str, String)> {
    let buf = read_regular_file_checked(validated_skill_md, MAX_SKILL_MD_BYTES, None).map_err(
        |err| match err {
            RegularFileReadError::NotFound => (
                "unreadable_skill_marker",
                format!("Skill marker disappeared: {}", validated_skill_md.display()),
            ),
            RegularFileReadError::NotRegularFile => (
                "unreadable_skill_marker",
                format!(
                    "Skill marker is not a regular file: {}",
                    validated_skill_md.display()
                ),
            ),
            RegularFileReadError::TooLarge => (
                "unreadable_skill_marker",
                format!(
                    "Skill marker exceeds {MAX_SKILL_MD_BYTES}-byte limit: {}",
                    validated_skill_md.display()
                ),
            ),
            RegularFileReadError::Io(io_err) => (
                "unreadable_skill_marker",
                format!(
                    "Failed to read skill marker {}: {io_err}",
                    validated_skill_md.display()
                ),
            ),
        },
    )?;
    let content = String::from_utf8_lossy(&buf);
    validate_skill_md_invocation_frontmatter(&content)
        .map_err(|msg| ("invalid_invocation_metadata", msg))?;
    let parsed = skill_metadata::parse_frontmatter(&content);
    let description_len = parsed
        .description
        .as_deref()
        .map(|d| {
            let trimmed = d.trim();
            if trimmed.is_ascii() {
                trimmed.len()
            } else {
                trimmed.chars().count()
            }
        })
        .unwrap_or(0);
    let header = ParsedSkillHeader {
        name: parsed.name,
        description_len,
        disable_model_invocation: parsed.disable_model_invocation,
    };

    if stat.modified_stamp.is_some() {
        let mut guard = frontmatter_cache()
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        if guard.len() >= FRONTMATTER_CACHE_MAX_ENTRIES && !guard.contains_key(validated_skill_md) {
            guard.clear();
        }
        guard.insert(
            validated_skill_md.to_path_buf(),
            CachedSkillFrontmatter {
                modified_stamp: stat.modified_stamp,
                file_len: stat.file_len,
                name: header.name.clone(),
                description_len: header.description_len,
                disable_model_invocation: header.disable_model_invocation,
            },
        );
    }

    Ok(header)
}

/// Batch lookup of warm frontmatter headers under a SINGLE mutex lock,
/// avoiding N lock/unlock pairs on warm evaluations (`CODEX-W8-W2-18`).
fn batch_lookup_cached_frontmatters(
    candidates: &[DiskSkillCandidate],
) -> Vec<Option<ParsedSkillHeader>> {
    let mut results: Vec<Option<ParsedSkillHeader>> = vec![None; candidates.len()];
    let guard = frontmatter_cache()
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    for (idx, cand) in candidates.iter().enumerate() {
        let (Some(ref path), Some(stat)) = (&cand.skill_md_path, cand.skill_md_stat) else {
            continue;
        };
        if !stat.is_file || stat.file_len > MAX_SKILL_MD_BYTES || stat.modified_stamp.is_none() {
            continue;
        }
        if let Some(cached) = guard.get(path) {
            if cached.modified_stamp == stat.modified_stamp && cached.file_len == stat.file_len {
                results[idx] = Some(ParsedSkillHeader {
                    name: cached.name.clone(),
                    description_len: cached.description_len,
                    disable_model_invocation: cached.disable_model_invocation,
                });
            }
        }
    }
    results
}

/// Inspect Codex `<skill_dir>/agents/openai.yaml` when present and fail closed
/// on unreadable files, invalid YAML, or non-boolean `allow_implicit_invocation`
/// (`CODEX-W8-W2-10`). Returns `Ok(Some(true))` when implicit invocation is
/// disabled, `Ok(Some(false))` when allowed, `Ok(None)` when absent.
fn read_codex_openai_yaml_dmi(
    resolved_skill_dir: &Path,
    root_label: &str,
) -> Result<Option<bool>, RootSkipReasonDto> {
    let agents_dir = resolved_skill_dir.join("agents");
    let openai_yaml = agents_dir.join("openai.yaml");
    if !skill_identity::has_test_offline_roots() {
        match stat_path_fast_no_follow(&agents_dir) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Ok(dir_stat) if !dir_stat.is_reparse && dir_stat.is_dir => {
                if matches!(
                    stat_path_fast_no_follow(&openai_yaml),
                    Err(ref err) if err.kind() == std::io::ErrorKind::NotFound
                ) {
                    return Ok(None);
                }
            }
            // Intermediate `agents` reparse point, non-dir, or stat error:
            // validate component-by-component via `read_text_file_non_waking`
            // so a symlinked `agents` dir never wakes stopped WSL or touches an
            // offline root (`AGY-PR2-2`).
            _ => {}
        }
    }

    let raw = match read_text_file_non_waking(&openai_yaml, root_label, MAX_VENDOR_CONFIG_BYTES) {
        SafeFileRead::NotFound => return Ok(None),
        SafeFileRead::Skipped(mut reason) => {
            reason.kind = "invalid_invocation_metadata".to_string();
            return Err(reason);
        }
        SafeFileRead::Content(text) => text,
    };

    let yaml: serde_yaml::Value = serde_yaml::from_str(&raw).map_err(|err| RootSkipReasonDto {
        root_label: root_label.to_string(),
        path: Some(openai_yaml.to_string_lossy().to_string()),
        kind: "invalid_invocation_metadata".to_string(),
        message: format!("Failed to parse {}: {err}", openai_yaml.display()),
    })?;
    let Some(map) = yaml.as_mapping() else {
        return Err(RootSkipReasonDto {
            root_label: root_label.to_string(),
            path: Some(openai_yaml.to_string_lossy().to_string()),
            kind: "invalid_invocation_metadata".to_string(),
            message: format!("{} must be a YAML mapping", openai_yaml.display()),
        });
    };

    let mut disabled = false;
    for key in ["allow_implicit_invocation", "allow-implicit-invocation"] {
        if let Some(val) = map.get(serde_yaml::Value::String(key.to_string())) {
            match val.as_bool() {
                Some(false) => disabled = true,
                Some(true) => {}
                None => {
                    return Err(RootSkipReasonDto {
                        root_label: root_label.to_string(),
                        path: Some(openai_yaml.to_string_lossy().to_string()),
                        kind: "invalid_invocation_metadata".to_string(),
                        message: format!(
                            "{} declares non-boolean '{key}'",
                            openai_yaml.display()
                        ),
                    });
                }
            }
        }
    }

    if let Some(policy_val) = map.get(serde_yaml::Value::String("policy".to_string())) {
        let Some(policy_map) = policy_val.as_mapping() else {
            return Err(RootSkipReasonDto {
                root_label: root_label.to_string(),
                path: Some(openai_yaml.to_string_lossy().to_string()),
                kind: "invalid_invocation_metadata".to_string(),
                message: format!(
                    "{} declares non-mapping 'policy'",
                    openai_yaml.display()
                ),
            });
        };
        for key in ["allow_implicit_invocation", "allow-implicit-invocation"] {
            if let Some(val) = policy_map.get(serde_yaml::Value::String(key.to_string())) {
                match val.as_bool() {
                    Some(false) => disabled = true,
                    Some(true) => {}
                    None => {
                        return Err(RootSkipReasonDto {
                            root_label: root_label.to_string(),
                            path: Some(openai_yaml.to_string_lossy().to_string()),
                            kind: "invalid_invocation_metadata".to_string(),
                            message: format!(
                                "{} declares non-boolean 'policy.{key}'",
                                openai_yaml.display()
                            ),
                        });
                    }
                }
            }
        }
    }

    Ok(Some(disabled))
}

// ── Public Entry Points ──

/// Evaluate the effective skill load and context budget for a single surface.
pub fn evaluate_surface(
    store: &SkillStore,
    surface_id: &str,
    opts: &EffectiveLoadOptions,
) -> Result<EffectiveLoadReportDto, AppError> {
    hermes_profiles::with_wsl_probe_pass(|| {
        let snapshot = EvalStoreSnapshot::load(store, opts.project_id.as_deref())?;
        let surface = agent_surfaces::get_agent_surface_with_targets(
            store,
            surface_id,
            &snapshot.all_targets,
            Some(&snapshot.surface_overrides),
        )
        .map_err(|err| AppError::internal(format!("{err:#}")))?
        .ok_or_else(|| AppError::not_found(format!("Unknown agent surface: {surface_id}")))?;
        Ok(evaluate_surface_with_snapshot(
            store, &snapshot, &surface, opts,
        ))
    })
}

/// Evaluate the effective skill load across all visible (non-hidden) surfaces.
pub fn evaluate_all_surfaces(
    store: &SkillStore,
    opts: &EffectiveLoadOptions,
) -> Result<Vec<EffectiveLoadReportDto>, AppError> {
    hermes_profiles::with_wsl_probe_pass(|| {
        let snapshot = EvalStoreSnapshot::load(store, opts.project_id.as_deref())?;
        let surfaces = agent_surfaces::list_agent_surfaces(store, false)
            .map_err(|err| AppError::internal(format!("{err:#}")))?;
        Ok(surfaces
            .iter()
            .map(|surface| evaluate_surface_with_snapshot(store, &snapshot, surface, opts))
            .collect())
    })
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

struct SharedWinner<'a> {
    entry_index: usize,
    path: &'a str,
    skill_id: Option<&'a str>,
    resolved_target_identity: Option<&'a str>,
}

fn precedence_entries_are_distinct(
    winner: &SharedWinner<'_>,
    candidate: &PrecedenceInput<'_>,
) -> bool {
    match (winner.skill_id, candidate.skill_id) {
        (Some(wa), Some(wb)) => return wa != wb,
        (Some(_), None) | (None, Some(_)) => return true,
        (None, None) => {}
    }
    match (
        winner.resolved_target_identity,
        candidate.resolved_target_identity,
    ) {
        (Some(da), Some(db)) => da != db,
        _ => winner.path != candidate.path,
    }
}

/// Single shared precedence, collision, DMI, and token-budget pass used by both
/// live surface evaluation and pure delta previews (`CODEX-W8-W2-8`, `CODEX-W8-W3-5`).
///
/// Pure in memory: performs ZERO filesystem or canonicalization syscalls by
/// reading all display-path compaction prefixes from `compaction_snapshot`.
fn resolve_precedence_and_tokens<'a>(
    items: &'a [PrecedenceInput<'a>],
    collision_policy: CollisionPolicy,
    honors_disable_model_invocation: bool,
    prompt_format: PromptListingFormat,
    compaction_snapshot: &DisplayCompactionSnapshot,
) -> Vec<PrecedenceResolution> {
    let mut winners: HashMap<&'a str, SharedWinner<'a>> = HashMap::with_capacity(items.len());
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
                        shadowed_by_path = Some(winner.path.to_string());
                        if precedence_entries_are_distinct(winner, item) {
                            has_name_collision = true;
                        }
                        EffectiveEntryStatus::Shadowed
                    } else {
                        winners.insert(
                            item.normalized_key,
                            SharedWinner {
                                entry_index: idx,
                                path: item.path,
                                skill_id: item.skill_id,
                                resolved_target_identity: item.resolved_target_identity,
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
                        shadowed_by_path = Some(first.path.to_string());
                        if precedence_entries_are_distinct(first, item) {
                            has_name_collision = true;
                        }
                        EffectiveEntryStatus::DuplicateLoaded
                    } else {
                        winners.insert(
                            item.normalized_key,
                            SharedWinner {
                                entry_index: idx,
                                path: item.path,
                                skill_id: item.skill_id,
                                resolved_target_identity: item.resolved_target_identity,
                            },
                        );
                        EffectiveEntryStatus::Active
                    }
                }
                CollisionPolicy::NamespacedVendor => {
                    if !item.is_vendor_tier {
                        if let Some(winner) = winners.get(item.normalized_key) {
                            shadowed_by_path = Some(winner.path.to_string());
                            if precedence_entries_are_distinct(winner, item) {
                                has_name_collision = true;
                            }
                            EffectiveEntryStatus::Shadowed
                        } else {
                            winners.insert(
                                item.normalized_key,
                                SharedWinner {
                                    entry_index: idx,
                                    path: item.path,
                                    skill_id: item.skill_id,
                                    resolved_target_identity: item.resolved_target_identity,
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
                            vendor_collision_user_path = Some(user_winner.path.to_string());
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
            estimate_tokens_from_lengths_with_snapshot(
                prompt_format,
                item.frontmatter_name,
                item.description_len,
                item.path,
                compaction_snapshot,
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
    let compaction_snapshot = base.display_compaction.clone().unwrap_or_else(|| {
        let project_root = base
            .project_root_path
            .as_deref()
            .map(PathBuf::from)
            .or_else(|| infer_project_root_from_roots(&base.roots));
        DisplayCompactionSnapshot {
            raw_project_root: project_root.map(|p| p.to_string_lossy().to_string()),
            resolved_project_root: None,
            raw_home: effective_home_dir().map(|p| p.to_string_lossy().to_string()),
            resolved_home: None,
        }
    });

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

    // Tiered exact-first slot matching (`CODEX-W8-W2-8`, `AGY-W8-W2-10`):
    //   Tier 1: `skill_id` match on the target
    //   Tier 2: exact normalized `relative_path` match on the target (so
    //           removing root `"handoff"` leaves `"team/handoff"` untouched)
    //   Tier 3: unique bare-leaf `slug` fallback ONLY when `needle` contains no
    //           `/` AND zero entries matched Tier 1/Tier 2 AND exactly 1 entry
    //           has that leaf slug
    for removal in &delta.removals {
        let needle = removal.slug_or_skill_id.trim();
        if needle.is_empty() {
            continue;
        }
        // Scope removals to the exact selected root (`CODEX-W9-W1-6`) so a
        // multi-root surface carrying the same skill on both project and global
        // roots never removes the wrong root's entry.
        let matched_root_rank = find_root_by_target_or_path(
            &base.roots,
            removal.target_id.as_deref(),
            removal.root_path.as_deref(),
        )
        .map(|r| r.rank);
        if removal.root_path.is_some() && matched_root_rank.is_none() {
            continue;
        }
        let matches_root = |entry: &SimulatedEntry| -> bool {
            if let Some(rank) = matched_root_rank {
                entry.source_root_rank == rank
            } else if let Some(tid) = removal.target_id.as_deref() {
                entry.target_id.as_deref() == Some(tid)
            } else {
                true
            }
        };

        let norm_needle = target_registry::normalize_relative_path(needle);
        let needle_has_sep = norm_needle.contains('/');

        let matching_indices: Vec<usize> = {
            let tier1: Vec<usize> = working
                .iter()
                .enumerate()
                .filter(|(_, entry)| {
                    matches_root(entry) && entry.skill_id.as_deref() == Some(needle)
                })
                .map(|(idx, _)| idx)
                .collect();
            if !tier1.is_empty() {
                tier1
            } else {
                let tier2: Vec<usize> = working
                    .iter()
                    .enumerate()
                    .filter(|(_, entry)| {
                        matches_root(entry)
                            && target_registry::normalize_relative_path(&entry.relative_path)
                                == norm_needle
                    })
                    .map(|(idx, _)| idx)
                    .collect();
                if !tier2.is_empty() {
                    tier2
                } else if !needle_has_sep {
                    let tier3: Vec<usize> = working
                        .iter()
                        .enumerate()
                        .filter(|(_, entry)| matches_root(entry) && entry.slug == needle)
                        .map(|(idx, _)| idx)
                        .collect();
                    if tier3.len() == 1 {
                        tier3
                    } else {
                        Vec::new()
                    }
                } else {
                    Vec::new()
                }
            }
        };

        if !matching_indices.is_empty() {
            let remove_set: HashSet<usize> = matching_indices.into_iter().collect();
            let mut idx = 0usize;
            working.retain(|_| {
                let keep = !remove_set.contains(&idx);
                idx += 1;
                keep
            });
        }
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
        &compaction_snapshot,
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

fn find_root_by_target_or_path<'a>(
    roots: &'a [EvaluatedSurfaceRootDto],
    target_id: Option<&str>,
    root_path: Option<&str>,
) -> Option<&'a EvaluatedSurfaceRootDto> {
    if let Some(tid) = target_id {
        if let Some(found) = roots.iter().find(|r| r.target_id.as_deref() == Some(tid)) {
            return Some(found);
        }
    }
    if let Some(root_path) = root_path {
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

fn find_root_for_simulation<'a>(
    roots: &'a [EvaluatedSurfaceRootDto],
    addition: &SimulatedSkillAddition,
) -> Option<&'a EvaluatedSurfaceRootDto> {
    find_root_by_target_or_path(
        roots,
        addition.target_id.as_deref(),
        addition.root_path.as_deref(),
    )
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
    skill_central_paths: HashMap<String, String>,
    deployments_by_target: HashMap<String, Vec<DeploymentRecord>>,
    entries_by_target: HashMap<String, Vec<TargetEntryRecord>>,
    broken_link_identities: BTreeMap<String, StoredBrokenLinkIdentity>,
    surface_overrides: agent_surfaces::SurfaceOverridesMap,
    preset_provenance: super::preset_bindings::TargetPresetProvenanceSnapshot,
    effective_home: Option<PathBuf>,
    central_skills_dir: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct EvalStoreSnapshotKey {
    store_instance_id: u64,
    data_version: i64,
    total_changes: i64,
    schema_version: i64,
    project_id: Option<String>,
    effective_home: Option<PathBuf>,
    central_skills_dir: PathBuf,
}

static EVAL_SNAPSHOT_CACHE: OnceLock<Mutex<Vec<(EvalStoreSnapshotKey, std::sync::Arc<EvalStoreSnapshot>)>>> =
    OnceLock::new();

fn eval_snapshot_cache(
) -> &'static Mutex<Vec<(EvalStoreSnapshotKey, std::sync::Arc<EvalStoreSnapshot>)>> {
    EVAL_SNAPSHOT_CACHE.get_or_init(|| Mutex::new(Vec::with_capacity(4)))
}

impl EvalStoreSnapshot {
    fn load(store: &SkillStore, project_id: Option<&str>) -> Result<std::sync::Arc<Self>, AppError> {
        let normalized_project_id = project_id
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_string);
        let effective_home = effective_home_dir();
        let central_skills_dir = central_repo::skills_dir();
        let store_instance_id = store.instance_id();

        let (data_version, total_changes, schema_version) = store
            .in_read_transaction(|conn| {
                let data_version: i64 =
                    conn.query_row("PRAGMA data_version", [], |row| row.get(0))?;
                let schema_version: i64 =
                    conn.query_row("PRAGMA schema_version", [], |row| row.get(0))?;
                let total_changes: i64 = conn
                    .prepare_cached("SELECT total_changes()")?
                    .query_row([], |row| row.get(0))?;
                Ok((data_version, total_changes, schema_version))
            })
            .map_err(AppError::db)?;

        let cache_key = EvalStoreSnapshotKey {
            store_instance_id,
            data_version,
            total_changes,
            schema_version,
            project_id: normalized_project_id.clone(),
            effective_home: effective_home.clone(),
            central_skills_dir: central_skills_dir.clone(),
        };

        {
            let guard = eval_snapshot_cache()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some((_, cached)) = guard.iter().find(|(k, _)| *k == cache_key) {
                return Ok(std::sync::Arc::clone(cached));
            }
        }

        let (
            project,
            all_targets,
            target_effective_dirs,
            deployments_by_target,
            entries_by_target,
            broken_link_identities,
            skill_central_paths,
            surface_overrides_raw,
            preset_provenance,
            post_data_version,
            post_total_changes,
            post_schema_version,
        ) = store
            .in_read_transaction(|conn| {
                use rusqlite::OptionalExtension;
                let project = match normalized_project_id.as_deref() {
                    Some(pid) => conn
                        .prepare_cached(
                            "SELECT id, name, path, workspace_type, linked_agent_key, \
                             linked_agent_name, disabled_path, sort_order, created_at, updated_at \
                             FROM projects WHERE id = ?1",
                        )?
                        .query_row(rusqlite::params![pid], |row| {
                            Ok(ProjectRecord {
                                id: row.get(0)?,
                                name: row.get(1)?,
                                path: row.get(2)?,
                                workspace_type: row.get(3)?,
                                linked_agent_key: row.get(4)?,
                                linked_agent_name: row.get(5)?,
                                disabled_path: row.get(6)?,
                                sort_order: row.get(7)?,
                                created_at: row.get(8)?,
                                updated_at: row.get(9)?,
                            })
                        })
                        .optional()?,
                    None => None,
                };
                let tool_settings =
                    super::tool_adapters::GlobalToolSettingsSnapshot::read_in_conn(conn)?;
                let targets = target_registry::list_deployment_targets_in_conn(conn)?;
                let mut eff_dirs = HashMap::with_capacity(targets.len());
                for target in &targets {
                    let eff = skill_identity::effective_target_skills_dir_from_settings(
                        &tool_settings,
                        target,
                    );
                    eff_dirs.insert(target.id.clone(), eff);
                }
                let mut deps_by_target: HashMap<String, Vec<DeploymentRecord>> =
                    HashMap::with_capacity(targets.len());
                for dep in target_registry::list_all_target_deployments_in_conn(conn)? {
                    deps_by_target
                        .entry(dep.target_id.clone())
                        .or_default()
                        .push(dep);
                }
                let mut entries_map: HashMap<String, Vec<TargetEntryRecord>> =
                    HashMap::with_capacity(targets.len());
                for entry in target_registry::list_target_entries_in_conn(conn, None)? {
                    entries_map
                        .entry(entry.target_id.clone())
                        .or_default()
                        .push(entry);
                }
                let broken_ids = target_registry::read_broken_link_identities_in_conn(conn)?;
                let mut skill_paths: HashMap<String, String> = HashMap::new();
                {
                    let mut stmt = conn.prepare_cached("SELECT id, central_path FROM skills")?;
                    let rows = stmt.query_map([], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })?;
                    for row in rows {
                        let (id, central_path) = row?;
                        skill_paths.insert(id, central_path);
                    }
                }
                let overrides_raw: Option<String> = conn
                    .prepare_cached("SELECT value FROM settings WHERE key = ?1")?
                    .query_row(
                        rusqlite::params![agent_surfaces::SURFACE_READSET_OVERRIDES_SETTING_KEY],
                        |row| row.get(0),
                    )
                    .optional()?;
                let preset_provenance =
                    super::preset_bindings::load_all_target_preset_provenance_in_conn(conn)?;
                let dv: i64 = conn.query_row("PRAGMA data_version", [], |row| row.get(0))?;
                let sv: i64 = conn.query_row("PRAGMA schema_version", [], |row| row.get(0))?;
                let tc: i64 = conn
                    .prepare_cached("SELECT total_changes()")?
                    .query_row([], |row| row.get(0))?;
                Ok((
                    project,
                    targets,
                    eff_dirs,
                    deps_by_target,
                    entries_map,
                    broken_ids,
                    skill_paths,
                    overrides_raw,
                    preset_provenance,
                    dv,
                    tc,
                    sv,
                ))
            })
            .map_err(AppError::db)?;

        if let Some(pid) = normalized_project_id.as_deref() {
            if project.is_none() {
                return Err(AppError::not_found(format!("Project not found: {pid}")));
            }
        }

        let surface_overrides = match surface_overrides_raw.as_deref().map(str::trim) {
            Some(trimmed) if !trimmed.is_empty() => {
                agent_surfaces::parse_surface_overrides_json(trimmed)
                    .map_err(|e| AppError::internal(e.to_string()))?
            }
            _ => agent_surfaces::SurfaceOverridesMap::new(),
        };

        let snapshot = std::sync::Arc::new(Self {
            project,
            all_targets,
            target_effective_dirs,
            skill_central_paths,
            deployments_by_target,
            entries_by_target,
            broken_link_identities,
            surface_overrides,
            preset_provenance,
            effective_home,
            central_skills_dir,
        });

        let final_key = EvalStoreSnapshotKey {
            data_version: post_data_version,
            total_changes: post_total_changes,
            schema_version: post_schema_version,
            ..cache_key
        };
        {
            let mut guard = eval_snapshot_cache()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if guard.len() >= 4 {
                guard.remove(0);
            }
            guard.push((final_key, std::sync::Arc::clone(&snapshot)));
        }

        Ok(snapshot)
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
    let mut verified_ancestors = skill_identity::VerifiedAncestorCache::default();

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
                &mut verified_ancestors,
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
    let compaction_snapshot = if surface.prompt_format == PromptListingFormat::CompactNamePath {
        capture_display_compaction_snapshot(snapshot.effective_home.as_deref(), project_root)
    } else {
        DisplayCompactionSnapshot {
            raw_project_root: project_root.map(|p| p.to_string_lossy().to_string()),
            resolved_project_root: None,
            raw_home: snapshot
                .effective_home
                .as_deref()
                .map(|p| p.to_string_lossy().to_string()),
            resolved_home: None,
        }
    };
    let resolutions = resolve_precedence_and_tokens(
        &precedence_inputs,
        surface.collision_policy,
        surface.honors_disable_model_invocation,
        surface.prompt_format,
        &compaction_snapshot,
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

        let (bound_preset_ids, preset_provenance, is_ad_hoc_on_bound_target) =
            if snapshot.preset_provenance.bound_target_ids.is_empty() {
                (Vec::new(), Vec::new(), false)
            } else {
                match (raw.target_id.as_deref(), raw.skill_id.as_deref()) {
                    (Some(tid), Some(sid))
                        if snapshot.preset_provenance.bound_target_ids.contains(tid) =>
                    {
                        if let Some((ids, names)) = snapshot
                            .preset_provenance
                            .supplied_by_target
                            .get(tid)
                            .and_then(|m| m.get(sid))
                        {
                            (ids.clone(), names.clone(), false)
                        } else {
                            let is_excluded = snapshot
                                .preset_provenance
                                .excluded_by_target
                                .get(tid)
                                .is_some_and(|set| set.contains(sid));
                            let is_ad_hoc = raw.deployment_id.is_some()
                                && !raw.is_foreign_replaced
                                && !raw.is_broken
                                && !is_excluded;
                            (Vec::new(), Vec::new(), is_ad_hoc)
                        }
                    }
                    _ => (Vec::new(), Vec::new(), false),
                }
            };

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
            preset_provenance,
            bound_preset_ids,
            is_ad_hoc_on_bound_target,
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
    let mut seen_top_remediations: HashSet<EffectiveLoadActionHint> = HashSet::new();
    for entry in &entries {
        for hint in &entry.remediations {
            if !matches!(hint, EffectiveLoadActionHint::OpenSkillDetail { .. })
                && seen_top_remediations.insert(hint.clone())
            {
                top_remediations.push(hint.clone());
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
        display_compaction: Some(compaction_snapshot),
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
    let snapshot = if format == PromptListingFormat::CompactNamePath {
        capture_display_compaction_snapshot(home, project_root)
    } else {
        DisplayCompactionSnapshot::default()
    };
    estimate_tokens_from_lengths_with_snapshot(format, name, description_chars, path, &snapshot)
}

fn capture_display_compaction_snapshot(
    home: Option<&Path>,
    project_root: Option<&Path>,
) -> DisplayCompactionSnapshot {
    DisplayCompactionSnapshot {
        raw_project_root: project_root.map(|p| p.to_string_lossy().to_string()),
        resolved_project_root: project_root
            .and_then(resolve_local_alias_dir_non_waking)
            .map(|p| p.to_string_lossy().to_string()),
        raw_home: home.map(|p| p.to_string_lossy().to_string()),
        resolved_home: home
            .and_then(resolve_local_alias_dir_non_waking)
            .map(|p| p.to_string_lossy().to_string()),
    }
}

fn estimate_tokens_from_lengths_with_snapshot(
    format: PromptListingFormat,
    name: &str,
    description_chars: usize,
    path: &str,
    snapshot: &DisplayCompactionSnapshot,
) -> u32 {
    let trimmed_name = name.trim();
    let name_chars = if trimmed_name.is_ascii() {
        trimmed_name.len()
    } else {
        trimmed_name.chars().count()
    };
    let display_path_chars = match format {
        PromptListingFormat::NameDescPath => {
            let trimmed = path.trim();
            if trimmed.is_ascii() {
                trimmed.len()
            } else {
                trimmed.chars().count()
            }
        }
        PromptListingFormat::CompactNamePath => {
            let compact = compact_display_path_from_snapshot(path, snapshot);
            if compact.is_ascii() {
                compact.len()
            } else {
                compact.chars().count()
            }
        }
    };
    agent_surfaces::estimate_entry_listing_tokens_from_char_counts(
        format,
        name_chars,
        description_chars,
        display_path_chars,
    )
}

/// Resolve a local (non-WSL, non-offline) directory's symlink/junction or
/// Windows 8.3 alias once without waking stopped WSL distributions.
fn resolve_local_alias_dir_non_waking(dir: &Path) -> Option<PathBuf> {
    let dir_str = dir.to_string_lossy();
    let trimmed = dir_str.trim();
    if trimmed.is_empty()
        || target_registry::is_wsl_unc_path(trimmed)
        || skill_identity::is_offline_or_stopped_wsl_path(trimmed).is_some()
    {
        return None;
    }

    let resolved = match skill_identity::resolve_path_non_waking(dir, true, true) {
        NonWakingPathStatus::Resolved { resolved_path, .. } => {
            dunce::canonicalize(&resolved_path).unwrap_or(resolved_path)
        }
        NonWakingPathStatus::MissingTail {
            existing_ancestor,
            tail,
        } => {
            let base = dunce::canonicalize(&existing_ancestor).unwrap_or(existing_ancestor);
            base.join(tail)
        }
        _ => return None,
    };

    if paths_lexically_exact_same(dir, &resolved) {
        None
    } else {
        Some(resolved)
    }
}

/// Pure in-memory display-path compaction checking BOTH project-root spellings
/// (raw lexical, then resolved alias) before BOTH home spellings (raw lexical,
/// then resolved alias) (`AGY-W8-W3-3`, `CODEX-W8-W3-11`, `CODEX-W8-W3-5`).
fn compact_display_path_from_snapshot(path: &str, snapshot: &DisplayCompactionSnapshot) -> String {
    let trimmed = path.trim();
    if let Some(ref raw_proj) = snapshot.raw_project_root {
        if let Some(rel) = target_registry::strip_lexical_prefix(trimmed, raw_proj) {
            return target_registry::normalize_relative_path(&rel);
        }
    }
    if let Some(ref canon_proj) = snapshot.resolved_project_root {
        if let Some(rel) = target_registry::strip_lexical_prefix(trimmed, canon_proj) {
            return target_registry::normalize_relative_path(&rel);
        }
    }
    if let Some(ref raw_home) = snapshot.raw_home {
        if let Some(rel) = target_registry::strip_lexical_prefix(trimmed, raw_home) {
            let norm = target_registry::normalize_relative_path(&rel);
            return format!("~/{norm}");
        }
    }
    if let Some(ref canon_home) = snapshot.resolved_home {
        if let Some(rel) = target_registry::strip_lexical_prefix(trimmed, canon_home) {
            let norm = target_registry::normalize_relative_path(&rel);
            return format!("~/{norm}");
        }
    }

    trimmed.to_string()
}

#[cfg(test)]
fn compact_display_path(path: &str, home: Option<&Path>, project_root: Option<&Path>) -> String {
    let snapshot = capture_display_compaction_snapshot(home, project_root);
    compact_display_path_from_snapshot(path, &snapshot)
}

const MAX_COMPARE_SKILL_MD_BYTES: u64 = 256 * 1024;
const MAX_COMPARE_EXCERPT_LINES: usize = 40;
const MAX_COMPARE_EXCERPT_CHARS: usize = 3_000;

struct CompareSkillSide {
    exists: bool,
    bytes: Option<u64>,
    name: Option<String>,
    excerpt: Option<String>,
    raw_content: Option<Vec<u8>>,
    truncated: bool,
    warning: Option<String>,
}

fn build_compare_excerpt(content: &str) -> String {
    let mut lines: Vec<&str> = content.lines().take(MAX_COMPARE_EXCERPT_LINES).collect();
    let mut joined = lines.join("\n");
    if joined.chars().count() > MAX_COMPARE_EXCERPT_CHARS {
        joined = joined.chars().take(MAX_COMPARE_EXCERPT_CHARS).collect();
        joined.push_str("\n...");
    } else if content.lines().count() > lines.len() {
        lines.push("...");
        joined = lines.join("\n");
    }
    joined
}

fn read_skill_md_for_compare(raw_dir: &str) -> CompareSkillSide {
    let trimmed = raw_dir.trim();
    if trimmed.is_empty() {
        return CompareSkillSide {
            exists: false,
            bytes: None,
            name: None,
            excerpt: None,
            raw_content: None,
            truncated: false,
            warning: Some("Skill path is empty".to_string()),
        };
    }

    if let Some(reason) = skill_identity::is_offline_or_stopped_wsl_path(trimmed) {
        return CompareSkillSide {
            exists: false,
            bytes: None,
            name: None,
            excerpt: None,
            raw_content: None,
            truncated: false,
            warning: Some(format!("Skipped offline path '{}': {reason}", trimmed)),
        };
    }

    let resolved_dir = match skill_identity::resolve_path_non_waking(Path::new(trimmed), true, false)
    {
        NonWakingPathStatus::Resolved {
            resolved_path,
            is_dir: true,
            ..
        } => resolved_path,
        NonWakingPathStatus::UnavailableOffline { reason } => {
            return CompareSkillSide {
                exists: false,
                bytes: None,
                name: None,
                excerpt: None,
                raw_content: None,
                truncated: false,
                warning: Some(format!("Skipped offline path '{}': {reason}", trimmed)),
            };
        }
        NonWakingPathStatus::HopLimitOrLoop { .. } => {
            return CompareSkillSide {
                exists: false,
                bytes: None,
                name: None,
                excerpt: None,
                raw_content: None,
                truncated: false,
                warning: Some(format!(
                    "Path '{}' exceeded symlink hop limit or looped",
                    trimmed
                )),
            };
        }
        NonWakingPathStatus::IoError(msg) => {
            return CompareSkillSide {
                exists: false,
                bytes: None,
                name: None,
                excerpt: None,
                raw_content: None,
                truncated: false,
                warning: Some(format!("Could not inspect '{}': {msg}", trimmed)),
            };
        }
        _ => {
            return CompareSkillSide {
                exists: false,
                bytes: None,
                name: None,
                excerpt: None,
                raw_content: None,
                truncated: false,
                warning: None,
            };
        }
    };

    let mut found_file: Option<PathBuf> = None;
    for marker in ["SKILL.md", "skill.md"] {
        let candidate = resolved_dir.join(marker);
        match skill_identity::resolve_path_non_waking(&candidate, true, false) {
            NonWakingPathStatus::Resolved {
                resolved_path,
                is_dir: false,
                ..
            } => {
                found_file = Some(resolved_path);
                break;
            }
            NonWakingPathStatus::UnavailableOffline { reason } => {
                return CompareSkillSide {
                    exists: false,
                    bytes: None,
                    name: None,
                    excerpt: None,
                    raw_content: None,
                    truncated: false,
                    warning: Some(format!(
                        "Skipped offline SKILL.md at '{}': {reason}",
                        candidate.display()
                    )),
                };
            }
            _ => {}
        }
    }

    let Some(skill_md_path) = found_file else {
        return CompareSkillSide {
            exists: false,
            bytes: None,
            name: None,
            excerpt: None,
            raw_content: None,
            truncated: false,
            warning: None,
        };
    };

    let file = match File::open(&skill_md_path) {
        Ok(f) => f,
        Err(err) => {
            return CompareSkillSide {
                exists: false,
                bytes: None,
                name: None,
                excerpt: None,
                raw_content: None,
                truncated: false,
                warning: Some(format!(
                    "Could not open '{}': {err}",
                    skill_md_path.display()
                )),
            };
        }
    };

    let file_len = file.metadata().ok().map(|m| m.len());
    let mut buf = Vec::new();
    let mut limited = file.take(MAX_COMPARE_SKILL_MD_BYTES + 1);
    if let Err(err) = limited.read_to_end(&mut buf) {
        return CompareSkillSide {
            exists: false,
            bytes: file_len,
            name: None,
            excerpt: None,
            raw_content: None,
            truncated: false,
            warning: Some(format!(
                "Could not read '{}': {err}",
                skill_md_path.display()
            )),
        };
    }

    let truncated = (buf.len() as u64) > MAX_COMPARE_SKILL_MD_BYTES;
    if truncated {
        buf.truncate(MAX_COMPARE_SKILL_MD_BYTES as usize);
    }
    let total_bytes = file_len.unwrap_or(buf.len() as u64);
    let content = String::from_utf8_lossy(&buf);
    // Parse frontmatter strictly from the already-read bounded buffer so we
    // never open or read past MAX_COMPARE_SKILL_MD_BYTES + 1 (`CODEX-W8-W3-12`).
    let name = skill_metadata::parse_frontmatter(&content).name;
    let excerpt = Some(build_compare_excerpt(&content));
    let warning = if truncated {
        Some(format!(
            "SKILL.md at '{}' exceeded {} KB and was truncated for comparison",
            skill_md_path.display(),
            MAX_COMPARE_SKILL_MD_BYTES / 1024
        ))
    } else {
        None
    };

    CompareSkillSide {
        exists: true,
        bytes: Some(total_bytes),
        name,
        excerpt,
        raw_content: Some(buf),
        truncated,
        warning,
    }
}

/// Strictly read-only, non-waking comparison of `SKILL.md` across two skill
/// directories (`CODEX-W8-W3-12`).
pub fn compare_effective_skill_paths(
    left_path: &str,
    right_path: &str,
) -> Result<CompareEffectiveSkillPathsDto, AppError> {
    hermes_profiles::with_wsl_probe_pass(|| {
        compare_effective_skill_paths_in_pass(left_path, right_path)
    })
}

fn compare_effective_skill_paths_in_pass(
    left_path: &str,
    right_path: &str,
) -> Result<CompareEffectiveSkillPathsDto, AppError> {
    let left = read_skill_md_for_compare(left_path);
    let right = read_skill_md_for_compare(right_path);

    let (comparison_status, identical_content) = if !left.exists || !right.exists {
        ("incomplete", false)
    } else if !left.truncated && !right.truncated {
        if left.raw_content == right.raw_content {
            ("identical", true)
        } else {
            ("different", false)
        }
    } else if left.raw_content != right.raw_content || left.truncated != right.truncated {
        // Even with truncation, differing bounded prefixes or one file fitting
        // within the cap while the other exceeds it proves the files differ.
        ("different", false)
    } else {
        ("incomplete", false)
    };

    let mut warnings = Vec::new();
    if let Some(w) = left.warning {
        warnings.push(w);
    }
    if let Some(w) = right.warning {
        warnings.push(w);
    }
    let warning = if warnings.is_empty() {
        None
    } else {
        Some(warnings.join("; "))
    };

    Ok(CompareEffectiveSkillPathsDto {
        left_path: left_path.to_string(),
        right_path: right_path.to_string(),
        left_exists: left.exists,
        right_exists: right.exists,
        identical_content,
        comparison_status: comparison_status.to_string(),
        left_bytes: left.bytes,
        right_bytes: right.bytes,
        left_name: left.name,
        right_name: right.name,
        left_excerpt: left.excerpt,
        right_excerpt: right.excerpt,
        warning,
    })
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
    validate_dir_root_non_waking_with_cache(path, root_label, None)
}

fn validate_dir_root_non_waking_with_cache(
    path: &Path,
    root_label: &str,
    verified_ancestors: Option<&mut skill_identity::VerifiedAncestorCache>,
) -> SafeDirValidation {
    match skill_identity::resolve_path_non_waking_cached_ancestors(
        path,
        true,
        true,
        false,
        verified_ancestors,
    ) {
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
    verified_ancestors: &mut skill_identity::VerifiedAncestorCache,
    root_dto: &mut EvaluatedSurfaceRootDto,
    incomplete_roots: &mut Vec<RootSkipReasonDto>,
    out_entries: &mut Vec<RawDiscoveredEntry>,
) {
    let validated_root = match validate_dir_root_non_waking_with_cache(
        root_path,
        &read_root.label,
        Some(verified_ancestors),
    ) {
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
    let mut verified_root_aliases: Vec<PathBuf> = Vec::new();
    if !paths_lexically_exact_same(root_path, &validated_root) {
        verified_root_aliases.push(root_path.to_path_buf());
    }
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
        let target_dir_trimmed = target_dir.trim();
        if !target_dir_trimmed.is_empty() && !target_dir_trimmed.starts_with("global://") {
            let alias_path = Path::new(target_dir_trimmed);
            let already_tracked = paths_lexically_exact_same(alias_path, &validated_root)
                || verified_root_aliases
                    .iter()
                    .any(|p| paths_lexically_exact_same(p, alias_path));
            if !already_tracked {
                // Non-primary targets were already verified by `find_matching_targets`;
                // verify a differing primary `target_dir` once before treating it as an alias.
                let is_verified = read_root.target_id.as_deref() != Some(target.id.as_str())
                    || skill_identity::same_physical_dir_root_non_waking(
                        alias_path,
                        &validated_root,
                    );
                if is_verified {
                    verified_root_aliases.push(alias_path.to_path_buf());
                }
            }
        }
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
        &verified_root_aliases,
        &root_deployments,
        &root_target_entries,
        case_insensitive,
    );
    let validated_root_str = validated_root.to_string_lossy().to_string();
    let validated_root_norm_key = target_registry::normalize_platform_dir_key(&validated_root_str);
    let root_lower_norm = validated_root_str.replace('\\', "/").to_ascii_lowercase();
    let root_is_special_vendor_dir =
        root_lower_norm.ends_with("/.system") || root_lower_norm.ends_with("/synced");
    let mut matched_deployment_ids: HashSet<String> = HashSet::new();
    let preloaded_headers = batch_lookup_cached_frontmatters(&discovered_disk);
    // Lazily load `.bundled_manifest` / `.hub/lock.json` protection guard at
    // most once per user root when broken-link remediation hints are evaluated
    // (`CODEX-W8-W2-15`).
    let mut protection_guard_cache: Option<Result<safety::TargetProtectionGuard, String>> = None;

    for (candidate, preloaded_header) in discovered_disk.into_iter().zip(preloaded_headers.into_iter()) {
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
                // `remove_broken_link_entry` — offer Forget, and emit Relink
                // only when the slot is an unprotected symlink/junction
                // (`AGY-W8-W2-7`, `CODEX-W8-W2-15`, `CODEX-W8-W3-7`).
                extra_remediations.push(EffectiveLoadActionHint::ForgetDeploymentDbOnly {
                    deployment_id: dep.id.clone(),
                    target_id: dep.target_id.clone(),
                });
                let guard_result = protection_guard_cache.get_or_insert_with(|| {
                    match safety::TargetProtectionGuard::load(&validated_root) {
                        Ok(guard) => Ok(guard),
                        Err(err) => {
                            let msg = format!("{err:#}");
                            incomplete_roots.push(RootSkipReasonDto {
                                root_label: read_root.label.clone(),
                                path: Some(validated_root.to_string_lossy().to_string()),
                                kind: "unverifiable_protection_metadata".to_string(),
                                message: format!(
                                    "Target protection metadata could not be verified at {}: {msg}",
                                    validated_root.display()
                                ),
                            });
                            Err(msg)
                        }
                    }
                });
                let can_relink = matches!(
                    candidate.entry_kind,
                    Some(EntryKind::Symlink | EntryKind::Junction)
                ) && matches!(guard_result, Ok(guard) if guard
                    .protected_reason(&candidate.relative_path, &candidate.entry_path, None)
                    .is_none());
                if can_relink {
                    extra_remediations.push(EffectiveLoadActionHint::RelinkDeployment {
                        deployment_id: dep.id.clone(),
                        skill_id: dep.skill_id.clone(),
                        target_id: dep.target_id.clone(),
                        expected_link_target: candidate.link_target.clone(),
                        expect_broken_link: true,
                    });
                }
            } else if let Some(ref tid) = entry_target_id {
                let guard_result = protection_guard_cache.get_or_insert_with(|| {
                    match safety::TargetProtectionGuard::load(&validated_root) {
                        Ok(guard) => Ok(guard),
                        Err(err) => {
                            let msg = format!("{err:#}");
                            incomplete_roots.push(RootSkipReasonDto {
                                root_label: read_root.label.clone(),
                                path: Some(validated_root.to_string_lossy().to_string()),
                                kind: "unverifiable_protection_metadata".to_string(),
                                message: format!(
                                    "Target protection metadata could not be verified at {}: {msg}",
                                    validated_root.display()
                                ),
                            });
                            Err(msg)
                        }
                    }
                });
                let eligibility = match matched_te {
                    Some(te) => classify_broken_link_cleanup_eligibility(
                        te,
                        &snapshot.broken_link_identities,
                        &validated_root,
                        &candidate.entry_path,
                        candidate.phys_id,
                        candidate.leaf_fingerprint.as_deref(),
                        candidate.entry_kind,
                        candidate.link_target.as_deref(),
                        guard_result.as_ref().ok(),
                    ),
                    None => BrokenLinkCleanupEligibility::NeedsScan,
                };
                match (matched_te, eligibility) {
                    (Some(te), BrokenLinkCleanupEligibility::Eligible) => {
                        extra_remediations.push(EffectiveLoadActionHint::RemoveBrokenLink {
                            target_id: te.target_id.clone(),
                            entry_id: te.id.clone(),
                            path: candidate.entry_path.to_string_lossy().to_string(),
                        });
                    }
                    (_, BrokenLinkCleanupEligibility::ProtectedOrUnverifiable) => {}
                    (_, BrokenLinkCleanupEligibility::NeedsScan) => {
                        extra_remediations.push(EffectiveLoadActionHint::ScanTarget {
                            target_id: tid.clone(),
                            target_label: read_root.label.clone(),
                        });
                    }
                    (None, BrokenLinkCleanupEligibility::Eligible) => {}
                }
            }

            let slug = if !candidate.relative_path.is_empty()
            && !candidate.relative_path.bytes().any(|b| b == b'/' || b == b'\\')
        {
            candidate.relative_path.clone()
        } else {
            skill_identity::folder_slug_from_path(&candidate.relative_path, "")
        };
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
        let mut meta = match preloaded_header {
            Some(cached) => cached,
            None => match read_frontmatter_cached(skill_md_path, candidate.skill_md_stat) {
                Ok(meta) => meta,
                Err((err_kind, msg)) => {
                    // Fail closed: withhold skills whose SKILL.md could not be
                    // read or declares invalid invocation metadata so
                    // `disable-model-invocation` is never misreported
                    // (`CODEX-W8-W2-10`).
                    incomplete_roots.push(RootSkipReasonDto {
                        root_label: read_root.label.clone(),
                        path: Some(skill_md_path.to_string_lossy().to_string()),
                        kind: err_kind.to_string(),
                        message: msg,
                    });
                    continue;
                }
            },
        };
        if surface.primary_agent_key == "codex" {
            let resolved_dir = candidate
                .resolved_dir
                .as_deref()
                .unwrap_or(&candidate.entry_path);
            match read_codex_openai_yaml_dmi(resolved_dir, &read_root.label) {
                Ok(Some(true)) => meta.disable_model_invocation = true,
                Ok(_) => {}
                Err(reason) => {
                    incomplete_roots.push(reason);
                    continue;
                }
            }
        }
        let slug = if !candidate.relative_path.is_empty()
            && !candidate.relative_path.bytes().any(|b| b == b'/' || b == b'\\')
        {
            candidate.relative_path.clone()
        } else {
            skill_identity::folder_slug_from_path(&candidate.relative_path, "")
        };
        let frontmatter_name = meta
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&slug)
            .to_string();
        let normalized_key = skill_identity::normalize_identity_key(&frontmatter_name);
        let description_len = meta.description_len;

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
                Some(
                    candidate
                        .resolved_dir
                        .as_deref()
                        .unwrap_or(&candidate.entry_path),
                ),
            );
            if is_foreign_replaced {
                extra_remediations.push(EffectiveLoadActionHint::ForgetDeploymentDbOnly {
                    deployment_id: dep.id.clone(),
                    target_id: dep.target_id.clone(),
                });
                // Emit `RelinkDeployment` ONLY when the foreign-replaced slot is
                // a repairable symlink/junction and not `.bundled_manifest` /
                // `.hub/lock.json` protected (`CODEX-W8-W3-7`, `AGY-W8-W3-5`).
                if matches!(
                    candidate.entry_kind,
                    Some(EntryKind::Symlink | EntryKind::Junction)
                ) {
                    let guard_result = protection_guard_cache.get_or_insert_with(|| {
                        match safety::TargetProtectionGuard::load(&validated_root) {
                            Ok(guard) => Ok(guard),
                            Err(err) => {
                                let msg = format!("{err:#}");
                                incomplete_roots.push(RootSkipReasonDto {
                                    root_label: read_root.label.clone(),
                                    path: Some(validated_root.to_string_lossy().to_string()),
                                    kind: "unverifiable_protection_metadata".to_string(),
                                    message: format!(
                                        "Target protection metadata could not be verified at {}: {msg}",
                                        validated_root.display()
                                    ),
                                });
                                Err(msg)
                            }
                        }
                    });
                    let is_unprotected = matches!(guard_result, Ok(guard) if guard
                        .protected_reason(
                            &candidate.relative_path,
                            &candidate.entry_path,
                            meta.name.as_deref(),
                        )
                        .is_none());
                    if is_unprotected {
                        extra_remediations.push(EffectiveLoadActionHint::RelinkDeployment {
                            deployment_id: dep.id.clone(),
                            skill_id: dep.skill_id.clone(),
                            target_id: dep.target_id.clone(),
                            expected_link_target: candidate.link_target.clone(),
                            expect_broken_link: false,
                        });
                    }
                }
            }
        }

        if matched_dep.is_none() || is_foreign_replaced {
            let needs_classifier = may_match_special_unmanaged_ownership(
                candidate.is_link,
                bundled_manifest.is_some(),
                hub_lock.is_some(),
                root_is_special_vendor_dir,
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

        let resolved_target_identity = if candidate.resolved_dir_id.is_none()
            && candidate_phys_id.is_none()
            && !candidate.is_link
            && case_insensitive
            && candidate.relative_path.is_ascii()
            && !validated_root_norm_key.is_empty()
        {
            let mut id = String::with_capacity(
                validated_root_norm_key.len() + 1 + candidate.relative_path.len(),
            );
            id.push_str(&validated_root_norm_key);
            id.push('/');
            if candidate
                .relative_path
                .bytes()
                .any(|b| b.is_ascii_uppercase())
            {
                id.push_str(&candidate.relative_path.to_ascii_lowercase());
            } else {
                id.push_str(&candidate.relative_path);
            }
            Some(id)
        } else {
            format_resolved_target_identity(
                candidate.resolved_dir_id.or(candidate_phys_id),
                Some(
                    candidate
                        .resolved_dir
                        .as_deref()
                        .unwrap_or(&candidate.entry_path),
                ),
            )
        };

        let entry_path_str = candidate
            .entry_path
            .into_os_string()
            .into_string()
            .unwrap_or_else(|os| os.to_string_lossy().into_owned());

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
            path: entry_path_str,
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
        let cleaned_link_target = first_leaf_link_target
            .as_deref()
            .map(clean_link_target_display);
        // Tracked deployments are remediated via Forget + guarded Relink, never
        // `RemoveBrokenLink` (`AGY-W8-W2-7`, `CODEX-W8-W2-15`, `CODEX-W8-W3-7`).
        let mut extra_remediations = vec![EffectiveLoadActionHint::ForgetDeploymentDbOnly {
            deployment_id: dep.id.clone(),
            target_id: dep.target_id.clone(),
        }];
        let guard_result = protection_guard_cache.get_or_insert_with(|| {
            match safety::TargetProtectionGuard::load(&validated_root) {
                Ok(guard) => Ok(guard),
                Err(err) => {
                    let msg = format!("{err:#}");
                    incomplete_roots.push(RootSkipReasonDto {
                        root_label: read_root.label.clone(),
                        path: Some(validated_root.to_string_lossy().to_string()),
                        kind: "unverifiable_protection_metadata".to_string(),
                        message: format!(
                            "Target protection metadata could not be verified at {}: {msg}",
                            validated_root.display()
                        ),
                    });
                    Err(msg)
                }
            }
        });
        let can_relink = matches!(guard_result, Ok(guard) if guard
            .protected_reason(&dep.relative_path, &resolved_path, None)
            .is_none());
        if can_relink {
            extra_remediations.push(EffectiveLoadActionHint::RelinkDeployment {
                deployment_id: dep.id.clone(),
                skill_id: dep.skill_id.clone(),
                target_id: dep.target_id.clone(),
                expected_link_target: cleaned_link_target.clone(),
                expect_broken_link: true,
            });
        }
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
            link_target: cleaned_link_target,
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

fn contains_ascii_case_insensitive(haystack: &str, needle_lower: &[u8]) -> bool {
    if haystack.len() < needle_lower.len() {
        return false;
    }
    haystack
        .as_bytes()
        .windows(needle_lower.len())
        .any(|w| w.iter().zip(needle_lower).all(|(a, b)| a.to_ascii_lowercase() == *b))
}

/// Fast lexical pre-filter matching the exact conditions under which
/// `ownership_classifier::classify_unmanaged_entry` can return a non-`None`
/// classification, skipping redundant ancestor walks on ordinary unmanaged
/// skill directories (`CODEX-W8-W2-18`).
fn may_match_special_unmanaged_ownership(
    is_link: bool,
    has_bundled_manifest: bool,
    has_hub_lock: bool,
    root_is_special_vendor_dir: bool,
    relative_path: &str,
    slug: &str,
    frontmatter_name: Option<&str>,
) -> bool {
    if is_link || has_bundled_manifest || has_hub_lock || root_is_special_vendor_dir {
        return true;
    }
    let norm_rel = target_registry::normalize_relative_path_cow(relative_path);
    if norm_rel == ".system"
        || norm_rel.starts_with(".system/")
        || norm_rel == "synced"
        || norm_rel.starts_with("synced/")
    {
        return true;
    }
    if (slug.len() >= 5 && slug.as_bytes()[..5].eq_ignore_ascii_case(b"orca-"))
        || slug.eq_ignore_ascii_case("orchestration")
        || contains_ascii_case_insensitive(slug, b"hindsight")
    {
        return true;
    }
    if let Some(fm) = frontmatter_name {
        if contains_ascii_case_insensitive(fm, b"hindsight") {
            return true;
        }
    }
    false
}

struct DiskSkillCandidate {
    relative_path: String,
    entry_path: PathBuf,
    phys_id: Option<PhysicalEntryId>,
    leaf_fingerprint: Option<String>,
    entry_kind: Option<EntryKind>,
    resolved_dir: Option<PathBuf>,
    resolved_dir_id: Option<PhysicalEntryId>,
    skill_md_path: Option<PathBuf>,
    skill_md_stat: Option<FastFileStat>,
    is_link: bool,
    link_target: Option<String>,
    is_broken: bool,
}

fn broken_link_kind_str(kind: EntryKind) -> &'static str {
    match kind {
        EntryKind::Junction => "junction",
        _ => "symlink",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BrokenLinkCleanupEligibility {
    Eligible,
    ProtectedOrUnverifiable,
    NeedsScan,
}

/// Share exact read-only broken-link cleanup eligibility with
/// `inbox::validate_broken_link_removal_plan` (`CODEX-W8-W2-15`,
/// `CODEX-W8-W2-2`): only advertise `RemoveBrokenLink` when the row is a
/// scanned `BrokenLink` with a non-empty `link_target`, a matching persisted
/// `StoredBrokenLinkIdentity` (parent & leaf physical IDs, kind, `found_path`,
/// `link_target`), outside central library storage, AND verified unprotected by
/// `.bundled_manifest` and `.hub/lock.json`.
#[allow(clippy::too_many_arguments)]
fn classify_broken_link_cleanup_eligibility(
    te: &TargetEntryRecord,
    stored_identities: &BTreeMap<String, StoredBrokenLinkIdentity>,
    validated_root: &Path,
    candidate_entry_path: &Path,
    candidate_phys_id: Option<PhysicalEntryId>,
    candidate_leaf_fingerprint: Option<&str>,
    candidate_link_kind: Option<EntryKind>,
    candidate_link_target: Option<&str>,
    protection_guard: Option<&safety::TargetProtectionGuard>,
) -> BrokenLinkCleanupEligibility {
    if !is_broken_link_identity_fresh(
        te,
        stored_identities,
        candidate_entry_path,
        candidate_phys_id,
        candidate_leaf_fingerprint,
        candidate_link_kind,
        candidate_link_target,
    ) {
        return BrokenLinkCleanupEligibility::NeedsScan;
    }

    if deployment_diagnostics::ensure_deploy_destination_outside_central_library(
        candidate_entry_path,
        validated_root,
        None,
    )
    .is_err()
    {
        return BrokenLinkCleanupEligibility::ProtectedOrUnverifiable;
    }

    let Some(guard) = protection_guard else {
        return BrokenLinkCleanupEligibility::ProtectedOrUnverifiable;
    };
    if guard
        .protected_reason(
            &te.relative_path,
            candidate_entry_path,
            te.frontmatter_name.as_deref(),
        )
        .is_some()
    {
        return BrokenLinkCleanupEligibility::ProtectedOrUnverifiable;
    }

    BrokenLinkCleanupEligibility::Eligible
}

fn is_broken_link_identity_fresh(
    te: &TargetEntryRecord,
    stored_identities: &BTreeMap<String, StoredBrokenLinkIdentity>,
    candidate_entry_path: &Path,
    candidate_phys_id: Option<PhysicalEntryId>,
    candidate_leaf_fingerprint: Option<&str>,
    candidate_link_kind: Option<EntryKind>,
    candidate_link_target: Option<&str>,
) -> bool {
    if te.ownership_class != OwnershipClass::BrokenLink {
        return false;
    }
    let Some(stored) = stored_identities.get(&te.id) else {
        return false;
    };
    let Some(live_link_target) = candidate_link_target.filter(|s| !s.trim().is_empty()) else {
        return false;
    };
    let Some(live_kind) = candidate_link_kind
        .filter(|k| matches!(k, EntryKind::Symlink | EntryKind::Junction))
    else {
        return false;
    };
    if te.found_path != stored.found_path
        || te.link_target.as_deref() != Some(stored.link_target.as_str())
        || live_link_target != stored.link_target
        || broken_link_kind_str(live_kind) != stored.entry_kind
    {
        return false;
    }
    let (Some(live_leaf_id), Some(live_leaf_fingerprint)) =
        (candidate_phys_id, candidate_leaf_fingerprint)
    else {
        return false;
    };
    let Some(live_parent_id) = candidate_entry_path
        .parent()
        .and_then(skill_identity::physical_entry_id_under_validated_parent)
    else {
        return false;
    };
    if skill_identity::format_physical_entry_id(live_parent_id) != stored.parent_physical_id
        || skill_identity::format_physical_entry_id(live_leaf_id) != stored.leaf_physical_id
        || !stored.matches_leaf_timestamp_fingerprint(Some(live_leaf_fingerprint))
    {
        return false;
    }
    paths_lexically_exact_same(Path::new(&te.found_path), candidate_entry_path)
        || skill_identity::same_physical_entry_non_waking(
            Path::new(&te.found_path),
            candidate_entry_path,
        )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DirChildKind {
    PlainDir,
    LinkOrReparse,
    Other,
}

#[cfg(not(windows))]
fn classify_dir_entry_fast(entry: &std::fs::DirEntry) -> Option<DirChildKind> {
    let ft = entry.file_type().ok()?;
    if ft.is_symlink() {
        Some(DirChildKind::LinkOrReparse)
    } else if ft.is_dir() {
        Some(DirChildKind::PlainDir)
    } else {
        Some(DirChildKind::Other)
    }
}

#[cfg(windows)]
fn read_dir_children_fast(
    dir: &Path,
    root_label: &str,
    incomplete_roots: &mut Vec<RootSkipReasonDto>,
) -> Option<Vec<(String, PathBuf, Option<DirChildKind>)>> {
    use std::ffi::OsString;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use windows_sys::Win32::Foundation::{
        GetLastError, ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_FILES, HANDLE, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FindClose, FindExInfoBasic, FindExSearchNameMatch, FindFirstFileExW, FindNextFileW,
        FIND_FIRST_EX_LARGE_FETCH, WIN32_FIND_DATAW,
    };
    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

    struct FindCloseGuard(HANDLE);
    impl Drop for FindCloseGuard {
        fn drop(&mut self) {
            unsafe {
                FindClose(self.0);
            }
        }
    }

    let mut pattern: Vec<u16> = dir.as_os_str().encode_wide().collect();
    if !matches!(pattern.last(), Some(&0x005C) | Some(&0x002F)) {
        pattern.push(b'\\' as u16);
    }
    pattern.push(b'*' as u16);
    pattern.push(0);

    let mut data: WIN32_FIND_DATAW = unsafe { std::mem::zeroed() };
    let handle = unsafe {
        FindFirstFileExW(
            pattern.as_ptr(),
            FindExInfoBasic,
            &mut data as *mut _ as *mut _,
            FindExSearchNameMatch,
            std::ptr::null_mut(),
            FIND_FIRST_EX_LARGE_FETCH,
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        let err = std::io::Error::last_os_error();
        let code = unsafe { GetLastError() };
        if code == ERROR_FILE_NOT_FOUND || code == ERROR_NO_MORE_FILES {
            return Some(Vec::new());
        }
        incomplete_roots.push(RootSkipReasonDto {
            root_label: root_label.to_string(),
            path: Some(dir.to_string_lossy().to_string()),
            kind: "io_error".to_string(),
            message: format!("Failed to enumerate directory {}: {err}", dir.display()),
        });
        return None;
    }
    let _guard = FindCloseGuard(handle);

    let mut children: Vec<(String, PathBuf, Option<DirChildKind>)> = Vec::with_capacity(64);
    loop {
        let nul_pos = data
            .cFileName
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(data.cFileName.len());
        let name_u16 = &data.cFileName[..nul_pos];
        let is_dot = name_u16 == [b'.' as u16] || name_u16 == [b'.' as u16, b'.' as u16];
        if !is_dot {
            let name = String::from_utf16_lossy(name_u16);
            let attrs = data.dwFileAttributes;
            let kind = if (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                DirChildKind::LinkOrReparse
            } else if (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0 {
                DirChildKind::PlainDir
            } else {
                DirChildKind::Other
            };
            let full_path = dir.join(OsString::from_wide(name_u16));
            children.push((name, full_path, Some(kind)));
        }

        let next_ok = unsafe { FindNextFileW(handle, &mut data) };
        if next_ok == 0 {
            let code = unsafe { GetLastError() };
            if code != ERROR_NO_MORE_FILES {
                let err = std::io::Error::from_raw_os_error(code as i32);
                incomplete_roots.push(RootSkipReasonDto {
                    root_label: root_label.to_string(),
                    path: Some(dir.to_string_lossy().to_string()),
                    kind: "io_error".to_string(),
                    message: format!("Failed to read directory entry under {}: {err}", dir.display()),
                });
            }
            break;
        }
    }

    Some(children)
}

#[cfg(not(windows))]
fn read_dir_children_fast(
    dir: &Path,
    root_label: &str,
    incomplete_roots: &mut Vec<RootSkipReasonDto>,
) -> Option<Vec<(String, PathBuf, Option<DirChildKind>)>> {
    let read_entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) => {
            incomplete_roots.push(RootSkipReasonDto {
                root_label: root_label.to_string(),
                path: Some(dir.to_string_lossy().to_string()),
                kind: "io_error".to_string(),
                message: format!("Failed to enumerate directory {}: {err}", dir.display()),
            });
            return None;
        }
    };

    let mut children: Vec<(String, PathBuf, Option<DirChildKind>)> = Vec::new();
    for entry_res in read_entries {
        match entry_res {
            Ok(entry) => {
                let kind = classify_dir_entry_fast(&entry);
                children.push((
                    entry.file_name().to_string_lossy().to_string(),
                    entry.path(),
                    kind,
                ));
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
    Some(children)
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

    let Some(mut children) = read_dir_children_fast(dir, root_label, incomplete_roots) else {
        return false;
    };
    children.sort_by(|a, b| a.0.cmp(&b.0));

    // Collect and resolve direct child entries, probing `SKILL.md` in parallel
    // across a bounded scoped thread pool when a directory holds many plain
    // subdirectories so warm 150+ skill roots stay well under 10 ms on Windows
    // while preserving 100% live disk verification and exact sorted order
    // (`CODEX-W8-W2-18`).
    let mut resolved_children: Vec<(String, PathBuf, DirChildKind)> =
        Vec::with_capacity(children.len());
    let mut plain_indices: Vec<usize> = Vec::new();
    for (name, path, pre_kind) in children {
        if should_skip_dir_name(&name) {
            continue;
        }

        let rel_path = if depth == 0 && !name.contains('/') && (!cfg!(windows) || !name.contains('\\')) {
            name
        } else {
            match path.strip_prefix(root) {
                Ok(rel) => normalize_relative_path_for_os(&rel.to_string_lossy(), cfg!(windows)),
                Err(_) => continue,
            }
        };
        if rel_path.is_empty() {
            continue;
        }

        if skill_identity::has_test_offline_roots() {
            let path_str = path.to_string_lossy();
            if let Some(reason) = skill_identity::is_offline_or_stopped_wsl_path(&path_str) {
                incomplete_roots.push(skip_reason_from_offline(root_label, Some(&path), &reason));
                continue;
            }
        }

        let child_kind = match pre_kind {
            Some(k) => k,
            None => match stat_path_fast_no_follow(&path) {
                Ok(stat) if stat.is_reparse => DirChildKind::LinkOrReparse,
                Ok(stat) if stat.is_dir => DirChildKind::PlainDir,
                Ok(_) => DirChildKind::Other,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => {
                    incomplete_roots.push(RootSkipReasonDto {
                        root_label: root_label.to_string(),
                        path: Some(path.to_string_lossy().into_owned()),
                        kind: "io_error".to_string(),
                        message: format!("Failed to inspect {}: {err}", path.display()),
                    });
                    continue;
                }
            },
        };

        let idx = resolved_children.len();
        if child_kind == DirChildKind::PlainDir {
            plain_indices.push(idx);
        }
        resolved_children.push((rel_path, path, child_kind));
    }

    let mut preprobed_plain: Vec<Option<SkillMdProbe>> =
        (0..resolved_children.len()).map(|_| None).collect();
    if plain_indices.len() >= 32 && !skill_identity::has_test_offline_roots() {
        probe_plain_dirs_parallel(
            dir,
            &resolved_children,
            &plain_indices,
            root_label,
            &mut preprobed_plain,
        );
    }

    for (idx, (rel_path, path, child_kind)) in resolved_children.into_iter().enumerate() {
        match child_kind {
            DirChildKind::LinkOrReparse => {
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
                                entry_kind,
                                &rel_path,
                                recursive,
                                root_label,
                                incomplete_roots,
                                out,
                            );
                        } else if is_dir {
                            inspect_plain_dir_candidate(
                                root,
                                path,
                                Some(resolved_path),
                                rel_path,
                                None,
                                recursive,
                                depth,
                                root_label,
                                visited_dirs,
                                incomplete_roots,
                                out,
                            );
                        }
                    }
                    NonWakingPathStatus::Broken { .. }
                    | NonWakingPathStatus::MissingTail { .. } => {}
                }
            }
            DirChildKind::PlainDir => {
                let precomputed = preprobed_plain[idx].take();
                inspect_plain_dir_candidate(
                    root,
                    path,
                    None,
                    rel_path,
                    precomputed,
                    recursive,
                    depth,
                    root_label,
                    visited_dirs,
                    incomplete_roots,
                    out,
                );
            }
            DirChildKind::Other => {}
        }
    }

    true
}

#[allow(clippy::too_many_arguments)]
fn inspect_plain_dir_candidate(
    root: &Path,
    entry_path: PathBuf,
    resolved_override: Option<PathBuf>,
    rel_path: String,
    precomputed_probe: Option<SkillMdProbe>,
    recursive: bool,
    depth: usize,
    root_label: &str,
    visited_dirs: &mut HashSet<PathBuf>,
    incomplete_roots: &mut Vec<RootSkipReasonDto>,
    out: &mut Vec<DiskSkillCandidate>,
) {
    let probe = precomputed_probe.unwrap_or_else(|| {
        let dir_to_probe = resolved_override.as_deref().unwrap_or(&entry_path);
        find_skill_md_non_waking(dir_to_probe, root_label)
    });
    let recurse_dir_opt = if recursive {
        Some(
            resolved_override
                .as_ref()
                .unwrap_or(&entry_path)
                .clone(),
        )
    } else {
        None
    };
    let has_skill = match probe {
        SkillMdProbe::Found(skill_md, skill_md_stat) => {
            // Defer `PhysicalEntryId` handle acquisition until a folded-path
            // candidate or multi-root dedup actually requires it (`CODEX-W8-W2-18`).
            out.push(DiskSkillCandidate {
                relative_path: rel_path,
                entry_path,
                phys_id: None,
                leaf_fingerprint: None,
                entry_kind: Some(EntryKind::Other),
                resolved_dir: resolved_override,
                resolved_dir_id: None,
                skill_md_path: Some(skill_md),
                skill_md_stat,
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

    if let Some(resolved_path) = recurse_dir_opt {
        if has_skill {
            // Skill directories can carry nested `subskills/*`
            // (e.g. `design-taste-frontend/subskills/*` on Codex).
            let subskills_dir = resolved_path.join("subskills");
            if let Ok(stat) = stat_path_fast_no_follow(&subskills_dir) {
                if !stat.is_reparse && stat.is_dir {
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

#[allow(clippy::too_many_arguments)]
fn inspect_link_entry_non_waking(
    root: &Path,
    entry_path: &Path,
    validated_link_path: &Path,
    entry_kind: EntryKind,
    rel_path: &str,
    recursive: bool,
    root_label: &str,
    incomplete_roots: &mut Vec<RootSkipReasonDto>,
    out: &mut Vec<DiskSkillCandidate>,
) {
    let link_obs_before =
        skill_identity::broken_link_leaf_observation_no_follow(validated_link_path);
    let link_phys_id = link_obs_before.as_ref().map(|o| o.physical_id);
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
            let fallback_target = if first_leaf_link_target.is_none()
                && link_obs_before
                    .as_ref()
                    .and_then(|o| o.raw_link_target.as_ref())
                    .is_none()
            {
                std::fs::read_link(validated_link_path).ok()
            } else {
                None
            };
            let link_obs_after =
                skill_identity::broken_link_leaf_observation_no_follow(validated_link_path);
            let stable_obs = match (link_obs_before, link_obs_after) {
                (Some(before), Some(after)) if before.same_leaf(&after) => Some((before, after)),
                _ => None,
            };
            let resolved_or_fallback = first_leaf_link_target.as_deref().or(fallback_target.as_deref());
            let link_target = match stable_obs.as_ref() {
                Some((before, after)) => {
                    let t1 = skill_identity::reconcile_broken_link_target_display(
                        resolved_or_fallback,
                        before.raw_link_target.as_deref(),
                    );
                    let t2 = skill_identity::reconcile_broken_link_target_display(
                        resolved_or_fallback,
                        after.raw_link_target.as_deref(),
                    );
                    match (t1, t2) {
                        (Some(a), Some(b)) if a == b => Some(a),
                        _ => None,
                    }
                }
                None => resolved_or_fallback
                    .map(clean_link_target_display)
                    .filter(|s| !s.trim().is_empty()),
            };
            let (broken_phys_id, broken_leaf_fp) = match stable_obs {
                Some((before, _)) if link_target.is_some() => {
                    (Some(before.physical_id), Some(before.leaf_fingerprint))
                }
                _ => (None, None),
            };
            out.push(DiskSkillCandidate {
                relative_path: rel_path.to_string(),
                entry_path: entry_path.to_path_buf(),
                phys_id: broken_phys_id,
                leaf_fingerprint: broken_leaf_fp,
                entry_kind: Some(entry_kind),
                resolved_dir: None,
                resolved_dir_id: None,
                skill_md_path: None,
                skill_md_stat: None,
                is_link: true,
                link_target,
                is_broken: true,
            });
        }
        NonWakingPathStatus::MissingTail { .. } => {
            out.push(DiskSkillCandidate {
                relative_path: rel_path.to_string(),
                entry_path: entry_path.to_path_buf(),
                phys_id: link_phys_id,
                leaf_fingerprint: None,
                entry_kind: Some(entry_kind),
                resolved_dir: None,
                resolved_dir_id: None,
                skill_md_path: None,
                skill_md_stat: None,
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
                SkillMdProbe::Found(skill_md, skill_md_stat) => {
                    let resolved_dir_id =
                        skill_identity::physical_dir_id_validated(&resolved_path);
                    out.push(DiskSkillCandidate {
                        relative_path: rel_path.to_string(),
                        entry_path: entry_path.to_path_buf(),
                        phys_id: link_phys_id,
                        leaf_fingerprint: None,
                        entry_kind: Some(entry_kind),
                        resolved_dir: Some(resolved_path.clone()),
                        resolved_dir_id,
                        skill_md_path: Some(skill_md),
                        skill_md_stat,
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
            SkillMdProbe::Found(skill_md, skill_md_stat) => {
                let logical_entry_path = link_entry_path.join("subskills").join(&name);
                let rel_path = match logical_entry_path.strip_prefix(root) {
                    Ok(rel) => {
                        normalize_relative_path_for_os(&rel.to_string_lossy(), cfg!(windows))
                    }
                    Err(_) => continue,
                };
                let child_id = skill_identity::physical_dir_id_validated(&valid_child);
                out.push(DiskSkillCandidate {
                    relative_path: rel_path,
                    entry_path: logical_entry_path,
                    phys_id: child_id,
                    leaf_fingerprint: None,
                    entry_kind: Some(EntryKind::Other),
                    resolved_dir: Some(valid_child),
                    resolved_dir_id: child_id,
                    skill_md_path: Some(skill_md),
                    skill_md_stat,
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

#[inline]
fn is_path_sep_for_os(byte: u8, is_windows: bool) -> bool {
    if is_windows {
        byte == b'/' || byte == b'\\'
    } else {
        byte == b'/'
    }
}

/// Platform-accurate relative path normalization preserving literal `\` bytes
/// inside POSIX filename components while normalizing `\` -> `/` on Windows
/// (`CODEX-W8-W3-3`).
fn normalize_relative_path_for_os(rel: &str, is_windows: bool) -> String {
    let trimmed = rel.trim();
    if is_windows {
        return target_registry::normalize_relative_path(trimmed);
    }
    let mut parts: Vec<&str> = Vec::new();
    for seg in trimmed.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        parts.push(seg);
    }
    parts.join("/")
}

fn normalize_relative_path_cow_for_os<'a>(
    rel: &'a str,
    is_windows: bool,
) -> std::borrow::Cow<'a, str> {
    if is_windows {
        return target_registry::normalize_relative_path_cow(rel);
    }
    if !rel.is_empty()
        && rel.trim() == rel
        && !rel.starts_with('/')
        && !rel.ends_with('/')
        && !rel.contains("//")
        && rel != "."
        && !rel.starts_with("./")
        && !rel.ends_with("/.")
        && !rel.contains("/./")
    {
        std::borrow::Cow::Borrowed(rel)
    } else {
        std::borrow::Cow::Owned(normalize_relative_path_for_os(rel, false))
    }
}

/// Exact suffix match for an aliased root comparing the candidate's ACTUAL
/// path suffix below `validated_root_prefix` against the stored path suffix
/// below any verified root alias (`CODEX-W8-W3-3`). Never folds case and
/// preserves literal `\` bytes on POSIX.
fn matches_entry_exact_for_os(
    validated_root_prefix: &str,
    alias_prefixes: &[String],
    entry_path: &Path,
    stored_path: &Path,
    is_windows: bool,
) -> bool {
    if entry_path == stored_path {
        return true;
    }
    if !alias_prefixes.is_empty() {
        // Fast raw-byte slice match (`memcmp` only, zero UTF-8 conversion
        // or heap allocations) for aliased roots such as macOS `/var -> /private/var`,
        // Windows 8.3 short paths, or home junctions/symlinks.
        let val_prefix_bytes = validated_root_prefix.as_bytes();
        let entry_raw = entry_path.as_os_str().as_encoded_bytes();
        if !val_prefix_bytes.is_empty()
            && val_prefix_bytes != b"/"
            && entry_raw.len() > val_prefix_bytes.len() + 1
            && &entry_raw[..val_prefix_bytes.len()] == val_prefix_bytes
            && is_path_sep_for_os(entry_raw[val_prefix_bytes.len()], is_windows)
        {
            let entry_tail = &entry_raw[val_prefix_bytes.len() + 1..];
            let stored_raw = stored_path.as_os_str().as_encoded_bytes();
            for alias in alias_prefixes {
                let alias_bytes = alias.as_bytes();
                if stored_raw.len() == alias_bytes.len() + 1 + entry_tail.len()
                    && is_path_sep_for_os(stored_raw[alias_bytes.len()], is_windows)
                    && &stored_raw[..alias_bytes.len()] == alias_bytes
                    && &stored_raw[alias_bytes.len() + 1..] == entry_tail
                {
                    return true;
                }
            }
        }
    }
    let entry_lossy = entry_path.to_string_lossy();
    let stored_lossy = stored_path.to_string_lossy();
    if paths_lexically_exact_same_for_os(entry_lossy.as_ref(), stored_lossy.as_ref(), is_windows) {
        return true;
    }
    if alias_prefixes.is_empty() {
        return false;
    }
    let Some(entry_tail) = strip_exact_codepoint_root_prefix_for_os(
        entry_lossy.as_ref(),
        validated_root_prefix,
        is_windows,
    ) else {
        return false;
    };
    let entry_tail_bytes = entry_tail.as_bytes();
    for alias in alias_prefixes {
        let Some(stored_tail) =
            strip_exact_codepoint_root_prefix_for_os(stored_lossy.as_ref(), alias, is_windows)
        else {
            continue;
        };
        let stored_tail_bytes = stored_tail.as_bytes();
        if stored_tail_bytes.len() != entry_tail_bytes.len() {
            continue;
        }
        let tail_matches = if is_windows {
            stored_tail_bytes
                .iter()
                .zip(entry_tail_bytes.iter())
                .all(|(&a, &b)| {
                    let na = if a == b'\\' { b'/' } else { a };
                    let nb = if b == b'\\' { b'/' } else { b };
                    na == nb
                })
        } else {
            stored_tail_bytes == entry_tail_bytes
        };
        if tail_matches {
            return true;
        }
    }
    false
}

fn strip_verbatim_slice_for_os(raw: &str, is_windows: bool) -> &str {
    if is_windows {
        let stripped = if raw.starts_with(r"\\?\") && !raw.starts_with(r"\\?\UNC\") {
            &raw[4..]
        } else {
            raw
        };
        stripped.trim_end_matches(['/', '\\'])
    } else {
        let trimmed = raw.trim_end_matches('/');
        if trimmed.is_empty() && raw.starts_with('/') {
            "/"
        } else {
            trimmed
        }
    }
}

/// Platform-accurate exact codepoint path equality (never folds ASCII or Unicode
/// case; on POSIX `\` is an ordinary literal filename byte and `\\?\` is never
/// stripped) (`CODEX-W8-W3-3`).
fn paths_lexically_exact_same_for_os(a: &str, b: &str, is_windows: bool) -> bool {
    let sa = strip_verbatim_slice_for_os(a, is_windows);
    let sb = strip_verbatim_slice_for_os(b, is_windows);
    if sa.len() != sb.len() {
        return false;
    }
    if !is_windows {
        return sa.as_bytes() == sb.as_bytes();
    }
    sa.bytes().zip(sb.bytes()).all(|(x, y)| {
        let nx = if x == b'\\' { b'/' } else { x };
        let ny = if y == b'\\' { b'/' } else { y };
        nx == ny
    })
}

/// Platform-accurate exact codepoint prefix strip returning the relative tail
/// below `root` (`CODEX-W8-W3-3`). Never folds case and preserves literal `\`
/// bytes on POSIX.
fn strip_exact_codepoint_root_prefix_for_os<'a>(
    path: &'a str,
    root: &str,
    is_windows: bool,
) -> Option<&'a str> {
    let cleaned_path = strip_verbatim_slice_for_os(path, is_windows);
    let cleaned_root = strip_verbatim_slice_for_os(root, is_windows);
    if cleaned_root.is_empty() {
        return None;
    }
    if !is_windows && cleaned_root == "/" {
        return cleaned_path
            .strip_prefix('/')
            .filter(|tail| !tail.is_empty());
    }
    let path_bytes = cleaned_path.as_bytes();
    let root_bytes = cleaned_root.as_bytes();
    if path_bytes.len() <= root_bytes.len() + 1 {
        return None;
    }
    if !is_path_sep_for_os(path_bytes[root_bytes.len()], is_windows) {
        return None;
    }
    let prefix_matches = if is_windows {
        path_bytes[..root_bytes.len()]
            .iter()
            .zip(root_bytes.iter())
            .all(|(&a, &b)| {
                let na = if a == b'\\' { b'/' } else { a };
                let nb = if b == b'\\' { b'/' } else { b };
                na == nb
            })
    } else {
        &path_bytes[..root_bytes.len()] == root_bytes
    };
    if !prefix_matches {
        return None;
    }
    let tail = &cleaned_path[root_bytes.len() + 1..];
    (!tail.is_empty()).then_some(tail)
}

/// Exact case-preserving lexical comparison for two paths already known to live
/// under the same evaluated root (used only to avoid an extra physical-ID query
/// when exact spellings are byte-identical).
fn paths_lexically_exact_same(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    paths_lexically_exact_same_for_os(
        a.to_string_lossy().as_ref(),
        b.to_string_lossy().as_ref(),
        cfg!(windows),
    )
}

enum IndexSlot {
    One(usize),
    Many(Vec<usize>),
}

impl IndexSlot {
    fn push(&mut self, idx: usize) {
        match self {
            IndexSlot::One(first) => {
                let f = *first;
                *self = IndexSlot::Many(vec![f, idx]);
            }
            IndexSlot::Many(vec) => vec.push(idx),
        }
    }

    fn as_slice(&self) -> &[usize] {
        match self {
            IndexSlot::One(idx) => std::slice::from_ref(idx),
            IndexSlot::Many(vec) => vec.as_slice(),
        }
    }
}

/// O(N) per-root index over a root's registered `deployments` and
/// `target_entries`, supporting O(1) exact-relative lookup with zero per-row
/// heap Vecs on unique slots plus lazily built folded maps and lazy-cached
/// confirmed `PhysicalEntryId` verification for potential case aliases
/// (`CODEX-W8-W2-18`, `CODEX-W8-W2-5`).
struct RootRowIndex<'a> {
    validated_root: &'a Path,
    validated_root_prefix: String,
    alias_prefixes: Vec<String>,
    case_insensitive: bool,
    deployments: &'a [(&'a DeploymentRecord, PathBuf)],
    dep_phys_cache: Vec<Option<Option<PhysicalEntryId>>>,
    dep_exact: HashMap<std::borrow::Cow<'a, str>, IndexSlot>,
    dep_needs_case_fold: bool,
    dep_folded: Option<HashMap<String, Vec<usize>>>,
    target_entries: &'a [&'a TargetEntryRecord],
    te_phys_cache: Vec<Option<Option<PhysicalEntryId>>>,
    te_exact: HashMap<std::borrow::Cow<'a, str>, IndexSlot>,
    te_needs_case_fold: bool,
    te_folded: Option<HashMap<String, Vec<usize>>>,
}

fn strip_verbatim_slice(raw: &str) -> &str {
    strip_verbatim_slice_for_os(raw, cfg!(windows))
}

impl<'a> RootRowIndex<'a> {
    fn build(
        validated_root: &'a Path,
        verified_root_aliases: &'a [PathBuf],
        deployments: &'a [(&'a DeploymentRecord, PathBuf)],
        target_entries: &'a [&'a TargetEntryRecord],
        case_insensitive: bool,
    ) -> Self {
        let validated_root_prefix =
            strip_verbatim_slice(&validated_root.to_string_lossy()).to_string();
        let alias_prefixes: Vec<String> = verified_root_aliases
            .iter()
            .filter_map(|p| {
                let raw = p.to_string_lossy();
                let cleaned = strip_verbatim_slice(&raw);
                (!cleaned.is_empty()).then(|| cleaned.to_string())
            })
            .collect();
        let mut dep_exact: HashMap<std::borrow::Cow<'a, str>, IndexSlot> =
            HashMap::with_capacity(deployments.len());
        let mut dep_needs_case_fold = false;
        for (idx, (dep, _)) in deployments.iter().enumerate() {
            let norm = normalize_relative_path_cow_for_os(&dep.relative_path, cfg!(windows));
            if !dep_needs_case_fold && norm.bytes().any(|b| b.is_ascii_uppercase() || !b.is_ascii())
            {
                dep_needs_case_fold = true;
            }
            dep_exact
                .entry(norm)
                .and_modify(|slot| slot.push(idx))
                .or_insert(IndexSlot::One(idx));
        }

        let mut te_exact: HashMap<std::borrow::Cow<'a, str>, IndexSlot> =
            HashMap::with_capacity(target_entries.len());
        let mut te_needs_case_fold = false;
        for (idx, te) in target_entries.iter().enumerate() {
            let norm = normalize_relative_path_cow_for_os(&te.relative_path, cfg!(windows));
            if !te_needs_case_fold && norm.bytes().any(|b| b.is_ascii_uppercase() || !b.is_ascii()) {
                te_needs_case_fold = true;
            }
            te_exact
                .entry(norm)
                .and_modify(|slot| slot.push(idx))
                .or_insert(IndexSlot::One(idx));
        }

        Self {
            validated_root,
            validated_root_prefix,
            alias_prefixes,
            case_insensitive,
            deployments,
            dep_phys_cache: vec![None; deployments.len()],
            dep_exact,
            dep_needs_case_fold,
            dep_folded: None,
            target_entries,
            te_phys_cache: vec![None; target_entries.len()],
            te_exact,
            te_needs_case_fold,
            te_folded: None,
        }
    }

    fn ensure_dep_folded(&mut self) {
        if self.dep_folded.is_some() {
            return;
        }
        let mut map: HashMap<String, Vec<usize>> = HashMap::with_capacity(self.deployments.len());
        for (idx, (dep, _)) in self.deployments.iter().enumerate() {
            let folded =
                target_registry::fold_relative_path_for_fs(&dep.relative_path, self.case_insensitive);
            map.entry(folded).or_default().push(idx);
        }
        self.dep_folded = Some(map);
    }

    fn ensure_te_folded(&mut self) {
        if self.te_folded.is_some() {
            return;
        }
        let mut map: HashMap<String, Vec<usize>> =
            HashMap::with_capacity(self.target_entries.len());
        for (idx, te) in self.target_entries.iter().enumerate() {
            let folded =
                target_registry::fold_relative_path_for_fs(&te.relative_path, self.case_insensitive);
            map.entry(folded).or_default().push(idx);
        }
        self.te_folded = Some(map);
    }

    /// Match a stored row path against a discovered `entry_path` under
    /// `validated_root` without per-skill OS ancestor walks or heap allocations
    /// when the row was persisted through a verified root alias (e.g. macOS
    /// `/var -> /private/var`, Windows 8.3 short paths, or a home
    /// junction/symlink) and the candidate's actual suffix below `validated_root`
    /// matches the stored suffix below the verified alias (`CODEX-W8-W3-3`).
    fn matches_entry_exact(&self, entry_path: &Path, stored_path: &Path) -> bool {
        matches_entry_exact_for_os(
            &self.validated_root_prefix,
            &self.alias_prefixes,
            entry_path,
            stored_path,
            cfg!(windows),
        )
    }

    fn resolve_direct_child_under_validated_root(&self, stored_path: &Path) -> Option<PathBuf> {
        if self.alias_prefixes.is_empty() {
            return None;
        }
        let stored_lossy = stored_path.to_string_lossy();
        for alias in &self.alias_prefixes {
            let Some(tail) = strip_exact_codepoint_root_prefix_for_os(
                stored_lossy.as_ref(),
                alias,
                cfg!(windows),
            ) else {
                continue;
            };
            if !tail.is_empty()
                && !tail.bytes().any(|b| is_path_sep_for_os(b, cfg!(windows)))
                && tail != "."
                && tail != ".."
            {
                return Some(self.validated_root.join(tail));
            }
        }
        None
    }

    fn dep_phys_id(&mut self, idx: usize) -> Option<PhysicalEntryId> {
        if let Some(cached) = self.dep_phys_cache[idx] {
            return cached;
        }
        let dep_path = &self.deployments[idx].1;
        let resolved = if dep_path.starts_with(self.validated_root) {
            skill_identity::physical_entry_id_under_validated_parent(dep_path)
        } else if let Some(rebased) = self.resolve_direct_child_under_validated_root(dep_path) {
            skill_identity::physical_entry_id_under_validated_parent(&rebased)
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
        } else if let Some(rebased) = self.resolve_direct_child_under_validated_root(te_path) {
            skill_identity::physical_entry_id_under_validated_parent(&rebased)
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
        // 1. Exact relative-path match first (fast path: zero allocations).
        if let Some(slot) = self.dep_exact.get(relative_path) {
            let indices = slot.as_slice();
            let mut best: Option<usize> = None;
            let mut needs_phys_fallback = false;
            for &idx in indices {
                let (dep, dep_path) = &self.deployments[idx];
                if self.matches_entry_exact(entry_path, dep_path) {
                    if primary_target_id.is_some_and(|pid| dep.target_id == pid) {
                        return Some(&self.deployments[idx]);
                    }
                    if best.is_none() {
                        best = Some(idx);
                    }
                } else {
                    needs_phys_fallback = true;
                }
            }
            if !needs_phys_fallback {
                if let Some(idx) = best {
                    return Some(&self.deployments[idx]);
                }
            } else {
                let cloned = indices.to_vec();
                for idx in cloned {
                    let (dep, dep_path) = &self.deployments[idx];
                    let confirmed = self.matches_entry_exact(entry_path, dep_path)
                        || {
                            let cand_id = Self::candidate_phys_id(entry_path, candidate_phys_cache);
                            match (cand_id, self.dep_phys_id(idx)) {
                                (Some(a), Some(b)) => a == b,
                                (None, None) => {
                                    skill_identity::same_physical_entry_non_waking(
                                        entry_path, dep_path,
                                    )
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
        }

        // 2. Folded relative-path narrowing (built lazily on first miss when
        //    `case_insensitive` is true): ONLY accept if confirmed by an equal
        //    OS PhysicalEntryId (`CODEX-W8-W2-5`). Skip completely when all
        //    indexed rows and the probe are already lowercase ASCII.
        if !self.case_insensitive
            || self.deployments.is_empty()
            || (!self.dep_needs_case_fold
                && !relative_path
                    .bytes()
                    .any(|b| b.is_ascii_uppercase() || !b.is_ascii()))
        {
            return None;
        }
        self.ensure_dep_folded();
        let folded_rel =
            target_registry::fold_relative_path_for_fs(relative_path, self.case_insensitive);
        if let Some(indices) = self
            .dep_folded
            .as_ref()
            .and_then(|m| m.get(&folded_rel))
            .cloned()
        {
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
        // 1. Exact relative-path match first (fast path: zero allocations).
        if let Some(slot) = self.te_exact.get(relative_path) {
            let indices = slot.as_slice();
            let mut needs_phys_fallback = false;
            for &idx in indices {
                let te = self.target_entries[idx];
                let te_path = Path::new(&te.found_path);
                if self.matches_entry_exact(entry_path, te_path) {
                    return Some(te);
                }
                needs_phys_fallback = true;
            }
            if needs_phys_fallback {
                let cloned = indices.to_vec();
                for idx in cloned {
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
        }

        // 2. Folded relative-path narrowing (built lazily on first miss when
        //    `case_insensitive` is true) with mandatory confirmed physical ID
        //    equality (`CODEX-W8-W2-5`). Skip completely when all indexed rows
        //    and the probe are already lowercase ASCII.
        if !self.case_insensitive
            || self.target_entries.is_empty()
            || (!self.te_needs_case_fold
                && !relative_path
                    .bytes()
                    .any(|b| b.is_ascii_uppercase() || !b.is_ascii()))
        {
            return None;
        }
        self.ensure_te_folded();
        let folded_rel =
            target_registry::fold_relative_path_for_fs(relative_path, self.case_insensitive);
        if let Some(indices) = self
            .te_folded
            .as_ref()
            .and_then(|m| m.get(&folded_rel))
            .cloned()
        {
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
    let Some(central_path_str) = snapshot.skill_central_paths.get(&dep.skill_id) else {
        return false;
    };
    let central_path = Path::new(central_path_str);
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
            SkillMdProbe::Found(skill_md, skill_md_stat) => {
                let slug = fallback_slug
                    .map(str::to_string)
                    .unwrap_or_else(|| skill_identity::folder_slug_from_path(&dir.to_string_lossy(), ""));
                push_vendor_entry(
                    &skill_md,
                    skill_md_stat,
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
                            SkillMdProbe::Found(skill_md, skill_md_stat) => {
                                let rel = path
                                    .strip_prefix(base_root)
                                    .ok()
                                    .map(|r| {
                                        normalize_relative_path_for_os(
                                            &r.to_string_lossy(),
                                            cfg!(windows),
                                        )
                                    })
                                    .unwrap_or_else(|| name.clone());
                                push_vendor_entry(
                                    &skill_md,
                                    skill_md_stat,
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
                        SkillMdProbe::Found(skill_md, skill_md_stat) => {
                            let rel = path
                                .strip_prefix(base_root)
                                .ok()
                                .map(|r| {
                                    normalize_relative_path_for_os(
                                        &r.to_string_lossy(),
                                        cfg!(windows),
                                    )
                                })
                                .unwrap_or_else(|| name.clone());
                            push_vendor_entry(
                                &skill_md,
                                skill_md_stat,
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
    skill_md_stat: Option<FastFileStat>,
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
    let meta = match read_frontmatter_cached(skill_md, skill_md_stat) {
        Ok(meta) => meta,
        Err((err_kind, msg)) => {
            incomplete_roots.push(RootSkipReasonDto {
                root_label: read_root.label.clone(),
                path: Some(skill_md.to_string_lossy().to_string()),
                kind: err_kind.to_string(),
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
    let description_len = meta.description_len;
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
            Ok(json) => match parse_antigravity_disabled_plugins(&json) {
                Ok(disabled) => disabled,
                Err(err) => {
                    let reason = RootSkipReasonDto {
                        root_label: read_root.label.clone(),
                        path: Some(config_path.to_string_lossy().to_string()),
                        kind: "config_parse_error".to_string(),
                        message: format!("Invalid Antigravity config.json: {err}"),
                    };
                    root_dto.skip_reason = Some(reason.clone());
                    incomplete_roots.push(reason);
                    return;
                }
            },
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

fn parse_json_enablement_object(
    obj: &serde_json::Map<String, serde_json::Value>,
    context: &str,
) -> Result<bool, String> {
    let enabled_opt = match obj.get("enabled") {
        None => None,
        Some(v) => match v.as_bool() {
            Some(b) => Some(b),
            None => {
                return Err(format!(
                    "{context} declares non-boolean 'enabled' field"
                ));
            }
        },
    };
    let disabled_opt = match obj.get("disabled") {
        None => None,
        Some(v) => match v.as_bool() {
            Some(b) => Some(b),
            None => {
                return Err(format!(
                    "{context} declares non-boolean 'disabled' field"
                ));
            }
        },
    };
    if let (Some(e), Some(d)) = (enabled_opt, disabled_opt) {
        if e == d {
            return Err(format!(
                "{context} declares contradictory 'enabled' ({e}) and 'disabled' ({d}) fields"
            ));
        }
    }
    Ok(enabled_opt == Some(false) || disabled_opt == Some(true))
}

fn parse_disabled_plugin_string_array(
    val: &serde_json::Value,
    field_name: &str,
    disabled: &mut HashSet<String>,
) -> Result<(), String> {
    let Some(arr) = val.as_array() else {
        return Err(format!("field '{field_name}' must be an array of strings"));
    };
    for item in arr {
        let Some(name) = item.as_str() else {
            return Err(format!("field '{field_name}' contains a non-string entry"));
        };
        let trimmed = name.trim();
        if !trimmed.is_empty() {
            disabled.insert(trimmed.to_ascii_lowercase());
        }
    }
    Ok(())
}

fn parse_antigravity_disabled_plugins(
    config: &serde_json::Value,
) -> Result<HashSet<String>, String> {
    let Some(root_obj) = config.as_object() else {
        return Err("root value must be a JSON object".to_string());
    };
    let mut disabled = HashSet::new();

    for key in ["disabledPlugins", "disabled_plugins"] {
        if let Some(val) = root_obj.get(key) {
            parse_disabled_plugin_string_array(val, key, &mut disabled)?;
        }
    }

    if let Some(plugins_val) = root_obj.get("plugins") {
        let Some(plugins_obj) = plugins_val.as_object() else {
            return Err("field 'plugins' must be a JSON object".to_string());
        };
        collect_disabled_from_plugin_map(plugins_obj, true, &mut disabled)?;
        for nested_key in ["installed", "entries"] {
            if let Some(nested_val) = plugins_obj.get(nested_key) {
                let Some(nested_obj) = nested_val.as_object() else {
                    return Err(format!("field 'plugins.{nested_key}' must be a JSON object"));
                };
                collect_disabled_from_plugin_map(nested_obj, false, &mut disabled)?;
            }
        }
        for list_key in ["disabled", "disabledPlugins", "disabled_plugins"] {
            if let Some(val) = plugins_obj.get(list_key) {
                parse_disabled_plugin_string_array(val, &format!("plugins.{list_key}"), &mut disabled)?;
            }
        }
    }

    Ok(disabled)
}

fn collect_disabled_from_plugin_map(
    map: &serde_json::Map<String, serde_json::Value>,
    skip_structural_keys: bool,
    disabled: &mut HashSet<String>,
) -> Result<(), String> {
    for (name, val) in map {
        if skip_structural_keys
            && matches!(
                name.as_str(),
                "installed" | "entries" | "disabled" | "disabledPlugins" | "disabled_plugins"
            )
        {
            continue;
        }
        let is_disabled = match val {
            serde_json::Value::Bool(enabled) => !*enabled,
            serde_json::Value::Object(obj) => {
                parse_json_enablement_object(obj, &format!("plugin entry '{name}'"))?
            }
            _ => {
                return Err(format!(
                    "plugin entry '{name}' has invalid enablement value (expected boolean or object)"
                ));
            }
        };
        if is_disabled {
            disabled.insert(name.trim().to_ascii_lowercase());
        }
    }
    Ok(())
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
                    let Some(obj) = json.as_object() else {
                        return PluginManifestState::Inaccessible(RootSkipReasonDto {
                            root_label: root_label.to_string(),
                            path: Some(path.to_string_lossy().to_string()),
                            kind: "config_parse_error".to_string(),
                            message: format!(
                                "Plugin manifest {} must be a JSON object",
                                path.display()
                            ),
                        });
                    };
                    let is_disabled = match parse_json_enablement_object(
                        obj,
                        &format!("plugin manifest {}", path.display()),
                    ) {
                        Ok(d) => d,
                        Err(msg) => {
                            return PluginManifestState::Inaccessible(RootSkipReasonDto {
                                root_label: root_label.to_string(),
                                path: Some(path.to_string_lossy().to_string()),
                                kind: "config_parse_error".to_string(),
                                message: msg,
                            });
                        }
                    };
                    let name = obj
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
        type ScopedPath = Vec<(String, usize)>;

        fn resolve_scoped_path(
            raw_path: &[String],
            array_counts: &HashMap<ScopedPath, usize>,
        ) -> ScopedPath {
            let mut scoped: ScopedPath = Vec::with_capacity(raw_path.len());
            for seg in raw_path {
                scoped.push((seg.clone(), 0));
                if let Some(&count) = array_counts.get(&scoped) {
                    scoped.last_mut().unwrap().1 = count;
                }
            }
            scoped
        }

        fn array_key_for_raw_path(
            raw_path: &[String],
            array_counts: &HashMap<ScopedPath, usize>,
        ) -> ScopedPath {
            let mut scoped = if raw_path.len() > 1 {
                resolve_scoped_path(&raw_path[..raw_path.len() - 1], array_counts)
            } else {
                Vec::new()
            };
            if let Some(last) = raw_path.last() {
                scoped.push((last.clone(), 0));
            }
            scoped
        }

        let mut toggles: Vec<CodexPluginToggle> = Vec::new();
        let mut current_table_raw: Vec<String> = Vec::new();
        let mut current_table_scoped: ScopedPath = Vec::new();
        let mut array_counts: HashMap<ScopedPath, usize> = HashMap::new();
        let mut explicit_tables: HashSet<ScopedPath> = HashSet::new();
        let mut implicit_tables: HashSet<ScopedPath> = HashSet::new();
        let mut dotted_tables: HashSet<ScopedPath> = HashSet::new();
        let mut inline_tables: HashSet<ScopedPath> = HashSet::new();
        let mut scalar_keys: HashSet<ScopedPath> = HashSet::new();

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

                let array_key = array_key_for_raw_path(&table_path, &array_counts);
                let scoped_parent_len = array_key.len().saturating_sub(1);

                // Reject conflicting scalar or inline-table prefixes.
                for prefix_len in 1..=scoped_parent_len {
                    let prefix = &array_key[..prefix_len];
                    if scalar_keys.contains(prefix) || inline_tables.contains(prefix) {
                        return Err(format!(
                            "conflicting table redefinition of scalar or inline table on line {header_line}"
                        ));
                    }
                }

                if is_array_table {
                    if table_path.first().map(String::as_str) == Some("plugins") {
                        return Err(format!(
                            "invalid array-of-tables under [plugins] on line {header_line}"
                        ));
                    }
                    if explicit_tables.contains(&array_key)
                        || implicit_tables.contains(&array_key)
                        || dotted_tables.contains(&array_key)
                        || inline_tables.contains(&array_key)
                        || scalar_keys.contains(&array_key)
                    {
                        return Err(format!(
                            "cannot redefine table or scalar as array-of-tables on line {header_line}"
                        ));
                    }
                    for prefix_len in 1..=scoped_parent_len {
                        implicit_tables.insert(array_key[..prefix_len].to_vec());
                    }
                    let count = {
                        let entry = array_counts.entry(array_key.clone()).or_insert(0);
                        *entry += 1;
                        *entry
                    };
                    let mut element_scoped = array_key;
                    element_scoped.last_mut().unwrap().1 = count;
                    // Drop any nested array counters strictly beneath this
                    // newly opened element so nested `[[parent.child]]` arrays
                    // start fresh per element.
                    array_counts.retain(|k, _| {
                        !(k.len() > element_scoped.len()
                            && k[..element_scoped.len()] == element_scoped[..])
                    });
                    current_table_raw = table_path;
                    current_table_scoped = element_scoped;
                } else {
                    if array_counts.contains_key(&array_key)
                        || explicit_tables.contains(&array_key)
                        || dotted_tables.contains(&array_key)
                        || inline_tables.contains(&array_key)
                        || scalar_keys.contains(&array_key)
                    {
                        return Err(format!(
                            "duplicate or conflicting table header on line {header_line}"
                        ));
                    }
                    for prefix_len in 1..=scoped_parent_len {
                        implicit_tables.insert(array_key[..prefix_len].to_vec());
                    }
                    explicit_tables.insert(array_key.clone());
                    current_table_raw = table_path;
                    current_table_scoped = array_key;
                }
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

            let mut full_raw = Vec::with_capacity(current_table_raw.len() + key_path.len());
            full_raw.extend(current_table_raw.iter().cloned());
            full_raw.extend(key_path.iter().cloned());

            let mut full_scoped =
                Vec::with_capacity(current_table_scoped.len() + key_path.len());
            full_scoped.extend(current_table_scoped.iter().cloned());
            for seg in &key_path {
                full_scoped.push((seg.clone(), 0));
            }

            // Validate every dotted-key prefix beneath the current table header.
            for prefix_len in (current_table_scoped.len() + 1)..full_scoped.len() {
                let prefix = &full_scoped[..prefix_len];
                if scalar_keys.contains(prefix)
                    || inline_tables.contains(prefix)
                    || explicit_tables.contains(prefix)
                    || array_counts.contains_key(prefix)
                {
                    return Err(format!(
                        "cannot assign nested key under existing scalar, inline table, or table on line {stmt_line}"
                    ));
                }
                dotted_tables.insert(prefix.to_vec());
                implicit_tables.insert(prefix.to_vec());
            }

            if scalar_keys.contains(&full_scoped)
                || explicit_tables.contains(&full_scoped)
                || implicit_tables.contains(&full_scoped)
                || dotted_tables.contains(&full_scoped)
                || inline_tables.contains(&full_scoped)
                || array_counts.contains_key(&full_scoped)
            {
                return Err(format!(
                    "duplicate or conflicting key assignment on line {stmt_line}"
                ));
            }

            if matches!(val, TomlVal::InlineTable(_)) {
                inline_tables.insert(full_scoped.clone());
                record_inline_table_keys(
                    &full_scoped,
                    &val,
                    stmt_line,
                    &mut scalar_keys,
                    &mut inline_tables,
                )?;
            } else {
                scalar_keys.insert(full_scoped);
            }

            if current_table_raw.is_empty()
                || current_table_raw.first().map(String::as_str) == Some("plugins")
            {
                apply_codex_plugin_assignment(&full_raw, val, stmt_line, &mut toggles)?;
            }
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
        let start_line = self.line;
        let start = self.pos;
        while let Some(ch) = self.peek() {
            if matches!(ch, '\r' | '\n' | '#' | ',' | ']' | '}') {
                break;
            }
            self.bump();
        }
        let token = self.src[start..self.pos].trim();
        if token.is_empty() {
            return Err(format!("expected value on line {start_line}"));
        }
        match token {
            "true" => Ok(TomlVal::Bool(true)),
            "false" => Ok(TomlVal::Bool(false)),
            _ if is_valid_toml_bare_scalar(token) => Ok(TomlVal::Other),
            _ => Err(format!("invalid TOML scalar literal on line {start_line}")),
        }
    }
}

fn is_valid_digit_group(s: &str, pred: fn(u8) -> bool) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() || bytes[0] == b'_' || bytes[bytes.len() - 1] == b'_' {
        return false;
    }
    let mut prev_underscore = false;
    for &b in bytes {
        if b == b'_' {
            if prev_underscore {
                return false;
            }
            prev_underscore = true;
        } else if pred(b) {
            prev_underscore = false;
        } else {
            return false;
        }
    }
    true
}

fn is_valid_dec_int_unsigned(s: &str) -> bool {
    if s == "0" {
        return true;
    }
    let bytes = s.as_bytes();
    if bytes.is_empty() || !matches!(bytes[0], b'1'..=b'9') {
        return false;
    }
    is_valid_digit_group(s, |b| b.is_ascii_digit())
}

fn is_valid_toml_integer(token: &str) -> bool {
    if let Some(rest) = token.strip_prefix("0x") {
        return is_valid_digit_group(rest, |b| b.is_ascii_hexdigit());
    }
    if let Some(rest) = token.strip_prefix("0o") {
        return is_valid_digit_group(rest, |b| matches!(b, b'0'..=b'7'));
    }
    if let Some(rest) = token.strip_prefix("0b") {
        return is_valid_digit_group(rest, |b| matches!(b, b'0' | b'1'));
    }
    let unsigned = token
        .strip_prefix('+')
        .or_else(|| token.strip_prefix('-'))
        .unwrap_or(token);
    is_valid_dec_int_unsigned(unsigned)
}

fn is_valid_toml_float(token: &str) -> bool {
    let unsigned = token
        .strip_prefix('+')
        .or_else(|| token.strip_prefix('-'))
        .unwrap_or(token);
    if matches!(unsigned, "inf" | "nan") {
        return true;
    }
    let (mantissa, exp_opt) = match unsigned.find(['e', 'E']) {
        Some(idx) => (&unsigned[..idx], Some(&unsigned[idx + 1..])),
        None => (unsigned, None),
    };
    let (int_part, frac_opt) = match mantissa.split_once('.') {
        Some((i, f)) => (i, Some(f)),
        None => (mantissa, None),
    };
    if frac_opt.is_none() && exp_opt.is_none() {
        return false;
    }
    if !is_valid_dec_int_unsigned(int_part) {
        return false;
    }
    if let Some(frac) = frac_opt {
        if !is_valid_digit_group(frac, |b| b.is_ascii_digit()) {
            return false;
        }
    }
    if let Some(exp) = exp_opt {
        let exp_unsigned = exp
            .strip_prefix('+')
            .or_else(|| exp.strip_prefix('-'))
            .unwrap_or(exp);
        if !is_valid_digit_group(exp_unsigned, |b| b.is_ascii_digit()) {
            return false;
        }
    }
    true
}

fn parse_two_digits(bytes: &[u8]) -> Option<u8> {
    if bytes.len() == 2 && bytes[0].is_ascii_digit() && bytes[1].is_ascii_digit() {
        Some((bytes[0] - b'0') * 10 + (bytes[1] - b'0'))
    } else {
        None
    }
}

fn parse_four_digits(bytes: &[u8]) -> Option<u16> {
    if bytes.len() == 4 && bytes.iter().all(u8::is_ascii_digit) {
        Some(
            u16::from(bytes[0] - b'0') * 1000
                + u16::from(bytes[1] - b'0') * 100
                + u16::from(bytes[2] - b'0') * 10
                + u16::from(bytes[3] - b'0'),
        )
    } else {
        None
    }
}

fn days_in_month(year: u16, month: u8) -> u8 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

fn is_valid_toml_local_date(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return false;
    }
    let Some(year) = parse_four_digits(&b[0..4]) else {
        return false;
    };
    let Some(month) = parse_two_digits(&b[5..7]) else {
        return false;
    };
    let Some(day) = parse_two_digits(&b[8..10]) else {
        return false;
    };
    let max_day = days_in_month(year, month);
    max_day > 0 && (1..=max_day).contains(&day)
}

fn is_valid_toml_local_time(s: &str) -> bool {
    let (core, frac_opt) = match s.split_once('.') {
        Some((c, f)) => (c, Some(f)),
        None => (s, None),
    };
    let b = core.as_bytes();
    // TOML v1.0 / RFC 3339 requires `HH:MM:SS` with mandatory seconds.
    let valid_core = b.len() == 8
        && b[2] == b':'
        && b[5] == b':'
        && matches!(
            (
                parse_two_digits(&b[0..2]),
                parse_two_digits(&b[3..5]),
                parse_two_digits(&b[6..8]),
            ),
            (Some(h), Some(m), Some(sec)) if h <= 23 && m <= 59 && sec <= 60
        );
    if !valid_core {
        return false;
    }
    match frac_opt {
        None => true,
        Some(frac) => !frac.is_empty() && frac.bytes().all(|c| c.is_ascii_digit()),
    }
}

fn is_valid_toml_datetime(token: &str) -> bool {
    if is_valid_toml_local_date(token) || is_valid_toml_local_time(token) {
        return true;
    }
    let b = token.as_bytes();
    if b.len() < 19 || !matches!(b[10], b'T' | b't' | b' ') {
        return false;
    }
    if !is_valid_toml_local_date(&token[..10]) {
        return false;
    }
    let rest = &token[11..];
    if let Some(time_part) = rest.strip_suffix(['Z', 'z']) {
        return is_valid_toml_local_time(time_part);
    }
    if rest.len() >= 14 {
        let tz_start = rest.len() - 6;
        let tz = rest.as_bytes();
        if matches!(tz[tz_start], b'+' | b'-') && tz[tz_start + 3] == b':' {
            let valid_tz = matches!(
                (
                    parse_two_digits(&tz[tz_start + 1..tz_start + 3]),
                    parse_two_digits(&tz[tz_start + 4..tz_start + 6]),
                ),
                (Some(h), Some(m)) if h <= 23 && m <= 59
            );
            return valid_tz && is_valid_toml_local_time(&rest[..tz_start]);
        }
    }
    is_valid_toml_local_time(rest)
}

fn is_valid_toml_bare_scalar(token: &str) -> bool {
    if !token.is_ascii() {
        return false;
    }
    is_valid_toml_integer(token) || is_valid_toml_float(token) || is_valid_toml_datetime(token)
}

fn record_inline_table_keys(
    base_path: &[(String, usize)],
    val: &TomlVal,
    line_no: usize,
    scalar_keys: &mut HashSet<Vec<(String, usize)>>,
    inline_tables: &mut HashSet<Vec<(String, usize)>>,
) -> Result<(), String> {
    if let TomlVal::InlineTable(entries) = val {
        let mut local_dotted_tables: HashSet<Vec<(String, usize)>> = HashSet::new();
        for (sub_key, sub_val) in entries {
            let mut child_path = Vec::with_capacity(base_path.len() + sub_key.len());
            child_path.extend(base_path.iter().cloned());
            for seg in sub_key {
                child_path.push((seg.clone(), 0));
            }
            for prefix_len in (base_path.len() + 1)..child_path.len() {
                let prefix = &child_path[..prefix_len];
                if scalar_keys.contains(prefix) || inline_tables.contains(prefix) {
                    return Err(format!("duplicate key assignment on line {line_no}"));
                }
                local_dotted_tables.insert(prefix.to_vec());
            }
            if scalar_keys.contains(&child_path)
                || inline_tables.contains(&child_path)
                || local_dotted_tables.contains(&child_path)
            {
                return Err(format!("duplicate key assignment on line {line_no}"));
            }
            if matches!(sub_val, TomlVal::InlineTable(_)) {
                inline_tables.insert(child_path.clone());
                record_inline_table_keys(
                    &child_path,
                    sub_val,
                    line_no,
                    scalar_keys,
                    inline_tables,
                )?;
            } else {
                scalar_keys.insert(child_path);
            }
        }
    }
    Ok(())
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

    let settings_path = home.join(".claude").join("settings.json");
    let disabled_by_settings = match read_text_file_non_waking(
        &settings_path,
        &read_root.label,
        MAX_VENDOR_CONFIG_BYTES,
    ) {
        SafeFileRead::NotFound => HashSet::new(),
        SafeFileRead::Skipped(reason) => {
            root_dto.skip_reason = Some(reason.clone());
            incomplete_roots.push(reason);
            return;
        }
        SafeFileRead::Content(raw_settings) => {
            match serde_json::from_str::<serde_json::Value>(&raw_settings)
                .map_err(|err| format!("Failed to parse Claude settings.json: {err}"))
                .and_then(|val| parse_claude_settings_disabled_plugins(&val))
            {
                Ok(disabled) => disabled,
                Err(msg) => {
                    let reason = RootSkipReasonDto {
                        root_label: read_root.label.clone(),
                        path: Some(settings_path.to_string_lossy().to_string()),
                        kind: "config_parse_error".to_string(),
                        message: msg,
                    };
                    root_dto.skip_reason = Some(reason.clone());
                    incomplete_roots.push(reason);
                    return;
                }
            }
        }
    };

    root_dto.available = true;
    let (install_paths, record_errors) = match extract_claude_plugin_install_paths(&parsed) {
        Ok(res) => res,
        Err(msg) => {
            let reason = RootSkipReasonDto {
                root_label: read_root.label.clone(),
                path: Some(manifest_path.to_string_lossy().to_string()),
                kind: "config_parse_error".to_string(),
                message: format!("Invalid Claude installed_plugins.json: {msg}"),
            };
            root_dto.skip_reason = Some(reason.clone());
            incomplete_roots.push(reason);
            return;
        }
    };
    for err_msg in record_errors {
        incomplete_roots.push(RootSkipReasonDto {
            root_label: read_root.label.clone(),
            path: Some(manifest_path.to_string_lossy().to_string()),
            kind: "config_parse_error".to_string(),
            message: err_msg,
        });
    }

    let mut seen_install_dirs: Vec<PathBuf> = Vec::new();
    let mut visited = HashSet::new();

    for (plugin_label, raw_install_path) in install_paths {
        if plugin_label
            .as_deref()
            .is_some_and(|label| disabled_by_settings.contains(&label.to_ascii_lowercase()))
        {
            continue;
        }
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

fn parse_claude_settings_disabled_plugins(
    settings: &serde_json::Value,
) -> Result<HashSet<String>, String> {
    let Some(obj) = settings.as_object() else {
        return Err("Claude settings.json must be a JSON object".to_string());
    };
    let mut disabled = HashSet::new();
    if let Some(enabled_val) = obj.get("enabledPlugins") {
        let Some(map) = enabled_val.as_object() else {
            return Err("Claude settings.json 'enabledPlugins' must be a JSON object".to_string());
        };
        for (key, val) in map {
            let Some(flag) = val.as_bool() else {
                return Err(format!(
                    "Claude settings.json 'enabledPlugins.{key}' must be a boolean"
                ));
            };
            if !flag {
                disabled.insert(key.trim().to_ascii_lowercase());
            }
        }
    }
    Ok(disabled)
}

fn extract_claude_plugin_install_paths(
    root: &serde_json::Value,
) -> Result<(Vec<(Option<String>, String)>, Vec<String>), String> {
    let mut results = Vec::new();
    let mut errors = Vec::new();
    match root {
        serde_json::Value::Array(items) => {
            for item in items {
                push_claude_plugin_record(None, item, &mut results, &mut errors);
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
                            push_claude_plugin_record(
                                Some(key.as_str()),
                                val,
                                &mut results,
                                &mut errors,
                            );
                        }
                    }
                    serde_json::Value::Array(items) => {
                        for item in items {
                            push_claude_plugin_record(None, item, &mut results, &mut errors);
                        }
                    }
                    _ => {
                        return Err("field 'plugins' must be an object or array".to_string());
                    }
                }
            } else {
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                for key in keys {
                    if key == "version" {
                        continue;
                    }
                    push_claude_plugin_record(
                        Some(key.as_str()),
                        &map[key],
                        &mut results,
                        &mut errors,
                    );
                }
            }
        }
        _ => {
            return Err("root value must be a JSON object or array".to_string());
        }
    }
    Ok((results, errors))
}

fn push_claude_plugin_record(
    key_hint: Option<&str>,
    val: &serde_json::Value,
    out: &mut Vec<(Option<String>, String)>,
    errors: &mut Vec<String>,
) {
    match val {
        serde_json::Value::Array(items) => {
            for item in items {
                push_claude_plugin_record(key_hint, item, out, errors);
            }
        }
        serde_json::Value::Object(obj) => {
            let ctx = key_hint
                .map(|k| format!("Claude plugin '{k}'"))
                .unwrap_or_else(|| "Claude plugin record".to_string());
            match parse_json_enablement_object(obj, &ctx) {
                Ok(true) => return,
                Ok(false) => {}
                Err(msg) => {
                    errors.push(msg);
                    return;
                }
            }
            let raw_path_field = obj
                .get("installPath")
                .or_else(|| obj.get("install_path"))
                .or_else(|| obj.get("path"));
            let path = raw_path_field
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
            } else {
                errors.push(format!("{ctx} is missing a valid string 'installPath'"));
            }
        }
        _ => {
            let ctx = key_hint
                .map(|k| format!("Claude plugin '{k}'"))
                .unwrap_or_else(|| "Claude plugin record".to_string());
            errors.push(format!("{ctx} must be a JSON object or array"));
        }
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
                    root_path: None,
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
        let cold_elapsed = cold_start.elapsed();

        // Measure deterministic O(N) non-waking FS access count and warm latency
        // across 5 consecutive warm evaluations (`CODEX-W8-W2-18`, Plan §3 / §4.3).
        let access_log = skill_identity::FsAccessLogGuard::start();
        let mut min_warm = std::time::Duration::MAX;
        let mut warm = cold.clone();
        for iter in 0..25 {
            let warm_start = std::time::Instant::now();
            let report =
                evaluate_surface(&store, "gemini_cli", &EffectiveLoadOptions::default()).unwrap();
            let elapsed = warm_start.elapsed();
            if elapsed < min_warm {
                min_warm = elapsed;
            }
            if iter == 0 {
                // Single-root exact-match warm pass performs only the root
                // preflight — zero per-skill ancestor walks or `CreateFileW`
                // pair scans!
                let warm_accesses = access_log.snapshot();
                assert!(
                    warm_accesses.len() <= 32,
                    "warm 150-skill pass should not re-walk per-skill ancestors or open physical IDs; got {} recorded accesses (elapsed={:.3}ms, sample={:?})",
                    warm_accesses.len(),
                    elapsed.as_secs_f64() * 1000.0,
                    &warm_accesses[..warm_accesses.len().min(20)]
                );
            }
            warm = report;
        }
        drop(access_log);

        eprintln!(
            "[r1_codex18_150_skills] cold={:.3}ms min_warm={:.3}ms entries={}",
            cold_elapsed.as_secs_f64() * 1000.0,
            min_warm.as_secs_f64() * 1000.0,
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
        assert!(
            min_warm < std::time::Duration::from_millis(10),
            "warm 150-skill evaluation took {:.3}ms (expected <10ms; cold={:.3}ms)",
            min_warm.as_secs_f64() * 1000.0,
            cold_elapsed.as_secs_f64() * 1000.0,
        );

        // Live edit invalidation: editing one SKILL.md must immediately update
        // the next warm evaluation's token budget and description length.
        let edited_dir = gemini_dir.join("skill-042");
        write_skill(
            &edited_dir,
            "skill-042",
            "A significantly longer updated description to prove live frontmatter cache invalidation works immediately on the very next warm evaluation without stale hits",
            "",
        );
        let after_edit =
            evaluate_surface(&store, "gemini_cli", &EffectiveLoadOptions::default()).unwrap();
        let e42_before = warm
            .entries
            .iter()
            .find(|e| e.slug == "skill-042")
            .unwrap();
        let e42_after = after_edit
            .entries
            .iter()
            .find(|e| e.slug == "skill-042")
            .unwrap();
        assert!(
            e42_after.description_len > e42_before.description_len,
            "edited SKILL.md must invalidate stat cache immediately"
        );
        assert!(after_edit.budget.total_tokens > warm.budget.total_tokens);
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

        // C. Scanned unmanaged broken link -> scan via `scan_deployment_target_internal`
        //    so `StoredBrokenLinkIdentity` is persisted; `RemoveBrokenLink` must carry
        //    a usable `entry_id` accepted by `remove_broken_link_entry_internal`.
        let gone_scanned = scratch.path().join("gone-scanned");
        write_skill(&gone_scanned, "unmanaged-scanned", "Gone", "");
        let scanned_link = claude_dir.join("unmanaged-scanned");
        create_dir_link(&gone_scanned, &scanned_link);
        fs::remove_dir_all(&gone_scanned).unwrap();
        crate::commands::scan::inbox::scan_deployment_target_internal(&store, &claude_tid)
            .unwrap();
        let scanned_te_id = store
            .list_target_entries(Some(&claude_tid))
            .unwrap()
            .into_iter()
            .find(|e| e.relative_path == "unmanaged-scanned")
            .expect("scanned unmanaged broken link row")
            .id;

        // D. Unscanned unmanaged broken link (and a raw manual row without
        //    `StoredBrokenLinkIdentity` or `link_target`) -> MUST emit `ScanTarget`,
        //    ZERO `RemoveBrokenLink` (`CODEX-W8-W2-15`).
        let gone_unscanned = scratch.path().join("gone-unscanned");
        write_skill(&gone_unscanned, "unmanaged-unscanned", "Gone", "");
        let unscanned_link = claude_dir.join("unmanaged-unscanned");
        create_dir_link(&gone_unscanned, &unscanned_link);
        fs::remove_dir_all(&gone_unscanned).unwrap();
        insert_target_entry(
            &store,
            "te-broken-raw-no-identity",
            &claude_tid,
            "unmanaged-unscanned",
            &unscanned_link,
            OwnershipClass::BrokenLink,
        );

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

        // Scanned unmanaged broken link emits RemoveBrokenLink with usable entry_id,
        // and passing that exact entry_id directly into dry-run & live cleanup succeeds!
        let scanned = report
            .entries
            .iter()
            .find(|e| e.slug == "unmanaged-scanned")
            .expect("unmanaged-scanned");
        let advertised_entry_id = scanned
            .remediations
            .iter()
            .find_map(|h| match h {
                EffectiveLoadActionHint::RemoveBrokenLink { entry_id, .. } => {
                    Some(entry_id.clone())
                }
                _ => None,
            })
            .expect("scanned unmanaged broken link must emit RemoveBrokenLink");
        assert_eq!(advertised_entry_id, scanned_te_id);

        // Unscanned / raw-row-without-identity unmanaged broken link emits ScanTarget (zero RemoveBrokenLink).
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

        // Exercise the advertised RemoveBrokenLink entry_id directly through
        // dry-run and live cleanup (`CODEX-W8-W2-15`).
        let dry = crate::commands::scan::inbox::remove_broken_link_entry_internal(
            &store,
            &advertised_entry_id,
            true,
        )
        .expect("advertised RemoveBrokenLink entry_id must succeed in dry-run");
        assert!(dry.ok && dry.dry_run);
        let live = crate::commands::scan::inbox::remove_broken_link_entry_internal(
            &store,
            &advertised_entry_id,
            false,
        )
        .expect("advertised RemoveBrokenLink entry_id must succeed live");
        assert!(live.ok && live.removed_from_disk && live.db_entry_removed);
        assert!(fs::symlink_metadata(&scanned_link).is_err());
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
                    root_path: None,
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
                    root_path: None,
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

    #[test]
    fn w2_r2_item_e_preview_tiered_exact_first_slot_removal() {
        let scratch = Scratch::new();
        clear_frontmatter_cache();
        let home = scratch.path().join("home");
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();

        let codex_dir = home.join(".codex").join("skills");
        let root_handoff = codex_dir.join("handoff");
        let nested_handoff = codex_dir.join("team").join("handoff");
        let unique_nested = codex_dir.join("cat").join("unique-nested");
        write_skill(&root_handoff, "root-handoff", "Root handoff", "");
        write_skill(&nested_handoff, "team-handoff", "Nested handoff", "");
        write_skill(&unique_nested, "unique-nested", "Unique nested skill", "");

        let tid = global_target_id("codex");
        insert_target(
            &store,
            &tid,
            TargetKind::GlobalAgent,
            "codex",
            None,
            None,
            &codex_dir,
            true,
        );

        let opts = EffectiveLoadOptions {
            project_id: None,
            include_vendor_tiers: false,
        };
        let base = evaluate_surface(&store, "codex", &opts).unwrap();
        assert_eq!(base.counts.active_visible, 3);

        // 1. Preview removing exact root slot `"handoff"` must keep `"team/handoff"`.
        let preview_rm_root = preview_surface_with_delta(
            &base,
            &EffectiveLoadSimulationInput {
                additions: Vec::new(),
                removals: vec![SimulatedSkillRemoval {
                    target_id: Some(tid.clone()),
                    root_path: None,
                    slug_or_skill_id: "handoff".to_string(),
                }],
            },
        )
        .unwrap();

        // 2. Preview removing exact nested slot `"team/handoff"` must keep `"handoff"`.
        let preview_rm_nested = preview_surface_with_delta(
            &base,
            &EffectiveLoadSimulationInput {
                additions: Vec::new(),
                removals: vec![SimulatedSkillRemoval {
                    target_id: Some(tid.clone()),
                    root_path: None,
                    slug_or_skill_id: "team/handoff".to_string(),
                }],
            },
        )
        .unwrap();

        // 3. Preview removing unique bare leaf `"unique-nested"` falls back to Tier 3.
        let preview_rm_unique = preview_surface_with_delta(
            &base,
            &EffectiveLoadSimulationInput {
                additions: Vec::new(),
                removals: vec![SimulatedSkillRemoval {
                    target_id: Some(tid.clone()),
                    root_path: None,
                    slug_or_skill_id: "unique-nested".to_string(),
                }],
            },
        )
        .unwrap();

        // Compare each preview against actual fresh disk evaluation after removing that exact slot.
        let root_backup = scratch.path().join("bak-root-handoff");
        fs::rename(&root_handoff, &root_backup).unwrap();
        let live_after_rm_root = evaluate_surface(&store, "codex", &opts).unwrap();
        assert_eq!(live_after_rm_root.counts.active_visible, 2);
        assert_eq!(
            preview_rm_root.after_tokens,
            live_after_rm_root.budget.total_tokens,
            "removing exact root 'handoff' must match disk evaluation with 'team/handoff' intact"
        );
        fs::rename(&root_backup, &root_handoff).unwrap();

        let nested_backup = scratch.path().join("bak-nested-handoff");
        fs::rename(&nested_handoff, &nested_backup).unwrap();
        let live_after_rm_nested = evaluate_surface(&store, "codex", &opts).unwrap();
        assert_eq!(live_after_rm_nested.counts.active_visible, 2);
        assert_eq!(
            preview_rm_nested.after_tokens,
            live_after_rm_nested.budget.total_tokens,
            "removing exact nested 'team/handoff' must match disk evaluation with 'handoff' intact"
        );
        fs::rename(&nested_backup, &nested_handoff).unwrap();

        fs::remove_dir_all(&unique_nested).unwrap();
        let live_after_rm_unique = evaluate_surface(&store, "codex", &opts).unwrap();
        assert_eq!(live_after_rm_unique.counts.active_visible, 2);
        assert_eq!(
            preview_rm_unique.after_tokens,
            live_after_rm_unique.budget.total_tokens,
            "unique bare leaf 'unique-nested' fallback must remove 'cat/unique-nested'"
        );
    }

    #[test]
    fn w2_r2_item_f_codex_toml_array_of_tables_scope_and_strict_bare_scalars() {
        let scratch = Scratch::new();
        clear_frontmatter_cache();
        let home = scratch.path().join("home");
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();

        let codex_dir = home.join(".codex");
        let plugin_skills = codex_dir
            .join("plugins")
            .join("cache")
            .join("local")
            .join("demo")
            .join("1.0.0")
            .join("skills")
            .join("demo-skill");
        write_skill(&plugin_skills, "demo-skill", "Codex plugin skill", "");

        // 1. Top-level `plugins."demo@local".enabled = true` followed by
        //    `[[profiles]]` with nested `plugins."demo@local".enabled = false`:
        //    root toggle MUST remain enabled with 0 incomplete roots.
        fs::write(
            codex_dir.join("config.toml"),
            r#"
plugins."demo@local".enabled = true
count = 42
ratio = 3.14
updated = 2026-12-19T08:30:00Z

[[profiles]]
name = "alt"
plugins."demo@local".enabled = false
"#,
        )
        .unwrap();

        let report = evaluate_surface(&store, "codex", &EffectiveLoadOptions::default()).unwrap();
        assert!(
            report.incomplete_roots.is_empty(),
            "valid TOML with [[profiles]] must have 0 incomplete roots: {:?}",
            report.incomplete_roots
        );
        assert_eq!(report.counts.active_visible, 1);
        assert!(report
            .entries
            .iter()
            .any(|e| e.frontmatter_name == "demo-skill" && e.is_vendor_tier));

        // 2. Invalid bare scalar (`foo = unquoted_ident`) -> fails closed with `config_parse_error`.
        fs::write(
            codex_dir.join("config.toml"),
            "plugins.\"demo@local\".enabled = true\nfoo = unquoted_ident\n",
        )
        .unwrap();
        let bad_scalar =
            evaluate_surface(&store, "codex", &EffectiveLoadOptions::default()).unwrap();
        assert_eq!(bad_scalar.counts.active_visible, 0);
        assert!(
            bad_scalar
                .incomplete_roots
                .iter()
                .any(|r| r.kind == "config_parse_error"),
            "invalid bare scalar must record config_parse_error: {:?}",
            bad_scalar.incomplete_roots
        );

        // 3. Invalid non-boolean bare scalar `enabled = yes` -> fails closed.
        fs::write(
            codex_dir.join("config.toml"),
            "plugins.\"demo@local\".enabled = yes\n",
        )
        .unwrap();
        let bad_yes = evaluate_surface(&store, "codex", &EffectiveLoadOptions::default()).unwrap();
        assert_eq!(bad_yes.counts.active_visible, 0);
        assert!(bad_yes
            .incomplete_roots
            .iter()
            .any(|r| r.kind == "config_parse_error"));

        // 4. Conflicting `[[plugins]]` array-of-tables -> fails closed.
        fs::write(
            codex_dir.join("config.toml"),
            "plugins.\"demo@local\".enabled = true\n[[plugins]]\nname = \"bad\"\n",
        )
        .unwrap();
        let bad_aot = evaluate_surface(&store, "codex", &EffectiveLoadOptions::default()).unwrap();
        assert_eq!(bad_aot.counts.active_visible, 0);
        assert!(bad_aot
            .incomplete_roots
            .iter()
            .any(|r| r.kind == "config_parse_error"));
    }

    #[test]
    fn w2_r2_item_g_fail_closed_invalid_enablement_and_invocation_metadata() {
        let scratch = Scratch::new();
        clear_frontmatter_cache();
        let home = scratch.path().join("home");
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();

        // 1. Antigravity plugin.json with non-boolean `"enabled": "false"` and `"disabled": "true"`.
        let agy_plugins = home.join(".gemini").join("config").join("plugins");
        write_skill(
            &agy_plugins.join("bad-enabled/skills/hidden-a"),
            "hidden-a",
            "Should be withheld",
            "",
        );
        fs::write(
            agy_plugins.join("bad-enabled/plugin.json"),
            r#"{"enabled":"false"}"#,
        )
        .unwrap();
        write_skill(
            &agy_plugins.join("bad-disabled/skills/hidden-b"),
            "hidden-b",
            "Should be withheld",
            "",
        );
        fs::write(
            agy_plugins.join("bad-disabled/plugin.json"),
            r#"{"disabled":"true"}"#,
        )
        .unwrap();

        let agy_report =
            evaluate_surface(&store, "antigravity_cli", &EffectiveLoadOptions::default()).unwrap();
        assert_eq!(
            agy_report.counts.active_visible, 0,
            "malformed plugin.json enablement must withhold skills"
        );
        assert!(
            agy_report
                .incomplete_roots
                .iter()
                .filter(|r| r.kind == "config_parse_error")
                .count()
                >= 2,
            "expected config_parse_error for both malformed manifests: {:?}",
            agy_report.incomplete_roots
        );

        // 2. Malformed Antigravity global config.json (`disabledPlugins` is not an array).
        write_skill(
            &agy_plugins.join("valid-pack/skills/good-agy"),
            "good-agy",
            "Would load if config.json were valid",
            "",
        );
        fs::write(
            home.join(".gemini").join("config").join("config.json"),
            r#"{"disabledPlugins":"not-an-array"}"#,
        )
        .unwrap();
        let agy_bad_cfg =
            evaluate_surface(&store, "antigravity_cli", &EffectiveLoadOptions::default()).unwrap();
        assert_eq!(agy_bad_cfg.counts.active_visible, 0);
        assert!(agy_bad_cfg
            .incomplete_roots
            .iter()
            .any(|r| r.kind == "config_parse_error"));

        // 3. Claude installed_plugins.json with non-boolean `enabled: "false"`.
        let claude_plug_install = scratch.path().join("claude-plug-install");
        write_skill(
            &claude_plug_install.join("skills/bad-claude-plug"),
            "bad-claude-plug",
            "Should be withheld",
            "",
        );
        let claude_plugins_dir = home.join(".claude").join("plugins");
        fs::create_dir_all(&claude_plugins_dir).unwrap();
        fs::write(
            claude_plugins_dir.join("installed_plugins.json"),
            serde_json::json!({
                "plugins": {
                    "bad-plug": {
                        "enabled": "false",
                        "installPath": claude_plug_install.to_string_lossy()
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let claude_report =
            evaluate_surface(&store, "claude_code", &EffectiveLoadOptions::default()).unwrap();
        assert_eq!(claude_report.counts.active_visible, 0);
        assert!(claude_report
            .incomplete_roots
            .iter()
            .any(|r| r.kind == "config_parse_error"));

        // 4. Non-boolean `disable-model-invocation: "true"` in SKILL.md AND
        //    non-boolean `allow_implicit_invocation: "false"` in Codex `agents/openai.yaml`.
        let codex_dir = home.join(".codex").join("skills");
        write_skill(
            &codex_dir.join("bad-dmi-skill"),
            "bad-dmi-skill",
            "Malformed DMI string",
            "disable-model-invocation: \"true\"\n",
        );
        let openai_yaml_skill = codex_dir.join("bad-openai-yaml");
        write_skill(
            &openai_yaml_skill,
            "bad-openai-yaml",
            "Valid SKILL.md with invalid openai.yaml",
            "",
        );
        fs::create_dir_all(openai_yaml_skill.join("agents")).unwrap();
        fs::write(
            openai_yaml_skill.join("agents").join("openai.yaml"),
            "policy:\n  allow_implicit_invocation: \"false\"\n",
        )
        .unwrap();

        let codex_report = evaluate_surface(
            &store,
            "codex",
            &EffectiveLoadOptions {
                project_id: None,
                include_vendor_tiers: false,
            },
        )
        .unwrap();
        assert_eq!(
            codex_report.counts.active_visible, 0,
            "both skills with non-boolean invocation metadata must be withheld"
        );
        assert_eq!(
            codex_report
                .incomplete_roots
                .iter()
                .filter(|r| r.kind == "invalid_invocation_metadata")
                .count(),
            2,
            "expected 2 invalid_invocation_metadata warnings: {:?}",
            codex_report.incomplete_roots
        );
    }

    #[test]
    fn signoff_delta_toml() {
        let scratch = Scratch::new();
        clear_frontmatter_cache();
        let home = scratch.path().join("home");
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();

        let codex_home = home.join(".codex");
        let plugin_dir = codex_home
            .join("plugins")
            .join("cache")
            .join("local")
            .join("demo")
            .join("1.0.0");
        write_skill(
            &plugin_dir.join("skills/demo-skill"),
            "demo-skill",
            "Codex plugin skill",
            "",
        );

        // 1. Valid: root plugin enabled + two `[[profiles]]` elements each with
        //    their own `[profiles.ui]` subtable and `name` + leap day `2024-02-29`.
        fs::write(
            codex_home.join("config.toml"),
            r#"[plugins."demo@local"]
enabled = true
leap = 2024-02-29

[[profiles]]
name = "p1"
[profiles.ui]
theme = "dark"

[[profiles]]
name = "p2"
[profiles.ui]
theme = "light"
"#,
        )
        .unwrap();
        let valid_report = evaluate_surface(&store, "codex", &EffectiveLoadOptions::default()).unwrap();
        assert_eq!(
            valid_report.counts.active_visible, 1,
            "repeated [profiles.ui] across distinct [[profiles]] elements must be valid: {:?}",
            valid_report.incomplete_roots
        );
        assert!(
            valid_report
                .incomplete_roots
                .iter()
                .all(|r| r.kind != "config_parse_error"),
            "valid TOML must produce zero config_parse_error warnings: {:?}",
            valid_report.incomplete_roots
        );

        // 2. Invalid: duplicate `name` inside a SINGLE `[[profiles]]` element.
        // 3. Invalid: impossible calendar date `2026-02-31` and non-leap `2025-02-29`.
        // 4. Invalid: RFC 3339 datetime missing mandatory `:SS` seconds (`2026-12-19T08:30Z`).
        let invalid_docs = [
            (
                "duplicate_key_in_array_element",
                r#"[plugins."demo@local"]
enabled = true

[[profiles]]
name = "a"
name = "b"
"#,
            ),
            (
                "invalid_calendar_feb_31",
                r#"[plugins."demo@local"]
enabled = true
stamp = 2026-02-31
"#,
            ),
            (
                "invalid_non_leap_feb_29",
                r#"[plugins."demo@local"]
enabled = true
stamp = 2025-02-29
"#,
            ),
            (
                "missing_seconds_datetime",
                r#"[plugins."demo@local"]
enabled = true
stamp = 2026-12-19T08:30Z
"#,
            ),
        ];

        for (case_name, doc) in invalid_docs {
            fs::write(codex_home.join("config.toml"), doc).unwrap();
            let rep = evaluate_surface(&store, "codex", &EffectiveLoadOptions::default()).unwrap();
            assert_eq!(
                rep.counts.active_visible, 0,
                "case '{case_name}' must fail closed and withhold plugin skills"
            );
            assert!(
                rep.incomplete_roots
                    .iter()
                    .any(|r| r.kind == "config_parse_error"),
                "case '{case_name}' must record config_parse_error: {:?}",
                rep.incomplete_roots
            );
        }
    }

    #[test]
    fn signoff_delta_frontmatter() {
        let scratch = Scratch::new();
        clear_frontmatter_cache();
        let home = scratch.path().join("home");
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();

        let codex_dir = home.join(".codex").join("skills");

        // 1. Broken YAML flow sequence on `disable-model-invocation`.
        let s1 = codex_dir.join("broken-dmi");
        fs::create_dir_all(&s1).unwrap();
        fs::write(
            s1.join("SKILL.md"),
            "---\nname: demo\ndisable-model-invocation: [\n---\n# body\n",
        )
        .unwrap();

        // 2. Unquoted colon in `description` + broken `disable-model-invocation: [`.
        let s2 = codex_dir.join("broken-dmi-with-colon");
        fs::create_dir_all(&s2).unwrap();
        fs::write(
            s2.join("SKILL.md"),
            "---\nname: demo2\ndescription: Foo: bar\ndisable-model-invocation: [\n---\n# body\n",
        )
        .unwrap();

        // 3. Unclosed frontmatter fence containing `disable-model-invocation`.
        let s3 = codex_dir.join("unclosed-dmi");
        fs::create_dir_all(&s3).unwrap();
        fs::write(
            s3.join("SKILL.md"),
            "---\nname: demo3\ndisable-model-invocation: true\n# body without closing fence\n",
        )
        .unwrap();

        // 4. Malformed `agents/openai.yaml` with `allow_implicit_invocation: [`.
        let s4 = codex_dir.join("broken-openai-yaml");
        write_skill(&s4, "broken-openai-yaml", "Valid SKILL.md", "");
        fs::create_dir_all(s4.join("agents")).unwrap();
        fs::write(
            s4.join("agents").join("openai.yaml"),
            "policy:\n  allow_implicit_invocation: [\n",
        )
        .unwrap();

        let report = evaluate_surface(
            &store,
            "codex",
            &EffectiveLoadOptions {
                project_id: None,
                include_vendor_tiers: false,
            },
        )
        .unwrap();
        assert_eq!(
            report.counts.active_visible, 0,
            "all 4 skills with malformed invocation metadata must be withheld"
        );
        assert_eq!(
            report
                .incomplete_roots
                .iter()
                .filter(|r| r.kind == "invalid_invocation_metadata")
                .count(),
            4,
            "expected 4 invalid_invocation_metadata warnings: {:?}",
            report.incomplete_roots
        );
    }

    #[test]
    fn signoff_delta_codex_agents_offline_symlink() {
        let scratch = Scratch::new();
        clear_frontmatter_cache();
        let home = scratch.path().join("home");
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();

        let offline_root = scratch.path().join("offline-codex-agents");
        fs::create_dir_all(&offline_root).unwrap();
        fs::write(
            offline_root.join("openai.yaml"),
            "policy:\n  allow_implicit_invocation: false\n",
        )
        .unwrap();

        let codex_dir = home.join(".codex").join("skills");
        let skill_dir = codex_dir.join("offline-agents-skill");
        write_skill(&skill_dir, "offline-agents-skill", "Has symlinked agents dir", "");

        let agents_link = skill_dir.join("agents");
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_dir(&offline_root, &agents_link).is_err() {
                junction::create(&offline_root, &agents_link).unwrap();
            }
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&offline_root, &agents_link).unwrap();
        }

        let _offline = skill_identity::OfflineRootGuard::new(vec![offline_root.clone()]);
        let access_log = skill_identity::FsAccessLogGuard::start();

        let report = evaluate_surface(
            &store,
            "codex",
            &EffectiveLoadOptions {
                project_id: None,
                include_vendor_tiers: false,
            },
        )
        .unwrap();
        assert_eq!(
            report.counts.active_visible, 0,
            "skill whose agents dir symlinks into offline root must be withheld"
        );
        assert!(
            report
                .incomplete_roots
                .iter()
                .any(|r| r.kind == "invalid_invocation_metadata"),
            "expected incomplete_roots entry for offline agents symlink: {:?}",
            report.incomplete_roots
        );

        let offline_str = offline_root.to_string_lossy().to_ascii_lowercase();
        let bad_accesses: Vec<String> = access_log
            .snapshot()
            .into_iter()
            .map(|p| p.to_string_lossy().to_string())
            .filter(|p| p.to_ascii_lowercase().starts_with(&offline_str))
            .collect();
        assert!(
            bad_accesses.is_empty(),
            "zero OS accesses may touch offline_root via <skill_dir>/agents symlink: {bad_accesses:?}"
        );
    }

    #[test]
    fn signoff_delta_guarded_hint() {
        let scratch = Scratch::new();
        clear_frontmatter_cache();
        let home = scratch.path().join("home");
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();

        let hermes_dir = home.join(".hermes").join("skills");
        fs::create_dir_all(&hermes_dir).unwrap();
        let tid = global_target_id("hermes");
        insert_target(
            &store,
            &tid,
            TargetKind::GlobalAgent,
            "hermes",
            None,
            None,
            &hermes_dir,
            true,
        );

        // Create two dangling symlinks/junctions inside `hermes_dir`.
        let missing_protected = scratch.path().join("missing-protected-target");
        let missing_free = scratch.path().join("missing-free-target");
        fs::create_dir_all(&missing_protected).unwrap();
        fs::create_dir_all(&missing_free).unwrap();

        let protected_link = hermes_dir.join("protected-link");
        let free_link = hermes_dir.join("free-link");
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_dir(&missing_protected, &protected_link).is_err() {
                junction::create(&missing_protected, &protected_link).unwrap();
            }
            if std::os::windows::fs::symlink_dir(&missing_free, &free_link).is_err() {
                junction::create(&missing_free, &free_link).unwrap();
            }
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&missing_protected, &protected_link).unwrap();
            std::os::unix::fs::symlink(&missing_free, &free_link).unwrap();
        }
        fs::remove_dir(&missing_protected).unwrap();
        fs::remove_dir(&missing_free).unwrap();

        // Scan while both are dangling so both have fresh StoredBrokenLinkIdentity rows.
        crate::commands::inbox::scan_deployment_target_internal(&store, &tid).unwrap();

        // Now mark `protected-link` inside `.bundled_manifest`.
        fs::write(hermes_dir.join(".bundled_manifest"), "protected-link:hash123\n").unwrap();

        let report = evaluate_surface(
            &store,
            "hermes",
            &EffectiveLoadOptions {
                project_id: None,
                include_vendor_tiers: false,
            },
        )
        .unwrap();

        let protected_entry = report
            .entries
            .iter()
            .find(|e| e.slug == "protected-link")
            .expect("protected-link broken entry present");
        assert!(
            !protected_entry
                .remediations
                .iter()
                .any(|a| matches!(a, EffectiveLoadActionHint::RemoveBrokenLink { .. })),
            "protected-link listed in .bundled_manifest must NOT advertise RemoveBrokenLink: {:?}",
            protected_entry.remediations
        );
        assert!(
            !protected_entry
                .remediations
                .iter()
                .any(|a| matches!(a, EffectiveLoadActionHint::ScanTarget { .. })),
            "freshly scanned protected-link must NOT advertise useless ScanTarget: {:?}",
            protected_entry.remediations
        );

        let free_entry = report
            .entries
            .iter()
            .find(|e| e.slug == "free-link")
            .expect("free-link broken entry present");
        let free_entry_id = free_entry
            .remediations
            .iter()
            .find_map(|a| match a {
                EffectiveLoadActionHint::RemoveBrokenLink { entry_id, .. } => {
                    Some(entry_id.clone())
                }
                _ => None,
            })
            .expect("unprotected free-link must advertise RemoveBrokenLink");

        // Dry-run cleanup using the exact advertised `entry_id` must succeed!
        let dry_run = crate::commands::inbox::remove_broken_link_entry_internal(
            &store,
            &free_entry_id,
            true,
        )
        .unwrap();
        assert!(dry_run.ok);
        assert!(dry_run.dry_run);
    }

    #[test]
    fn signoff_delta_project_snapshot_interleaving() {
        let scratch = Scratch::new();
        clear_frontmatter_cache();
        let db_path = scratch.path().join("skills.db");
        let store = SkillStore::new(&db_path).unwrap();

        let proj_dir_a = scratch.path().join("proj-a");
        let proj_dir_b = scratch.path().join("proj-b");
        fs::create_dir_all(&proj_dir_a).unwrap();
        fs::create_dir_all(&proj_dir_b).unwrap();

        let now = chrono::Utc::now().timestamp_millis();
        store
            .insert_project(&ProjectRecord {
                id: "proj-atomic".to_string(),
                name: "Atomic Project".to_string(),
                path: proj_dir_a.to_string_lossy().to_string(),
                workspace_type: "generic".to_string(),
                linked_agent_key: None,
                linked_agent_name: None,
                disabled_path: None,
                sort_order: 0,
                created_at: now,
                updated_at: now,
            })
            .unwrap();

        // Warm snapshot for `proj-atomic`.
        let snap1 = EvalStoreSnapshot::load(&store, Some("proj-atomic")).unwrap();
        assert_eq!(
            snap1.project_root(),
            Some(proj_dir_a.as_path()),
            "initial snapshot must read proj-a"
        );

        // Update the project path via a second SQLite connection (cross-connection write).
        let store2 = SkillStore::new(&db_path).unwrap();
        store2.delete_project("proj-atomic").unwrap();
        store2
            .insert_project(&ProjectRecord {
                id: "proj-atomic".to_string(),
                name: "Atomic Project Renamed".to_string(),
                path: proj_dir_b.to_string_lossy().to_string(),
                workspace_type: "generic".to_string(),
                linked_agent_key: None,
                linked_agent_name: None,
                disabled_path: None,
                sort_order: 0,
                created_at: now,
                updated_at: now + 1,
            })
            .unwrap();

        let snap2 = EvalStoreSnapshot::load(&store, Some("proj-atomic")).unwrap();
        assert_eq!(
            snap2.project_root(),
            Some(proj_dir_b.as_path()),
            "cross-connection project update must invalidate snapshot immediately"
        );

        // Delete the project via the second SQLite connection: next load MUST return NotFound!
        store2.delete_project("proj-atomic").unwrap();
        let deleted_err = match EvalStoreSnapshot::load(&store, Some("proj-atomic")) {
            Ok(_) => panic!("deleted project must never be returned from stale cache"),
            Err(err) => err,
        };
        assert!(
            deleted_err.to_string().contains("Project not found"),
            "deleted project must never be returned from stale cache: {deleted_err}"
        );
    }

    #[test]
    fn signoff_delta_lowercase_skill_md_and_pool_parity() {
        let scratch = Scratch::new();
        clear_frontmatter_cache();
        let home = scratch.path().join("home");
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();

        // 1. Serial path (< 32 plain dirs): lowercase `skill.md` discovered.
        let serial_root = home.join(".gemini").join("skills");
        for idx in 0..4usize {
            let dir = serial_root.join(format!("lower-serial-{idx:02}"));
            fs::create_dir_all(&dir).unwrap();
            fs::write(
                dir.join("skill.md"),
                format!("---\nname: lower-serial-{idx:02}\ndescription: lowercase marker\n---\n# body\n"),
            )
            .unwrap();
        }
        let serial_report =
            evaluate_surface(&store, "gemini_cli", &EffectiveLoadOptions::default()).unwrap();
        assert_eq!(
            serial_report.counts.active_visible, 4,
            "serial scan must discover lowercase skill.md on all platforms"
        );

        // 2. Parallel pool path (>= 36 plain dirs): mix of uppercase SKILL.md
        //    and lowercase skill.md discovered identically.
        for idx in 4..38usize {
            let dir = serial_root.join(format!("lower-parallel-{idx:02}"));
            fs::create_dir_all(&dir).unwrap();
            let marker = if idx % 2 == 0 { "skill.md" } else { "SKILL.md" };
            fs::write(
                dir.join(marker),
                format!("---\nname: lower-parallel-{idx:02}\ndescription: marker {marker}\n---\n# body\n"),
            )
            .unwrap();
        }
        let parallel_report =
            evaluate_surface(&store, "gemini_cli", &EffectiveLoadOptions::default()).unwrap();
        assert_eq!(
            parallel_report.counts.active_visible, 38,
            "parallel stat pool must discover both SKILL.md and lowercase skill.md"
        );

        // 3. Direct unwind proof for `WorkerBatchGuard` (`AGY-PR2-3`): a worker
        //    panicking mid-chunk must still flush earlier results, account for
        //    all claimed items, and signal `done_rx` so caller never deadlocks.
        let (done_tx, done_rx) = std::sync::mpsc::sync_channel(1);
        let work = std::sync::Arc::new(StatBatchWork {
            #[cfg(windows)]
            wide_dir_prefix: Vec::new(),
            items: vec![
                (0, serial_root.join("a")),
                (1, serial_root.join("b")),
                (2, serial_root.join("c")),
                (3, serial_root.join("d")),
            ],
            root_label: "test-pool".to_string(),
            wsl_probe_pass: None,
            cursor: std::sync::atomic::AtomicUsize::new(0),
            results: Mutex::new(Vec::new()),
            completed: std::sync::atomic::AtomicUsize::new(0),
            done: done_tx,
        });

        let work_for_panic = std::sync::Arc::clone(&work);
        let panic_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let mut guard = WorkerBatchGuard::new(&work_for_panic);
            guard.record_claim(2);
            guard.push_result(0, SkillMdProbe::NotFound);
            guard.push_result(1, SkillMdProbe::NotFound);
            guard.record_claim(2);
            panic!("simulated worker panic after claiming second chunk");
        }));
        assert!(panic_res.is_err());
        assert_eq!(
            work.completed.load(std::sync::atomic::Ordering::Acquire),
            4,
            "WorkerBatchGuard drop must account for every claimed item on unwind"
        );
        assert!(
            done_rx.try_recv().is_ok(),
            "WorkerBatchGuard drop must signal done_rx when total is reached"
        );
        assert_eq!(
            work.results.lock().unwrap().len(),
            2,
            "earlier completed chunk results must be flushed before unwind completes"
        );
    }

    #[test]
    fn final_gj_invocation_declarations_vs_prose_and_comments() {
        let scratch = Scratch::new();
        clear_frontmatter_cache();
        let home = scratch.path().join("home");
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();

        let gemini_dir = home.join(".gemini").join("skills");

        // Negative controls: none of these 4 declare an invocation mapping key,
        // so all 4 MUST load visibly with 0 `incomplete_roots` warnings.
        let negative_cases = [
            (
                "guide-hr-plain",
                "---\n\n# Guide\nPlain guide without keywords.\n",
            ),
            (
                "guide-hr-mentions-dmi",
                "---\n\n# Guide\nPlain guide discussing disable-model-invocation and disable-model-invocation: true in body prose.\n",
            ),
            (
                "closed-colon-plain-comment",
                "---\nname: skill-a # plain comment\ndescription: Foo: bar\n---\n# body\n",
            ),
            (
                "closed-colon-dmi-comment-and-value",
                "---\nname: skill-b # mentions disable-model-invocation\ndescription: Explains disable-model-invocation: usage\n---\n# body\n",
            ),
        ];

        for (slug, content) in negative_cases {
            let dir = gemini_dir.join(slug);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("SKILL.md"), content).unwrap();
        }

        let neg_report = evaluate_surface(
            &store,
            "gemini_cli",
            &EffectiveLoadOptions {
                project_id: None,
                include_vendor_tiers: false,
            },
        )
        .unwrap();
        assert_eq!(
            neg_report.counts.active_visible, 4,
            "all 4 negative-control prose/comment skills must load visibly: {:?}",
            neg_report.incomplete_roots
        );
        assert!(
            neg_report.incomplete_roots.is_empty(),
            "negative-control prose/comment skills must produce 0 incomplete_roots warnings: {:?}",
            neg_report.incomplete_roots
        );

        // Positive controls: all 4 declare an invalid or unclosed invocation
        // mapping key and MUST be withheld with `invalid_invocation_metadata`.
        let codex_dir = home.join(".codex").join("skills");
        let positive_cases = [
            (
                "bad-1-unfinished-seq",
                "---\nname: bad-1\ndisable-model-invocation: [\n---\n# body\n",
            ),
            (
                "bad-2-colon-plus-unfinished-seq",
                "---\nname: bad-2\ndescription: Foo: bar\ndisable-model-invocation: [\n---\n# body\n",
            ),
            (
                "bad-3-unclosed-frontmatter",
                "---\nname: bad-3\ndisable-model-invocation: true\n",
            ),
            (
                "bad-4-string-bool",
                "---\nname: bad-4\ndisable-model-invocation: \"false\"\n---\n# body\n",
            ),
        ];

        for (slug, content) in positive_cases {
            let dir = codex_dir.join(slug);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("SKILL.md"), content).unwrap();
        }

        let pos_report = evaluate_surface(
            &store,
            "codex",
            &EffectiveLoadOptions {
                project_id: None,
                include_vendor_tiers: false,
            },
        )
        .unwrap();
        assert_eq!(
            pos_report.counts.active_visible, 0,
            "all 4 positive-control invalid invocation declarations must be withheld"
        );
        assert_eq!(
            pos_report
                .incomplete_roots
                .iter()
                .filter(|r| r.kind == "invalid_invocation_metadata")
                .count(),
            4,
            "expected 4 invalid_invocation_metadata warnings for positive controls: {:?}",
            pos_report.incomplete_roots
        );
    }

    #[test]
    fn final_gj_p2_unclosed_layouts_and_multiline_quoted_description() {
        let scratch = Scratch::new();
        clear_frontmatter_cache();
        let home = scratch.path().join("home");
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();

        // G1: All 3 unclosed YAML mapping layouts (both valid YAML hitting
        // `serde_yaml::from_str` AND malformed YAML hitting the stateful fallback
        // scanner) plus `policy` sub-mapping and plain-scalar apostrophe control
        // MUST be withheld with `invalid_invocation_metadata`.
        let codex_dir = home.join(".codex").join("skills");
        let unclosed_cases = [
            (
                "g1-leading-blank-valid",
                "---\n\nname: s1\ndisable-model-invocation: true\n",
            ),
            (
                "g1-leading-blank-malformed",
                "---\n\nname: s1-bad\nbroken: a: b\ndisable-model-invocation: true\n",
            ),
            (
                "g1-indentless-seq-valid",
                "---\nallowed-tools:\n- Read\ndisable-model-invocation: true\n",
            ),
            (
                "g1-indentless-seq-malformed",
                "---\nallowed-tools:\n- Read\nbroken: a: b\ndisable-model-invocation: true\n",
            ),
            (
                "g1-root-flow-valid",
                "---\n{ name: s3, disable-model-invocation: true }\n",
            ),
            (
                "g1-root-flow-malformed",
                "---\n{ name: s3-bad, broken: a: b, disable-model-invocation: true }\n",
            ),
            (
                "g1-policy-valid",
                "---\nname: s4\npolicy:\n  allow_implicit_invocation: false\n",
            ),
            (
                "g1-policy-malformed",
                "---\nname: s4-bad\nbroken: a: b\npolicy:\n  allow_implicit_invocation: [\n",
            ),
            (
                "g1-plain-apostrophe-before-bad-dmi",
                "---\nname: s5\ndescription: Don't drop this: colon\ndisable-model-invocation: [\n---\n# body\n",
            ),
        ];

        for (slug, content) in unclosed_cases {
            let dir = codex_dir.join(slug);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("SKILL.md"), content).unwrap();
        }

        let g1_report = evaluate_surface(
            &store,
            "codex",
            &EffectiveLoadOptions {
                project_id: None,
                include_vendor_tiers: false,
            },
        )
        .unwrap();
        assert_eq!(
            g1_report.counts.active_visible, 0,
            "all 9 G1 unclosed/malformed invocation declarations must be withheld: {:?}",
            g1_report.incomplete_roots
        );
        assert_eq!(
            g1_report
                .incomplete_roots
                .iter()
                .filter(|r| r.kind == "invalid_invocation_metadata")
                .count(),
            unclosed_cases.len(),
            "expected {} invalid_invocation_metadata warnings for G1 cases: {:?}",
            unclosed_cases.len(),
            g1_report.incomplete_roots
        );

        // G2: Closed frontmatter with multiline double-quoted and single-quoted
        // descriptions containing `disable-model-invocation: true` on line 2 at
        // column 0, plus an unrelated malformed field (`other: one: two`) forcing
        // the fallback scanner, MUST load visibly with 0 warnings.
        let gemini_dir = home.join(".gemini").join("skills");
        let g2_cases = [
            (
                "guide-dq",
                "---\nname: guide-dq\ndescription: \"line 1\ndisable-model-invocation: true\nline 3\"\nother: one: two\n---\n# Guide\n",
            ),
            (
                "guide-sq",
                "---\nname: guide-sq\ndescription: 'line 1\ndisable-model-invocation: true\nline 3'\nother: one: two\n---\n# Guide\n",
            ),
        ];

        for (slug, content) in g2_cases {
            let dir = gemini_dir.join(slug);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("SKILL.md"), content).unwrap();
        }

        let g2_report = evaluate_surface(
            &store,
            "gemini_cli",
            &EffectiveLoadOptions {
                project_id: None,
                include_vendor_tiers: false,
            },
        )
        .unwrap();
        assert_eq!(
            g2_report.counts.active_visible, 2,
            "both G2 multiline quoted description guides must load visibly: {:?}",
            g2_report.incomplete_roots
        );
        assert!(
            g2_report.incomplete_roots.is_empty(),
            "G2 multiline quoted description guides must produce 0 incomplete_roots warnings: {:?}",
            g2_report.incomplete_roots
        );
    }

    #[test]
    fn final_gj_p3_indented_policy_flow_and_anchored_multiline_scalars() {
        let scratch = Scratch::new();
        clear_frontmatter_cache();
        let home = scratch.path().join("home");
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();

        // Direct validator assertions covering G1 pending indented flow collections
        // and G2 YAML node properties (&anchor / !tag) in block, next-line, and
        // flow positions.
        assert!(validate_skill_md_invocation_frontmatter(
            "---\nname: guide\npolicy:\n  {allow_implicit_invocation: true,\n   audience: everyone}\n",
        )
        .is_err());
        assert!(validate_skill_md_invocation_frontmatter(
            "---\nname: guide\npolicy:\n  {allow_implicit_invocation: true,\n   audience: everyone}\nother: one: two\n",
        )
        .is_err());
        assert!(validate_skill_md_invocation_frontmatter(
            "---\nname: guide\npolicy: &pol\n  {allow_implicit_invocation: true, audience: everyone}\nother: one: two\n",
        )
        .is_err());
        assert!(validate_skill_md_invocation_frontmatter(
            "---\nname: guide\npolicy:\n  &pol {allow_implicit_invocation: true}\nother: one: two\n",
        )
        .is_err());
        assert!(validate_skill_md_invocation_frontmatter(
            "---\n{ name: guide, policy: &p { allow_implicit_invocation: false } }\nother: one: two\n",
        )
        .is_err());
        assert!(validate_skill_md_invocation_frontmatter(
            "---\nname: g\npolicy:\n  {allow_implicit_invocation: \"nope\"}\nother: one: two\n---\n# Guide\n",
        )
        .is_err());

        assert!(validate_skill_md_invocation_frontmatter(
            "---\nname: g\ndescription:\n  \"Line one\ndisable-model-invocation: true\nlast line\"\nother: one: two\n---\n# Guide\n",
        )
        .is_ok());
        assert!(validate_skill_md_invocation_frontmatter(
            "---\nname: g\ndescription:\n  |\n  disable-model-invocation: true\nother: one: two\n---\n# Guide\n",
        )
        .is_ok());
        assert!(validate_skill_md_invocation_frontmatter(
            "---\nname: g\ndescription:\n  {allow_implicit_invocation: false}\nother: one: two\n---\n# Guide\n",
        )
        .is_ok());

        // G1 evaluator checks: all indented `policy:` flow mappings (unclosed
        // valid, unclosed malformed, anchored `policy: &pol`, anchored flow,
        // and closed malformed) MUST be withheld with `invalid_invocation_metadata`.
        let codex_dir = home.join(".codex").join("skills");
        let g1_cases = [
            (
                "g1-p3-unclosed-indented-policy-flow-valid",
                "---\nname: guide\npolicy:\n  {allow_implicit_invocation: true,\n   audience: everyone}\n",
            ),
            (
                "g1-p3-unclosed-indented-policy-flow-malformed",
                "---\nname: guide\npolicy:\n  {allow_implicit_invocation: true,\n   audience: everyone}\nother: one: two\n",
            ),
            (
                "g1-p3-unclosed-anchored-policy-indented-flow",
                "---\nname: guide\npolicy: &pol\n  {allow_implicit_invocation: true, audience: everyone}\nother: one: two\n",
            ),
            (
                "g1-p3-closed-malformed-indented-policy-flow",
                "---\nname: g\npolicy:\n  {allow_implicit_invocation: \"nope\"}\nother: one: two\n---\n# Guide\n",
            ),
            (
                "g1-p3-root-flow-anchored-policy",
                "---\n{ name: guide, policy: &p { allow_implicit_invocation: false } }\nother: one: two\n",
            ),
        ];

        for (slug, content) in g1_cases {
            let dir = codex_dir.join(slug);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("SKILL.md"), content).unwrap();
        }

        let g1_report = evaluate_surface(
            &store,
            "codex",
            &EffectiveLoadOptions {
                project_id: None,
                include_vendor_tiers: false,
            },
        )
        .unwrap();
        assert_eq!(
            g1_report.counts.active_visible, 0,
            "all G1 indented policy flow cases must be withheld: {:?}",
            g1_report.incomplete_roots
        );
        assert_eq!(
            g1_report
                .incomplete_roots
                .iter()
                .filter(|r| r.kind == "invalid_invocation_metadata")
                .count(),
            g1_cases.len(),
            "expected {} invalid_invocation_metadata warnings for G1 cases: {:?}",
            g1_cases.len(),
            g1_report.incomplete_roots
        );

        // G2 evaluator checks: anchored/tagged multiline descriptions (double-quoted,
        // single-quoted, tag+anchor in both orders, anchored block scalar,
        // next-line indented anchored scalar, and anchored scalar inside flow
        // mapping) MUST all load visibly with 0 `incomplete_roots` warnings.
        let gemini_dir = home.join(".gemini").join("skills");
        let g2_cases = [
            (
                "g2-p3-anchored-double",
                "---\nname: guide-double\ndescription: &summary \"Line one\ndisable-model-invocation: true\nlast line\"\nother: one: two\n---\n# Guide\n",
            ),
            (
                "g2-p3-anchored-single",
                "---\nname: guide-single\ndescription: &summary 'Line one\ndisable-model-invocation: true\nlast line'\nother: one: two\n---\n# Guide\n",
            ),
            (
                "g2-p3-tag-then-anchor",
                "---\nname: guide-tag-anchor\ndescription: !!str &summary \"Line one\ndisable-model-invocation: true\nlast line\"\nother: one: two\n---\n# Guide\n",
            ),
            (
                "g2-p3-anchor-then-tag",
                "---\nname: guide-anchor-tag\ndescription: &summary !!str \"Line one\ndisable-model-invocation: true\nlast line\"\nother: one: two\n---\n# Guide\n",
            ),
            (
                "g2-p3-anchored-block-scalar",
                "---\nname: guide-block\ndescription: &summary |\n  disable-model-invocation: true\nother: one: two\n---\n# Guide\n",
            ),
            (
                "g2-p3-next-line-indented-anchored",
                "---\nname: guide-indented\ndescription:\n  &summary \"Line one\ndisable-model-invocation: true\nlast line\"\nother: one: two\n---\n# Guide\n",
            ),
            (
                "g2-p3-flow-anchored-scalar",
                "---\n{ name: g, description: &s \"Line one\ndisable-model-invocation: true\nlast line\" }\nother: one: two\n---\n# Guide\n",
            ),
        ];

        for (slug, content) in g2_cases {
            let dir = gemini_dir.join(slug);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("SKILL.md"), content).unwrap();
        }

        let g2_report = evaluate_surface(
            &store,
            "gemini_cli",
            &EffectiveLoadOptions {
                project_id: None,
                include_vendor_tiers: false,
            },
        )
        .unwrap();
        assert_eq!(
            g2_report.counts.active_visible,
            g2_cases.len(),
            "all {} G2 anchored/tagged multiline description guides must load visibly: {:?}",
            g2_cases.len(),
            g2_report.incomplete_roots
        );
        assert!(
            g2_report.incomplete_roots.is_empty(),
            "G2 anchored/tagged multiline description guides must produce 0 incomplete_roots warnings: {:?}",
            g2_report.incomplete_roots
        );
    }

    #[test]
    fn final_gj_p4_policy_sequence_vs_direct_mapping_scope() {
        let scratch = Scratch::new();
        clear_frontmatter_cache();
        let home = scratch.path().join("home");
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();

        // 1. Direct serde_yaml parity matrix across parseable policy layouts:
        //    every layout must agree between `serde_yaml`'s immediate-key
        //    membership and `validate_skill_md_invocation_frontmatter` under
        //    both parseable and `other: one: two`-malformed YAML, for both
        //    unclosed and closed frontmatter fences.
        let parity_cases = [
            // Negative controls: sequence items or nested subkeys under `policy`.
            (
                "inline-seq-item",
                "name: example\npolicy:\n  - {allow_implicit_invocation: true}\n",
                false,
            ),
            (
                "continued-flow-seq-item",
                "name: example\npolicy:\n  -\n    {allow_implicit_invocation: true}\n",
                false,
            ),
            (
                "continued-block-seq-item",
                "name: example\npolicy:\n  -\n    allow_implicit_invocation: true\n",
                false,
            ),
            (
                "indentless-col0-continued-seq-item",
                "name: example\npolicy:\n-\n  {allow_implicit_invocation: true}\n",
                false,
            ),
            (
                "flow-seq-under-policy",
                "name: example\npolicy:\n  [{allow_implicit_invocation: true}]\n",
                false,
            ),
            (
                "nested-subkey-seq",
                "name: example\npolicy:\n  rules:\n    -\n      {allow_implicit_invocation: true}\n",
                false,
            ),
            (
                "nested-subkey-indentless-seq",
                "name: example\npolicy:\n  rules:\n  -\n    {allow_implicit_invocation: true}\n",
                false,
            ),
            // Positive controls: direct `policy` mapping or later sibling key.
            (
                "direct-indented-flow-map",
                "name: g\npolicy:\n  {allow_implicit_invocation: true}\n",
                true,
            ),
            (
                "direct-anchored-tagged-flow-map",
                "name: g\npolicy: &p\n  !!map\n  {allow_implicit_invocation: true}\n",
                true,
            ),
            (
                "direct-block-map",
                "name: g\npolicy:\n  allow_implicit_invocation: true\n",
                true,
            ),
            (
                "nested-subkey-indentless-seq-then-direct-key",
                "name: g\npolicy:\n  rules:\n  -\n    {allow_implicit_invocation: true}\n  allow_implicit_invocation: true\n",
                true,
            ),
        ];

        for (label, body, expected_declares) in parity_cases {
            let parsed = serde_yaml::from_str::<serde_yaml::Value>(body)
                .unwrap_or_else(|err| panic!("{label}: expected parseable YAML, got {err}"));
            let actual_serde = parsed
                .as_mapping()
                .is_some_and(yaml_mapping_declares_invocation_key);
            assert_eq!(
                actual_serde, expected_declares,
                "{label}: serde_yaml immediate-key membership mismatch"
            );

            let malformed_body = format!("{body}other: one: two\n");
            assert!(
                serde_yaml::from_str::<serde_yaml::Value>(&malformed_body).is_err(),
                "{label}: malformed variant must force fallback scanner"
            );

            let unclosed_valid = format!("---\n{body}");
            let unclosed_malformed = format!("---\n{malformed_body}");
            let closed_valid = format!("---\n{body}---\n# Guide\n");
            let closed_malformed = format!("---\n{malformed_body}---\n# Guide\n");

            assert_eq!(
                validate_skill_md_invocation_frontmatter(&unclosed_valid).is_err(),
                expected_declares,
                "{label}: parseable unclosed fence mismatch"
            );
            assert_eq!(
                validate_skill_md_invocation_frontmatter(&unclosed_malformed).is_err(),
                expected_declares,
                "{label}: malformed unclosed fence mismatch"
            );
            assert!(
                validate_skill_md_invocation_frontmatter(&closed_valid).is_ok(),
                "{label}: parseable closed fence must pass validation"
            );
            assert_eq!(
                validate_skill_md_invocation_frontmatter(&closed_malformed).is_err(),
                expected_declares,
                "{label}: malformed closed fence mismatch"
            );
        }

        // 2. Malformed-only positive controls: consecutive property-only anchor
        //    continuation under `policy:` (#8) and indentless col-0 sequence
        //    under `policy:` followed by a root directive (#10).
        let direct_double_anchor_unclosed =
            "---\nname: g\npolicy: &p\n  &p2\n  {allow_implicit_invocation: true}\nother: one: two\n";
        assert!(
            validate_skill_md_invocation_frontmatter(direct_double_anchor_unclosed).is_err(),
            "double-anchored indented policy flow mapping (unclosed) must fail closed"
        );
        let direct_double_anchor_closed = format!("{direct_double_anchor_unclosed}---\n# Guide\n");
        assert!(
            validate_skill_md_invocation_frontmatter(&direct_double_anchor_closed).is_err(),
            "double-anchored indented policy flow mapping (closed malformed) must fail closed"
        );

        let indentless_policy_seq_then_root_bad_dmi =
            "---\nname: g\npolicy:\n- {allow_implicit_invocation: true}\ndisable-model-invocation: [\n---\n# Guide\n";
        assert!(
            validate_skill_md_invocation_frontmatter(indentless_policy_seq_then_root_bad_dmi)
                .is_err(),
            "indentless col-0 sequence under policy followed by malformed root directive must fail closed"
        );
        let indentless_policy_seq_then_root_unclosed =
            "---\nname: g\npolicy:\n- {allow_implicit_invocation: true}\ndisable-model-invocation: true\nother: one: two\n";
        assert!(
            validate_skill_md_invocation_frontmatter(indentless_policy_seq_then_root_unclosed)
                .is_err(),
            "indentless col-0 sequence under policy must not abort unclosed scan before root directive"
        );

        // 3. Codex Part 3 4-guide Gemini CLI evaluator check (inline vs continued
        //    sequence item, parseable vs malformed), followed by the remaining
        //    malformed negative controls.
        let gemini_dir = home.join(".gemini").join("skills");
        let codex_four_guides = [
            (
                "g1-p4-inline-parseable",
                "---\nname: inline-ok\npolicy:\n  - {allow_implicit_invocation: true}\n---\n# Guide\n",
            ),
            (
                "g1-p4-inline-malformed",
                "---\nname: inline-bad\npolicy:\n  - {allow_implicit_invocation: true}\nother: one: two\n---\n# Guide\n",
            ),
            (
                "g1-p4-continued-parseable",
                "---\nname: continued-ok\npolicy:\n  -\n    {allow_implicit_invocation: true}\n---\n# Guide\n",
            ),
            (
                "g1-p4-continued-malformed",
                "---\nname: continued-bad\npolicy:\n  -\n    {allow_implicit_invocation: true}\nother: one: two\n---\n# Guide\n",
            ),
        ];

        for (slug, content) in codex_four_guides {
            let dir = gemini_dir.join(slug);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("SKILL.md"), content).unwrap();
        }

        let four_guide_report = evaluate_surface(
            &store,
            "gemini_cli",
            &EffectiveLoadOptions {
                project_id: None,
                include_vendor_tiers: false,
            },
        )
        .unwrap();
        assert_eq!(
            four_guide_report.counts.active_visible, 4,
            "all 4 inline/continued sequence guides must remain visible: {:?}",
            four_guide_report.incomplete_roots
        );
        assert!(
            four_guide_report.incomplete_roots.is_empty(),
            "4-guide Gemini CLI matrix must produce 0 warnings: {:?}",
            four_guide_report.incomplete_roots
        );

        let extra_negative_guides = [
            (
                "g1-p4-continued-block-malformed",
                "---\nname: continued-block\npolicy:\n  -\n    allow_implicit_invocation: true\nother: one: two\n---\n# Guide\n",
            ),
            (
                "g1-p4-indentless-col0-malformed",
                "---\nname: indentless-col0\npolicy:\n-\n  {allow_implicit_invocation: true}\nother: one: two\n---\n# Guide\n",
            ),
            (
                "g1-p4-flow-seq-malformed",
                "---\nname: flow-seq\npolicy:\n  [{allow_implicit_invocation: true}]\nother: one: two\n---\n# Guide\n",
            ),
            (
                "g1-p4-nested-rules-seq-malformed",
                "---\nname: nested-rules-seq\npolicy:\n  rules:\n    -\n      {allow_implicit_invocation: true}\nother: one: two\n---\n# Guide\n",
            ),
        ];

        for (slug, content) in extra_negative_guides {
            let dir = gemini_dir.join(slug);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("SKILL.md"), content).unwrap();
        }

        let all_negative_report = evaluate_surface(
            &store,
            "gemini_cli",
            &EffectiveLoadOptions {
                project_id: None,
                include_vendor_tiers: false,
            },
        )
        .unwrap();
        let expected_visible = codex_four_guides.len() + extra_negative_guides.len();
        assert_eq!(
            all_negative_report.counts.active_visible, expected_visible,
            "all {expected_visible} negative-control policy sequence guides must stay visible: {:?}",
            all_negative_report.incomplete_roots
        );
        assert!(
            all_negative_report.incomplete_roots.is_empty(),
            "negative-control policy sequence guides must produce 0 warnings: {:?}",
            all_negative_report.incomplete_roots
        );

        // 4. Positive controls on Codex evaluator: direct `policy` mappings and
        //    indentless policy sequence followed by a broken root directive MUST
        //    all be withheld with `invalid_invocation_metadata`.
        let codex_dir = home.join(".codex").join("skills");
        let positive_cases = [
            (
                "g1-p4-direct-indented-flow",
                "---\nname: g\npolicy:\n  {allow_implicit_invocation: true}\nother: one: two\n",
            ),
            (
                "g1-p4-direct-double-anchor-flow",
                direct_double_anchor_unclosed,
            ),
            (
                "g1-p4-direct-block-map",
                "---\nname: g\npolicy:\n  allow_implicit_invocation: true\nother: one: two\n",
            ),
            (
                "g1-p4-indentless-seq-then-root-bad-dmi",
                indentless_policy_seq_then_root_bad_dmi,
            ),
        ];

        for (slug, content) in positive_cases {
            let dir = codex_dir.join(slug);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("SKILL.md"), content).unwrap();
        }

        let positive_report = evaluate_surface(
            &store,
            "codex",
            &EffectiveLoadOptions {
                project_id: None,
                include_vendor_tiers: false,
            },
        )
        .unwrap();
        assert_eq!(
            positive_report.counts.active_visible, 0,
            "all positive-control policy/root cases must be withheld: {:?}",
            positive_report.incomplete_roots
        );
        assert_eq!(
            positive_report
                .incomplete_roots
                .iter()
                .filter(|r| r.kind == "invalid_invocation_metadata")
                .count(),
            positive_cases.len(),
            "expected {} invalid_invocation_metadata warnings for positive controls: {:?}",
            positive_cases.len(),
            positive_report.incomplete_roots
        );
    }

    #[test]
    fn final_gj_p5_explicit_block_keys_and_partitioned_policy_parity() {
        let scratch = Scratch::new();
        clear_frontmatter_cache();
        let home = scratch.path().join("home");
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();

        // 1. Codex Part 4 paired controls (implicit `rules:` vs explicit
        //    `? rules\n:`, with and without a direct `allow_implicit_invocation`
        //    sibling) plus explicit `? allow_implicit_invocation`, bare `?`, and
        //    cross-entry `&anchor` / `*alias` layouts. Every parseable layout
        //    must achieve exact `serde_yaml` parity across both fence forms and
        //    both parseable and `other: one: two`-malformed variants.
        let implicit_with_sibling =
            "name: guide\npolicy:\n  rules:\n    - sample\n  allow_implicit_invocation: true\n";
        let explicit_with_sibling =
            "name: guide\npolicy:\n  ? rules\n  :\n    - sample\n  allow_implicit_invocation: true\n";
        let implicit_seq_only =
            "name: guide\npolicy:\n  rules:\n    - {allow_implicit_invocation: true}\n";
        let explicit_seq_only =
            "name: guide\npolicy:\n  ? rules\n  :\n    - {allow_implicit_invocation: true}\n";

        assert_eq!(
            serde_yaml::from_str::<serde_yaml::Value>(implicit_with_sibling).unwrap(),
            serde_yaml::from_str::<serde_yaml::Value>(explicit_with_sibling).unwrap(),
            "implicit and explicit `rules` mappings with direct sibling must parse identically"
        );
        assert_eq!(
            serde_yaml::from_str::<serde_yaml::Value>(implicit_seq_only).unwrap(),
            serde_yaml::from_str::<serde_yaml::Value>(explicit_seq_only).unwrap(),
            "implicit and explicit `rules` sequence-only mappings must parse identically"
        );

        let parity_cases = [
            ("implicit-rules-with-sibling", implicit_with_sibling, true),
            ("explicit-rules-with-sibling", explicit_with_sibling, true),
            ("implicit-rules-seq-only", implicit_seq_only, false),
            ("explicit-rules-seq-only", explicit_seq_only, false),
            (
                "explicit-rules-seq-with-sibling",
                "name: guide\npolicy:\n  ? rules\n  :\n    - {allow_implicit_invocation: true}\n  allow_implicit_invocation: true\n",
                true,
            ),
            (
                "explicit-direct-policy-key",
                "name: guide\npolicy:\n  ? allow_implicit_invocation\n  : true\n",
                true,
            ),
            (
                "explicit-bare-question-direct-policy-key",
                "name: guide\npolicy:\n  ?\n    allow_implicit_invocation\n  : true\n",
                true,
            ),
            (
                "explicit-root-policy-with-explicit-child",
                "? policy\n:\n  ? rules\n  :\n    - sample\n  allow_implicit_invocation: true\n",
                true,
            ),
            (
                "anchor-alias-policy-positive",
                "defs: &pol { allow_implicit_invocation: true }\npolicy: *pol\n",
                true,
            ),
            (
                "anchor-alias-policy-negative",
                "defs: &pol { audience: all }\npolicy: *pol\n",
                false,
            ),
        ];

        for (label, body, expected_declares) in parity_cases {
            let parsed = serde_yaml::from_str::<serde_yaml::Value>(body)
                .unwrap_or_else(|err| panic!("{label}: expected parseable YAML, got {err}"));
            let actual_serde = parsed
                .as_mapping()
                .is_some_and(yaml_mapping_declares_invocation_key);
            assert_eq!(
                actual_serde, expected_declares,
                "{label}: serde_yaml immediate-key membership mismatch"
            );

            let malformed_body = format!("{body}other: one: two\n");
            assert!(
                serde_yaml::from_str::<serde_yaml::Value>(&malformed_body).is_err(),
                "{label}: malformed variant must trigger parse-error path"
            );

            let unclosed_valid = format!("---\n{body}");
            let unclosed_malformed = format!("---\n{malformed_body}");
            let closed_valid = format!("---\n{body}---\n# Guide\n");
            let closed_malformed = format!("---\n{malformed_body}---\n# Guide\n");

            assert_eq!(
                validate_skill_md_invocation_frontmatter(&unclosed_valid).is_err(),
                expected_declares,
                "{label}: parseable unclosed fence mismatch"
            );
            assert_eq!(
                validate_skill_md_invocation_frontmatter(&unclosed_malformed).is_err(),
                expected_declares,
                "{label}: malformed unclosed fence mismatch"
            );
            assert!(
                validate_skill_md_invocation_frontmatter(&closed_valid).is_ok(),
                "{label}: parseable closed fence must pass validation"
            );
            assert_eq!(
                validate_skill_md_invocation_frontmatter(&closed_malformed).is_err(),
                expected_declares,
                "{label}: malformed closed fence mismatch"
            );
        }

        // 2. Malformed-in-place explicit `?` / `:` entries where the syntax
        //    error sits inside `policy:` or the root explicit directive itself
        //    (so `yaml_fallback_declares_invocation_key` MUST also handle them
        //    without relying on `serde_yaml` partitioning).
        let explicit_direct_malformed_value =
            "---\nname: guide\npolicy:\n  ? allow_implicit_invocation\n  : [\n---\n# Guide\n";
        let explicit_root_dmi_malformed = "---\n? disable-model-invocation\n: [\n---\n# Guide\n";
        let explicit_root_policy_nested_malformed =
            "---\n? policy\n:\n  ? rules\n  :\n    - sample\n  allow_implicit_invocation: [\n---\n# Guide\n";
        let explicit_bare_question_malformed_policy =
            "---\nname: guide\npolicy:\n  ?\n    allow_implicit_invocation\n  : [\n---\n# Guide\n";
        let explicit_rules_seq_only_malformed_policy =
            "---\nname: guide\npolicy:\n  ? rules\n  :\n    - {allow_implicit_invocation: true}\n  broken: [\n---\n# Guide\n";

        assert!(
            validate_skill_md_invocation_frontmatter(explicit_direct_malformed_value).is_err(),
            "explicit `? allow_implicit_invocation` with malformed `: [` must fail closed"
        );
        assert!(
            validate_skill_md_invocation_frontmatter(explicit_root_dmi_malformed).is_err(),
            "explicit root `? disable-model-invocation` with malformed `: [` must fail closed"
        );
        assert!(
            validate_skill_md_invocation_frontmatter(explicit_root_policy_nested_malformed)
                .is_err(),
            "explicit `? policy` with `? rules` and malformed `allow_implicit_invocation: [` must fail closed"
        );
        assert!(
            validate_skill_md_invocation_frontmatter(explicit_bare_question_malformed_policy)
                .is_err(),
            "bare `?` before `allow_implicit_invocation` with malformed `: [` must fail closed"
        );
        assert!(
            validate_skill_md_invocation_frontmatter(explicit_rules_seq_only_malformed_policy)
                .is_ok(),
            "explicit `? rules` sequence item inside malformed `policy:` with no direct sibling must stay visible"
        );
        // Verify the fallback scanner directly on the Codex Part 4 explicit
        // layout too (not only via top-level `serde_yaml` partitioning).
        assert!(yaml_fallback_declares_invocation_key(
            &format!("{explicit_with_sibling}other: one: two\n"),
            false,
        ));
        assert!(!yaml_fallback_declares_invocation_key(
            &format!("{explicit_seq_only}other: one: two\n"),
            false,
        ));

        // 3. Gemini CLI `evaluate_surface` paired controls:
        //    - Implicit `rules:` + direct sibling + `other: one: two` -> withheld
        //    - Explicit `? rules\n:` + direct sibling + `other: one: two` -> withheld
        //    - Implicit `rules:` sequence item only + `other: one: two` -> visible
        //    - Explicit `? rules\n:` sequence item only + `other: one: two` -> visible
        //    - Anchor/alias negative (`defs: &pol { audience: all }`) + `other: one: two` -> visible
        //    - Anchor/alias positive (`defs: &pol { allow_implicit_invocation: true }`) + `other: one: two` -> withheld
        let gemini_dir = home.join(".gemini").join("skills");
        let eval_cases = [
            (
                "p5-implicit-with-sibling",
                format!("---\n{implicit_with_sibling}other: one: two\n---\n# Guide\n"),
                false,
            ),
            (
                "p5-explicit-with-sibling",
                format!("---\n{explicit_with_sibling}other: one: two\n---\n# Guide\n"),
                false,
            ),
            (
                "p5-implicit-seq-only",
                format!("---\n{implicit_seq_only}other: one: two\n---\n# Guide\n"),
                true,
            ),
            (
                "p5-explicit-seq-only",
                format!("---\n{explicit_seq_only}other: one: two\n---\n# Guide\n"),
                true,
            ),
            (
                "p5-explicit-direct-malformed",
                explicit_direct_malformed_value.to_string(),
                false,
            ),
            (
                "p5-explicit-root-dmi-malformed",
                explicit_root_dmi_malformed.to_string(),
                false,
            ),
            (
                "p5-explicit-root-policy-malformed",
                explicit_root_policy_nested_malformed.to_string(),
                false,
            ),
            (
                "p5-anchor-alias-positive",
                "---\ndefs: &pol { allow_implicit_invocation: true }\npolicy: *pol\nother: one: two\n---\n# Guide\n"
                    .to_string(),
                false,
            ),
            (
                "p5-anchor-alias-negative",
                "---\ndefs: &pol { audience: all }\npolicy: *pol\nother: one: two\n---\n# Guide\n"
                    .to_string(),
                true,
            ),
        ];

        for (slug, content, _) in &eval_cases {
            let dir = gemini_dir.join(slug);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("SKILL.md"), content).unwrap();
        }

        let report = evaluate_surface(
            &store,
            "gemini_cli",
            &EffectiveLoadOptions {
                project_id: None,
                include_vendor_tiers: false,
            },
        )
        .unwrap();

        let expected_visible = eval_cases.iter().filter(|(_, _, vis)| *vis).count();
        let expected_withheld = eval_cases.iter().filter(|(_, _, vis)| !*vis).count();
        assert_eq!(
            report.counts.active_visible, expected_visible,
            "expected {expected_visible} visible negative-control guides on gemini_cli: {:?}",
            report.incomplete_roots
        );
        assert_eq!(
            report
                .incomplete_roots
                .iter()
                .filter(|r| r.kind == "invalid_invocation_metadata")
                .count(),
            expected_withheld,
            "expected {expected_withheld} invalid_invocation_metadata warnings on gemini_cli: {:?}",
            report.incomplete_roots
        );
        let visible_slugs: std::collections::BTreeSet<&str> = report
            .entries
            .iter()
            .map(|e| e.slug.as_str())
            .collect();
        for (slug, _, should_be_visible) in &eval_cases {
            assert_eq!(
                visible_slugs.contains(slug),
                *should_be_visible,
                "visibility mismatch for fixture '{slug}'"
            );
        }
    }

    #[test]
    fn final_gj_p6_source_order_anchor_rebinding_and_plain_punctuation_keys() {
        let scratch = Scratch::new();
        clear_frontmatter_cache();
        let home = scratch.path().join("home");
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();

        // 1. Source-order anchor/alias rebinding across both directions, two
        //    preceding definitions (distinct and duplicate root keys), chained
        //    aliases, and both fence forms.
        let anchor_parity_cases = [
            (
                "earlier-audience",
                "first: &plan {audience: true}\npolicy: *plan\nlater: &plan {allow_implicit_invocation: true}\n",
                false,
            ),
            (
                "earlier-invocation",
                "first: &plan {allow_implicit_invocation: true}\npolicy: *plan\nlater: &plan {audience: true}\n",
                true,
            ),
            (
                "two-preceding-distinct-resolves-audience",
                "first: &plan {allow_implicit_invocation: true}\nsecond: &plan {audience: true}\npolicy: *plan\n",
                false,
            ),
            (
                "two-preceding-distinct-resolves-invocation",
                "first: &plan {audience: true}\nsecond: &plan {allow_implicit_invocation: true}\npolicy: *plan\n",
                true,
            ),
            (
                "chained-alias-preceding-invocation",
                "first: &flag true\nsecond: &plan {allow_implicit_invocation: *flag}\npolicy: *plan\nlater: &plan {audience: true}\n",
                true,
            ),
        ];

        for (label, body, expected_declares) in anchor_parity_cases {
            let parsed = serde_yaml::from_str::<serde_yaml::Value>(body)
                .unwrap_or_else(|err| panic!("{label}: expected parseable YAML, got {err}"));
            let actual_serde = parsed
                .as_mapping()
                .is_some_and(yaml_mapping_declares_invocation_key);
            assert_eq!(
                actual_serde, expected_declares,
                "{label}: serde_yaml source-order alias resolution mismatch"
            );

            let malformed_body = format!("{body}other: one: two\n");
            assert!(
                serde_yaml::from_str::<serde_yaml::Value>(&malformed_body).is_err(),
                "{label}: malformed variant must trigger partitioned path"
            );

            let unclosed_valid = format!("---\n{body}");
            let unclosed_malformed = format!("---\n{malformed_body}");
            let closed_valid = format!("---\n{body}---\n# Guide\n");
            let closed_malformed = format!("---\n{malformed_body}---\n# Guide\n");

            assert_eq!(
                validate_skill_md_invocation_frontmatter(&unclosed_valid).is_err(),
                expected_declares,
                "{label}: parseable unclosed fence mismatch"
            );
            assert_eq!(
                validate_skill_md_invocation_frontmatter(&unclosed_malformed).is_err(),
                expected_declares,
                "{label}: malformed unclosed fence mismatch"
            );
            assert!(
                validate_skill_md_invocation_frontmatter(&closed_valid).is_ok(),
                "{label}: parseable closed fence must pass validation"
            );
            assert_eq!(
                validate_skill_md_invocation_frontmatter(&closed_malformed).is_err(),
                expected_declares,
                "{label}: malformed closed fence mismatch"
            );
        }

        // Two preceding definitions before `policy: *plan` PLUS one later
        // rebinding (both distinct root keys and duplicate root keys): the
        // partitioned prefix-context resolver must resolve strictly to the
        // second preceding definition (ignoring `later:` and without failing on
        // duplicate root keys).
        let multi_rebind_partitioned_cases = [
            (
                "double-preceding-distinct-plus-later-resolves-audience",
                "first: &plan {allow_implicit_invocation: true}\nsecond: &plan {audience: true}\npolicy: *plan\nlater: &plan {allow_implicit_invocation: true}\nother: one: two\n",
                false,
            ),
            (
                "double-preceding-distinct-plus-later-resolves-invocation",
                "first: &plan {audience: true}\nsecond: &plan {allow_implicit_invocation: true}\npolicy: *plan\nlater: &plan {audience: true}\nother: one: two\n",
                true,
            ),
            (
                "double-preceding-duplicate-key-plus-later-resolves-audience",
                "first: &plan {allow_implicit_invocation: true}\nfirst: &plan {audience: true}\npolicy: *plan\nlater: &plan {allow_implicit_invocation: true}\nother: one: two\n",
                false,
            ),
            (
                "double-preceding-duplicate-key-plus-later-resolves-invocation",
                "first: &plan {audience: true}\nfirst: &plan {allow_implicit_invocation: true}\npolicy: *plan\nlater: &plan {audience: true}\nother: one: two\n",
                true,
            ),
        ];
        for (label, body, expected_declares) in multi_rebind_partitioned_cases {
            let closed = format!("---\n{body}---\n# Guide\n");
            let unclosed = format!("---\n{body}");
            assert_eq!(
                validate_skill_md_invocation_frontmatter(&closed).is_err(),
                expected_declares,
                "{label}: closed fence mismatch"
            );
            assert_eq!(
                validate_skill_md_invocation_frontmatter(&unclosed).is_err(),
                expected_declares,
                "{label}: unclosed fence mismatch"
            );
        }

        // 2. Gemini CLI `evaluate_surface` identity check for paired anchor
        //    rebinding fixtures: `earlier-audience` must be the sole visible
        //    skill, and `earlier-invocation` must be the sole diagnostic path.
        let gemini_dir = home.join(".gemini").join("skills");
        let earlier_audience_dir = gemini_dir.join("earlier-audience");
        let earlier_invocation_dir = gemini_dir.join("earlier-invocation");
        fs::create_dir_all(&earlier_audience_dir).unwrap();
        fs::create_dir_all(&earlier_invocation_dir).unwrap();
        fs::write(
            earlier_audience_dir.join("SKILL.md"),
            "---\nfirst: &plan {audience: true}\npolicy: *plan\nlater: &plan {allow_implicit_invocation: true}\nother: one: two\n---\n# Guide\n",
        )
        .unwrap();
        fs::write(
            earlier_invocation_dir.join("SKILL.md"),
            "---\nfirst: &plan {allow_implicit_invocation: true}\npolicy: *plan\nlater: &plan {audience: true}\nother: one: two\n---\n# Guide\n",
        )
        .unwrap();

        let report = evaluate_surface(
            &store,
            "gemini_cli",
            &EffectiveLoadOptions {
                project_id: None,
                include_vendor_tiers: false,
            },
        )
        .unwrap();
        assert_eq!(
            report.counts.active_visible, 1,
            "expected exactly 1 visible guide: {:?}",
            report.incomplete_roots
        );
        assert_eq!(report.entries.len(), 1);
        assert_eq!(
            report.entries[0].slug, "earlier-audience",
            "expected 'earlier-audience' to be the visible guide"
        );
        let invocation_warnings: Vec<_> = report
            .incomplete_roots
            .iter()
            .filter(|r| r.kind == "invalid_invocation_metadata")
            .collect();
        assert_eq!(
            invocation_warnings.len(),
            1,
            "expected exactly 1 invalid_invocation_metadata warning: {:?}",
            report.incomplete_roots
        );
        assert!(
            invocation_warnings[0]
                .path
                .as_deref()
                .is_some_and(|p| p.contains("earlier-invocation")),
            "expected warning path to name 'earlier-invocation', got {:?}",
            invocation_warnings[0].path
        );

        // 3. YAML 1.2 `ns-plain-first` punctuation-prefixed plain keys
        //    (`?rules`, `:rules`, `-rules`) vs quoted controls inside a
        //    malformed `policy:` block, with and without a direct sibling.
        let key_pairs = [
            ("?rules", "'?rules'"),
            (":rules", "':rules'"),
            ("-rules", "'-rules'"),
        ];
        for (plain_key, quoted_key) in key_pairs {
            let plain_with_sibling = format!(
                "name: guide\npolicy:\n  {plain_key}:\n    - sample\n  allow_implicit_invocation: true\n"
            );
            let quoted_with_sibling = format!(
                "name: guide\npolicy:\n  {quoted_key}:\n    - sample\n  allow_implicit_invocation: true\n"
            );
            assert_eq!(
                serde_yaml::from_str::<serde_yaml::Value>(&plain_with_sibling).unwrap(),
                serde_yaml::from_str::<serde_yaml::Value>(&quoted_with_sibling).unwrap(),
                "{plain_key} and {quoted_key} with direct sibling must parse identically"
            );

            let plain_seq_only = format!(
                "name: guide\npolicy:\n  {plain_key}:\n    - {{allow_implicit_invocation: true}}\n"
            );
            let quoted_seq_only = format!(
                "name: guide\npolicy:\n  {quoted_key}:\n    - {{allow_implicit_invocation: true}}\n"
            );
            assert_eq!(
                serde_yaml::from_str::<serde_yaml::Value>(&plain_seq_only).unwrap(),
                serde_yaml::from_str::<serde_yaml::Value>(&quoted_seq_only).unwrap(),
                "{plain_key} and {quoted_key} sequence-only must parse identically"
            );

            for (label, body, expected_declares) in [
                (format!("{plain_key}-with-sibling"), plain_with_sibling, true),
                (
                    format!("{quoted_key}-with-sibling"),
                    quoted_with_sibling,
                    true,
                ),
                (format!("{plain_key}-seq-only"), plain_seq_only, false),
                (format!("{quoted_key}-seq-only"), quoted_seq_only, false),
            ] {
                let parsed = serde_yaml::from_str::<serde_yaml::Value>(&body).unwrap();
                assert_eq!(
                    parsed
                        .as_mapping()
                        .is_some_and(yaml_mapping_declares_invocation_key),
                    expected_declares,
                    "{label}: serde_yaml control mismatch"
                );

                // Place `other: one: two` INSIDE `policy:` so the `policy:`
                // slice itself fails `serde_yaml` and exercises the fallback
                // scanner directly.
                let malformed_inside_policy = format!("{body}  other: one: two\n");
                assert!(
                    serde_yaml::from_str::<serde_yaml::Value>(&malformed_inside_policy).is_err(),
                    "{label}: malformed-in-policy variant must fail serde_yaml"
                );

                let closed_malformed = format!("---\n{malformed_inside_policy}---\n# Guide\n");
                let unclosed_malformed = format!("---\n{malformed_inside_policy}");

                assert_eq!(
                    validate_skill_md_invocation_frontmatter(&closed_malformed).is_err(),
                    expected_declares,
                    "{label}: closed fence malformed-in-policy mismatch"
                );
                assert_eq!(
                    validate_skill_md_invocation_frontmatter(&unclosed_malformed).is_err(),
                    expected_declares,
                    "{label}: unclosed fence malformed-in-policy mismatch"
                );
            }

            // Column-0 punctuation-prefixed plain key before `policy:` under an
            // unclosed fence must not prematurely end frontmatter scanning.
            let col0_unclosed = format!(
                "---\n{plain_key}:\n  - sample\npolicy:\n  allow_implicit_invocation: true\n  other: one: two\n"
            );
            assert!(
                validate_skill_md_invocation_frontmatter(&col0_unclosed).is_err(),
                "{plain_key}: col-0 plain key under unclosed fence must keep scanning to policy:"
            );

            // Explicit `? <plain_key>` inside malformed `policy:` must also
            // preserve direct policy scope.
            let explicit_plain_in_policy = format!(
                "---\nname: guide\npolicy:\n  ? {plain_key}\n  :\n    - sample\n  allow_implicit_invocation: true\n  other: one: two\n---\n# Guide\n"
            );
            assert!(
                validate_skill_md_invocation_frontmatter(&explicit_plain_in_policy).is_err(),
                "? {plain_key}: explicit punctuation-prefixed key inside malformed policy must detect direct sibling"
            );
        }
    }

    #[test]
    fn final_gj_p7_distinct_typed_keys_and_sequence_wrapped_anchor_resolution() {
        let scratch = Scratch::new();
        clear_frontmatter_cache();
        let home = scratch.path().join("home");
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();

        // 1. Distinct typed YAML 1.2 root keys (`'1'` vs `1`, `'true'` vs `true`,
        //    `'null'` vs `null`, `1.0` vs `1`) in both rebinding directions across
        //    both closed and unclosed fences, checked against `serde_yaml` parity.
        let typed_key_pairs = [
            ("str-vs-int", "'1'", "1"),
            ("str-vs-bool", "'true'", "true"),
            ("str-vs-null", "'null'", "null"),
            ("float-vs-int", "1.0", "1"),
        ];

        for (pair_label, flag_key, rebind_key) in typed_key_pairs {
            let directions = [
                (
                    "latest-invocation",
                    format!(
                        "first: &plan {{audience: true}}\n{flag_key}: &flag true\n{rebind_key}: &plan {{allow_implicit_invocation: *flag}}\npolicy: *plan\n"
                    ),
                    true,
                ),
                (
                    "latest-audience",
                    format!(
                        "first: &plan {{allow_implicit_invocation: true}}\n{flag_key}: &flag true\n{rebind_key}: &plan {{audience: *flag}}\npolicy: *plan\n"
                    ),
                    false,
                ),
            ];

            for (dir_label, body, expected_declares) in directions {
                let label = format!("{pair_label}/{dir_label}");
                let parsed = serde_yaml::from_str::<serde_yaml::Value>(&body)
                    .unwrap_or_else(|err| panic!("{label}: expected parseable YAML, got {err}"));
                let actual_serde = parsed
                    .as_mapping()
                    .is_some_and(yaml_mapping_declares_invocation_key);
                assert_eq!(
                    actual_serde, expected_declares,
                    "{label}: serde_yaml source-order alias resolution mismatch"
                );

                let malformed_body = format!("{body}other: one: two\n");
                assert!(
                    serde_yaml::from_str::<serde_yaml::Value>(&malformed_body).is_err(),
                    "{label}: malformed variant must trigger partitioned path"
                );

                let closed_valid = format!("---\n{body}---\n# Guide\n");
                let closed_malformed = format!("---\n{malformed_body}---\n# Guide\n");
                let unclosed_valid = format!("---\n{body}");
                let unclosed_malformed = format!("---\n{malformed_body}");

                assert!(
                    validate_skill_md_invocation_frontmatter(&closed_valid).is_ok(),
                    "{label}: parseable closed fence must pass validation"
                );
                assert_eq!(
                    validate_skill_md_invocation_frontmatter(&closed_malformed).is_err(),
                    expected_declares,
                    "{label}: malformed closed fence mismatch"
                );
                assert_eq!(
                    validate_skill_md_invocation_frontmatter(&unclosed_valid).is_err(),
                    expected_declares,
                    "{label}: parseable unclosed fence mismatch"
                );
                assert_eq!(
                    validate_skill_md_invocation_frontmatter(&unclosed_malformed).is_err(),
                    expected_declares,
                    "{label}: malformed unclosed fence mismatch"
                );
            }
        }

        // Root flow mapping `{ defs: &flag true }` defining an anchor before
        // block entries in both rebinding directions across both fence forms.
        let root_flow_cases = [
            (
                "root-flow/latest-invocation",
                "first: &plan {audience: true}\n{ defs: &flag true }\n1: &plan {allow_implicit_invocation: *flag}\npolicy: *plan\nother: one: two\n",
                true,
            ),
            (
                "root-flow/latest-audience",
                "first: &plan {allow_implicit_invocation: true}\n{ defs: &flag true }\n1: &plan {audience: *flag}\npolicy: *plan\nother: one: two\n",
                false,
            ),
        ];
        for (label, malformed_body, expected_declares) in root_flow_cases {
            let closed = format!("---\n{malformed_body}---\n# Guide\n");
            let unclosed = format!("---\n{malformed_body}");
            assert_eq!(
                validate_skill_md_invocation_frontmatter(&closed).is_err(),
                expected_declares,
                "{label}: closed fence mismatch"
            );
            assert_eq!(
                validate_skill_md_invocation_frontmatter(&unclosed).is_err(),
                expected_declares,
                "{label}: unclosed fence mismatch"
            );
        }

        // 2. End-to-end Gemini CLI `evaluate_surface` identity check for the
        //    exact Codex Part 6 `'1'` vs `1` fixtures: `latest-audience` must
        //    be the sole visible skill, and `latest-invocation` must be the
        //    sole `invalid_invocation_metadata` diagnostic path.
        let gemini_dir = home.join(".gemini").join("skills");
        let latest_audience_dir = gemini_dir.join("latest-audience");
        let latest_invocation_dir = gemini_dir.join("latest-invocation");
        fs::create_dir_all(&latest_audience_dir).unwrap();
        fs::create_dir_all(&latest_invocation_dir).unwrap();
        fs::write(
            latest_audience_dir.join("SKILL.md"),
            "---\nfirst: &plan {allow_implicit_invocation: true}\n'1': &flag true\n1: &plan {audience: *flag}\npolicy: *plan\nother: one: two\n---\n# Guide\n",
        )
        .unwrap();
        fs::write(
            latest_invocation_dir.join("SKILL.md"),
            "---\nfirst: &plan {audience: true}\n'1': &flag true\n1: &plan {allow_implicit_invocation: *flag}\npolicy: *plan\nother: one: two\n---\n# Guide\n",
        )
        .unwrap();

        let report = evaluate_surface(
            &store,
            "gemini_cli",
            &EffectiveLoadOptions {
                project_id: None,
                include_vendor_tiers: false,
            },
        )
        .unwrap();
        assert_eq!(
            report.counts.active_visible, 1,
            "expected exactly 1 visible guide: {:?}",
            report.incomplete_roots
        );
        assert_eq!(report.entries.len(), 1);
        assert_eq!(
            report.entries[0].slug, "latest-audience",
            "expected 'latest-audience' to be the visible guide"
        );
        let invocation_warnings: Vec<_> = report
            .incomplete_roots
            .iter()
            .filter(|r| r.kind == "invalid_invocation_metadata")
            .collect();
        assert_eq!(
            invocation_warnings.len(),
            1,
            "expected exactly 1 invalid_invocation_metadata warning: {:?}",
            report.incomplete_roots
        );
        assert!(
            invocation_warnings[0]
                .path
                .as_deref()
                .is_some_and(|p| p.contains("latest-invocation")),
            "expected warning path to name 'latest-invocation', got {:?}",
            invocation_warnings[0].path
        );
    }

    #[test]
    fn final_gj_p8_kept_block_scalar_line_endings_in_prefix_and_candidate() {
        let scratch = Scratch::new();
        clear_frontmatter_cache();
        let home = scratch.path().join("home");
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();

        // 1. Direct `format_yaml_slice_as_seq_item` + `serde_yaml` decoder parity
        //    across all block scalar headers (`|+`, `|`, `|-`, `>+`, `>`, `>-`),
        //    trailing blank-line counts (0, 1, 2), CRLF endings, and EOF without `\n`.
        let headers = ["|+", "|", "|-", ">+", ">", ">-"];
        let endings = [
            ("lf-0-blank", "\n", "\n"),
            ("lf-1-blank", "\n", "\n\n"),
            ("lf-2-blank", "\n", "\n\n\n"),
            ("crlf-0-blank", "\r\n", "\r\n"),
            ("crlf-1-blank", "\r\n", "\r\n\r\n"),
            ("crlf-2-blank", "\r\n", "\r\n\r\n\r\n"),
            ("eof-no-nl", "\n", ""),
        ];

        for header in headers {
            for (end_label, sep, tail) in endings {
                let slice = format!("val: {header}{sep}  choice{tail}");
                let standalone: serde_yaml::Value = serde_yaml::from_str(&slice)
                    .unwrap_or_else(|err| panic!("{header}/{end_label}: standalone failed: {err}"));
                let expected = standalone
                    .get("val")
                    .and_then(serde_yaml::Value::as_str)
                    .expect("standalone scalar string");

                // Candidate item (at end of sequence doc; preserves no-trailing-newline EOF).
                let candidate_doc = format_yaml_slice_as_seq_item(&slice, false);
                let candidate_parsed: serde_yaml::Value = serde_yaml::from_str(&candidate_doc)
                    .unwrap_or_else(|err| {
                        panic!(
                            "{header}/{end_label}: candidate wrap failed: {err}\n{candidate_doc}"
                        )
                    });
                let candidate_val = candidate_parsed
                    .as_sequence()
                    .and_then(|items| items.first())
                    .and_then(|item| item.get("val"))
                    .and_then(serde_yaml::Value::as_str)
                    .expect("wrapped candidate scalar string");
                assert_eq!(
                    candidate_val, expected,
                    "{header}/{end_label}: candidate sequence-wrapped value mismatch"
                );

                // Preceding anchor item (always newline-terminated in partitioned slices)
                // followed by a subsequent sequence item.
                if !tail.is_empty() {
                    let prefix_doc = format!(
                        "{}-\n  next: 1\n",
                        format_yaml_slice_as_seq_item(&slice, true)
                    );
                    let prefix_parsed: serde_yaml::Value = serde_yaml::from_str(&prefix_doc)
                        .unwrap_or_else(|err| {
                            panic!("{header}/{end_label}: prefix wrap failed: {err}\n{prefix_doc}")
                        });
                    let prefix_val = prefix_parsed
                        .as_sequence()
                        .and_then(|items| items.first())
                        .and_then(|item| item.get("val"))
                        .and_then(serde_yaml::Value::as_str)
                        .expect("wrapped prefix scalar string");
                    assert_eq!(
                        prefix_val, expected,
                        "{header}/{end_label}: prefix sequence-wrapped value mismatch"
                    );
                }
            }
        }

        // 2. Candidate policy key kept scalar (`? |+\n    choice` vs `*label "choice\n\n"`),
        //    in both latest-field directions, both fence forms, with malformed sibling both
        //    after `policy:` and before `policy:` right above `---`, plus EOF without `\n`
        //    and intentional blank line before closing `---`.
        let directions = [
            ("invocation", "audience", "allow_implicit_invocation", true),
            ("audience", "allow_implicit_invocation", "audience", false),
        ];

        for (dir_label, old_field, latest_field, expected_declares) in directions {
            let valid_body = format!(
                "old: &field {old_field}\n'1': &label \"choice\\n\\n\"\n1: &field {latest_field}\npolicy:\n  *field : true\n  *label : true\n  ? |+\n    choice\n"
            );
            let parsed = serde_yaml::from_str::<serde_yaml::Value>(&valid_body)
                .unwrap_or_else(|err| panic!("candidate/{dir_label}: control parse failed: {err}"));
            assert_eq!(
                parsed
                    .as_mapping()
                    .is_some_and(yaml_mapping_declares_invocation_key),
                expected_declares,
                "candidate/{dir_label}: serde_yaml control mismatch"
            );

            let malformed_after = format!("{valid_body}other: one: two\n");
            let malformed_before = format!(
                "old: &field {old_field}\n'1': &label \"choice\\n\\n\"\n1: &field {latest_field}\nother: one: two\npolicy:\n  *field : true\n  *label : true\n  ? |+\n    choice\n"
            );
            let malformed_before_eof_no_nl = malformed_before.trim_end_matches('\n').to_string();

            assert!(serde_yaml::from_str::<serde_yaml::Value>(&malformed_after).is_err());
            assert!(serde_yaml::from_str::<serde_yaml::Value>(&malformed_before).is_err());

            let cases = [
                (
                    "after/closed",
                    format!("---\n{malformed_after}---\n# Guide\n"),
                ),
                ("after/unclosed-lf", format!("---\n{malformed_after}")),
                (
                    "after/unclosed-no-nl",
                    format!("---\n{}", malformed_after.trim_end_matches('\n')),
                ),
                (
                    "before/closed",
                    format!("---\n{malformed_before}---\n# Guide\n"),
                ),
                ("before/unclosed-lf", format!("---\n{malformed_before}")),
                (
                    "before/unclosed-eof-no-nl",
                    format!("---\n{malformed_before_eof_no_nl}"),
                ),
            ];
            for (case_label, doc) in cases {
                assert_eq!(
                    validate_skill_md_invocation_frontmatter(&doc).is_err(),
                    expected_declares,
                    "candidate/{dir_label}/{case_label}: mismatch"
                );
            }

            // Unclosed EOF without trailing `\n`: `? |+\n    choice` yields `"choice"`,
            // which must stay distinct from `*label "choice\n"`.
            let valid_eof_no_nl = format!(
                "old: &field {old_field}\n'1': &label \"choice\\n\"\n1: &field {latest_field}\npolicy:\n  *field : true\n  *label : true\n  ? |+\n    choice"
            );
            let parsed_eof = serde_yaml::from_str::<serde_yaml::Value>(&valid_eof_no_nl)
                .unwrap_or_else(|err| panic!("candidate-eof/{dir_label}: control failed: {err}"));
            assert_eq!(
                parsed_eof
                    .as_mapping()
                    .is_some_and(yaml_mapping_declares_invocation_key),
                expected_declares,
                "candidate-eof/{dir_label}: serde_yaml control mismatch"
            );
            let malformed_eof_no_nl = format!(
                "---\nold: &field {old_field}\n'1': &label \"choice\\n\"\n1: &field {latest_field}\nother: one: two\npolicy:\n  *field : true\n  *label : true\n  ? |+\n    choice"
            );
            assert_eq!(
                validate_skill_md_invocation_frontmatter(&malformed_eof_no_nl).is_err(),
                expected_declares,
                "candidate-eof/{dir_label}: unclosed EOF without trailing newline must not add '\\n'"
            );

            // Intentional blank line before closing `---`: `? |+\n    choice\n\n` yields
            // `"choice\n\n"`, distinct from `*label "choice\n\n\n"`.
            let valid_blank_before_fence = format!(
                "old: &field {old_field}\n'1': &label \"choice\\n\\n\\n\"\n1: &field {latest_field}\npolicy:\n  *field : true\n  *label : true\n  ? |+\n    choice\n\n"
            );
            let parsed_blank = serde_yaml::from_str::<serde_yaml::Value>(&valid_blank_before_fence)
                .unwrap_or_else(|err| panic!("candidate-blank/{dir_label}: control failed: {err}"));
            assert_eq!(
                parsed_blank
                    .as_mapping()
                    .is_some_and(yaml_mapping_declares_invocation_key),
                expected_declares,
                "candidate-blank/{dir_label}: serde_yaml control mismatch"
            );
            let malformed_blank_before_fence = format!(
                "---\nold: &field {old_field}\n'1': &label \"choice\\n\\n\\n\"\n1: &field {latest_field}\nother: one: two\npolicy:\n  *field : true\n  *label : true\n  ? |+\n    choice\n\n---\n# Guide\n"
            );
            assert_eq!(
                validate_skill_md_invocation_frontmatter(&malformed_blank_before_fence).is_err(),
                expected_declares,
                "candidate-blank/{dir_label}: intentional blank line before closing '---' mismatch"
            );
        }

        // 3. Preceding anchor value kept scalar (`'1': &flag |+\n  choice` used as key
        //    alongside `"choice\n\n"` in `1: &plan`), both latest-field directions,
        //    both fence forms, with and without trailing EOF `\n`.
        for (dir_label, old_field, latest_field, expected_declares) in directions {
            let valid_body = format!(
                "old: &plan {{{old_field}: true}}\n'1': &flag |+\n  choice\n1: &plan\n  {latest_field}: true\n  *flag : 1\n  \"choice\\n\\n\": 2\npolicy: *plan\n"
            );
            let parsed = serde_yaml::from_str::<serde_yaml::Value>(&valid_body)
                .unwrap_or_else(|err| panic!("prefix/{dir_label}: control parse failed: {err}"));
            assert_eq!(
                parsed
                    .as_mapping()
                    .is_some_and(yaml_mapping_declares_invocation_key),
                expected_declares,
                "prefix/{dir_label}: serde_yaml control mismatch"
            );

            let malformed_body = format!("{valid_body}other: one: two\n");
            assert!(serde_yaml::from_str::<serde_yaml::Value>(&malformed_body).is_err());

            let cases = [
                ("closed", format!("---\n{malformed_body}---\n# Guide\n")),
                ("unclosed-lf", format!("---\n{malformed_body}")),
                (
                    "unclosed-no-nl",
                    format!("---\n{}", malformed_body.trim_end_matches('\n')),
                ),
            ];
            for (case_label, doc) in cases {
                assert_eq!(
                    validate_skill_md_invocation_frontmatter(&doc).is_err(),
                    expected_declares,
                    "prefix/{dir_label}/{case_label}: mismatch"
                );
            }
        }

        // 4. End-to-end 8-guide Gemini CLI `evaluate_surface` identity check matching
        //    Codex's Part 7 matrix: `{candidate, prefix}` x `{invocation, audience}` x
        //    `{closed, unclosed}`.
        let gemini_dir = home.join(".gemini").join("skills");
        let candidate_body = |old_field: &str, latest_field: &str| {
            format!(
                "old: &field {old_field}\n'1': &label \"choice\\n\\n\"\n1: &field {latest_field}\npolicy:\n  *field : true\n  *label : true\n  ? |+\n    choice\nother: one: two\n"
            )
        };
        let prefix_body = |old_field: &str, latest_field: &str| {
            format!(
                "old: &plan {{{old_field}: true}}\n'1': &flag |+\n  choice\n1: &plan\n  {latest_field}: true\n  *flag : 1\n  \"choice\\n\\n\": 2\npolicy: *plan\nother: one: two\n"
            )
        };

        let guides = [
            (
                "candidate-audience-closed",
                format!(
                    "---\n{}---\n# Guide\n",
                    candidate_body("allow_implicit_invocation", "audience")
                ),
            ),
            (
                "candidate-audience-unclosed",
                format!(
                    "---\n{}",
                    candidate_body("allow_implicit_invocation", "audience")
                ),
            ),
            (
                "candidate-invocation-closed",
                format!(
                    "---\n{}---\n# Guide\n",
                    candidate_body("audience", "allow_implicit_invocation")
                ),
            ),
            (
                "candidate-invocation-unclosed",
                format!(
                    "---\n{}",
                    candidate_body("audience", "allow_implicit_invocation")
                ),
            ),
            (
                "prefix-audience-closed",
                format!(
                    "---\n{}---\n# Guide\n",
                    prefix_body("allow_implicit_invocation", "audience")
                ),
            ),
            (
                "prefix-audience-unclosed",
                format!(
                    "---\n{}",
                    prefix_body("allow_implicit_invocation", "audience")
                ),
            ),
            (
                "prefix-invocation-closed",
                format!(
                    "---\n{}---\n# Guide\n",
                    prefix_body("audience", "allow_implicit_invocation")
                ),
            ),
            (
                "prefix-invocation-unclosed",
                format!(
                    "---\n{}",
                    prefix_body("audience", "allow_implicit_invocation")
                ),
            ),
        ];

        for (slug, content) in &guides {
            let dir = gemini_dir.join(slug);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("SKILL.md"), content).unwrap();
        }

        let report = evaluate_surface(
            &store,
            "gemini_cli",
            &EffectiveLoadOptions {
                project_id: None,
                include_vendor_tiers: false,
            },
        )
        .unwrap();

        assert_eq!(
            report.counts.active_visible, 4,
            "expected exactly 4 visible audience guides: {:?}",
            report.incomplete_roots
        );
        let mut visible_slugs: Vec<String> = report
            .entries
            .iter()
            .map(|entry| entry.slug.clone())
            .collect();
        visible_slugs.sort();
        assert_eq!(
            visible_slugs,
            vec![
                "candidate-audience-closed",
                "candidate-audience-unclosed",
                "prefix-audience-closed",
                "prefix-audience-unclosed",
            ],
            "unexpected visible Gemini guide slugs"
        );

        let invocation_warnings: Vec<_> = report
            .incomplete_roots
            .iter()
            .filter(|r| r.kind == "invalid_invocation_metadata")
            .collect();
        assert_eq!(
            invocation_warnings.len(),
            4,
            "expected exactly 4 invalid_invocation_metadata warnings: {:?}",
            report.incomplete_roots
        );
        for expected_slug in [
            "candidate-invocation-closed",
            "candidate-invocation-unclosed",
            "prefix-invocation-closed",
            "prefix-invocation-unclosed",
        ] {
            assert!(
                invocation_warnings
                    .iter()
                    .any(|w| { w.path.as_deref().is_some_and(|p| p.contains(expected_slug)) }),
                "expected invalid_invocation_metadata warning for '{expected_slug}', got {:?}",
                invocation_warnings
            );
        }
    }

    #[test]
    fn w3c_aliased_home_compact_display_path_and_token_parity() {
        let scratch = Scratch::new();
        clear_frontmatter_cache();
        let real_home = scratch.path().join("real-home");
        let alias_home = scratch.path().join("alias-home");
        fs::create_dir_all(&real_home).unwrap();
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_dir(&real_home, &alias_home).is_err() {
                junction::create(&real_home, &alias_home).unwrap();
            }
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&real_home, &alias_home).unwrap();
        }
        central_repo::set_test_home_dir_override(Some(alias_home.clone()));

        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();

        // 1. Home-relative Codex skill discovered through `alias_home -> real_home`.
        let home_skill_dir = real_home.join(".codex").join("skills").join("unicode-日本語");
        write_skill(&home_skill_dir, "unicode-日本語", "Ignored description", "");
        let canon_home_skill = dunce::canonicalize(&home_skill_dir).unwrap();
        assert_eq!(
            compact_display_path(&canon_home_skill.to_string_lossy(), Some(&alias_home), None),
            "~/.codex/skills/unicode-日本語"
        );

        let home_report = evaluate_surface(
            &store,
            "codex",
            &EffectiveLoadOptions {
                project_id: None,
                include_vendor_tiers: false,
            },
        )
        .unwrap();
        let home_entry = home_report
            .entries
            .iter()
            .find(|e| e.frontmatter_name == "unicode-日本語")
            .expect("home unicode-日本語 entry");
        let expected_home_compact = agent_surfaces::estimate_entry_listing_tokens(
            PromptListingFormat::CompactNamePath,
            "unicode-日本語",
            "Ignored description",
            "~/.codex/skills/unicode-日本語",
        );
        assert_eq!(home_entry.estimated_tokens, expected_home_compact);

        // 2. Project-relative Codex skill whose registered `project.path` is also aliased.
        let real_proj = scratch.path().join("real-proj");
        let alias_proj = scratch.path().join("alias-proj");
        fs::create_dir_all(&real_proj).unwrap();
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_dir(&real_proj, &alias_proj).is_err() {
                junction::create(&real_proj, &alias_proj).unwrap();
            }
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&real_proj, &alias_proj).unwrap();
        }
        let proj_skill_dir = real_proj.join(".agents").join("skills").join("unicode-日本語");
        write_skill(&proj_skill_dir, "unicode-日本語", "Ignored description", "");
        store
            .insert_project(&ProjectRecord {
                id: "proj-alias-parity".to_string(),
                name: "alias-proj".to_string(),
                path: alias_proj.to_string_lossy().to_string(),
                disabled_path: None,
                workspace_type: "project".to_string(),
                linked_agent_key: None,
                linked_agent_name: None,
                sort_order: 0,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();

        let proj_report = evaluate_surface(
            &store,
            "codex",
            &EffectiveLoadOptions {
                project_id: Some("proj-alias-parity".to_string()),
                include_vendor_tiers: false,
            },
        )
        .unwrap();
        let proj_entry = proj_report
            .entries
            .iter()
            .find(|e| {
                e.frontmatter_name == "unicode-日本語"
                    && e.source_root_label.starts_with("Project")
            })
            .expect("project unicode-日本語 entry");
        let expected_proj_compact = agent_surfaces::estimate_entry_listing_tokens(
            PromptListingFormat::CompactNamePath,
            "unicode-日本語",
            "Ignored description",
            ".agents/skills/unicode-日本語",
        );
        assert_eq!(expected_proj_compact, 12);
        assert_eq!(proj_entry.estimated_tokens, expected_proj_compact);

        let delta = preview_surface_with_delta(
            &proj_report,
            &EffectiveLoadSimulationInput::default(),
        )
        .unwrap();
        assert_eq!(delta.token_delta, 0);
        assert_eq!(delta.after_tokens, proj_report.budget.total_tokens);
    }

    #[test]
    fn w3c_aliased_home_warm_150_skills_is_fast_and_bounded_accesses() {
        let scratch = Scratch::new();
        clear_frontmatter_cache();
        let real_home = scratch.path().join("real-home");
        let alias_home = scratch.path().join("alias-home");
        fs::create_dir_all(&real_home).unwrap();
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_dir(&real_home, &alias_home).is_err() {
                junction::create(&real_home, &alias_home).unwrap();
            }
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&real_home, &alias_home).unwrap();
        }
        central_repo::set_test_home_dir_override(Some(alias_home.clone()));
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();

        let central = central_repo::skills_dir();
        let alias_gemini_dir = alias_home.join(".gemini").join("skills");
        fs::create_dir_all(&alias_gemini_dir).unwrap();
        let tid = global_target_id("gemini_cli");
        insert_target(
            &store,
            &tid,
            TargetKind::GlobalAgent,
            "gemini_cli",
            None,
            None,
            &alias_gemini_dir,
            false,
        );

        for idx in 0..150usize {
            let slug = format!("skill-{idx:03}");
            let entry_dir = alias_gemini_dir.join(&slug);
            write_skill(
                &entry_dir,
                &slug,
                &format!("Aliased home warm benchmark skill {idx:03}"),
                "",
            );
            if idx % 3 == 0 {
                let cdir = central.join(&slug);
                write_skill(&cdir, &slug, "Central copy", "");
                let sid = format!("sk-alias-{idx:03}");
                insert_skill(&store, &sid, &slug, &cdir);
                insert_deployment(
                    &store,
                    &format!("dep-alias-{idx:03}"),
                    &sid,
                    &tid,
                    &slug,
                    &entry_dir,
                    "copy",
                );
            }
            insert_target_entry(
                &store,
                &format!("te-alias-{idx:03}"),
                &tid,
                &slug,
                &entry_dir,
                OwnershipClass::AgentAuthored,
            );
        }

        let cold =
            evaluate_surface(&store, "gemini_cli", &EffectiveLoadOptions::default()).unwrap();
        assert_eq!(cold.counts.active_visible, 150);

        // Verify bounded recorded FS accesses on the first warm pass (no
        // per-skill ancestor re-walks), then drop the test access logger so
        // warm latency measurement reflects production cost without logger
        // allocations.
        let mut warm = {
            let access_log = skill_identity::FsAccessLogGuard::start();
            let first_warm =
                evaluate_surface(&store, "gemini_cli", &EffectiveLoadOptions::default()).unwrap();
            let warm_accesses = access_log.snapshot();
            assert!(
                warm_accesses.len() <= 32,
                "aliased-home warm 150-skill pass must not re-walk per-skill ancestors; got {} accesses (sample={:?})",
                warm_accesses.len(),
                &warm_accesses[..warm_accesses.len().min(20)]
            );
            first_warm
        };

        let mut min_warm = std::time::Duration::MAX;
        for _ in 0..50 {
            let start = std::time::Instant::now();
            let report =
                evaluate_surface(&store, "gemini_cli", &EffectiveLoadOptions::default()).unwrap();
            let elapsed = start.elapsed();
            if elapsed < min_warm {
                min_warm = elapsed;
            }
            warm = report;
        }

        eprintln!(
            "[w3c_aliased_home_150_skills] min_warm={:.3}ms entries={}",
            min_warm.as_secs_f64() * 1000.0,
            warm.entries.len()
        );

        assert_eq!(warm.counts, cold.counts);
        assert_eq!(warm.budget, cold.budget);
        assert_eq!(
            warm.entries.iter().filter(|e| e.deployment_id.is_some()).count(),
            50
        );
        assert_eq!(
            warm.entries.iter().filter(|e| e.target_entry_id.is_some()).count(),
            150
        );
        // Runs ~6-7ms isolated (matching `r1_codex18_warm_150_skills`); use a
        // 25ms ceiling here so parallel full-suite runs / shared CI runners
        // never flake on transient NTFS junction contention while still
        // decisively catching any per-skill ancestor re-walk regression (>150ms).
        // Bounded FS access count (`<= 32`) is asserted deterministically above.
        assert!(
            min_warm < std::time::Duration::from_millis(25),
            "aliased-home warm 150-skill evaluation took {:.3}ms (expected <25ms)",
            min_warm.as_secs_f64() * 1000.0
        );

        // Live edit invalidation still fires immediately under aliased home.
        write_skill(
            &alias_gemini_dir.join("skill-017"),
            "skill-017",
            "Significantly longer updated description to prove immediate cache invalidation through aliased home",
            "",
        );
        let after_edit =
            evaluate_surface(&store, "gemini_cli", &EffectiveLoadOptions::default()).unwrap();
        assert!(after_edit.budget.total_tokens > warm.budget.total_tokens);
    }

    fn make_w3_r1_dir_link(target: &Path, link: &Path) {
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_dir(target, link).is_err() {
                junction::create(target, link).unwrap();
            }
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).unwrap();
        }
    }

    #[test]
    fn w3_r1_alias_index_component_exact_rejects_kelvin_sibling_for_deployments_and_entries() {
        let scratch = central_repo::Scratch::new();
        let base = scratch.path().join("kelvin-case");
        let real_root = base.join("real-target");
        let key_parent = base.join("Key");
        let kelvin_parent = base.join("\u{212A}ey"); // U+212A KELVIN SIGN

        fs::create_dir_all(&real_root).unwrap();
        write_skill(&real_root.join("alpha"), "alpha", "real key skill", "");
        make_w3_r1_dir_link(&real_root, &key_parent);

        // If the host FS allows distinct `Key` and `Key` siblings (NTFS / Linux),
        // create a separate real directory at `Key` with its own distinct `alpha`.
        let kelvin_created = fs::create_dir_all(&kelvin_parent).is_ok()
            && !skill_identity::same_physical_entry_non_waking(&key_parent, &kelvin_parent);
        if kelvin_created {
            write_skill(&kelvin_parent.join("alpha"), "alpha", "kelvin sibling", "");
        }

        let validated_root = dunce::canonicalize(&real_root).unwrap();
        let verified_aliases = vec![key_parent.clone()];

        let kelvin_dep_path = kelvin_parent.join("alpha");
        let dep_record = DeploymentRecord {
            id: "dep-kelvin".to_string(),
            skill_id: "sk-kelvin".to_string(),
            target_id: "global:codex".to_string(),
            relative_path: "alpha".to_string(),
            target_path: kelvin_dep_path.to_string_lossy().to_string(),
            mode: "symlink".to_string(),
            enabled: true,
            status: "ok".to_string(),
            synced_at: Some(1),
            last_error: None,
            source_hash: None,
            deployed_tree_oid: None,
        };
        let te_record = TargetEntryRecord {
            id: "te-kelvin".to_string(),
            target_id: "global:codex".to_string(),
            relative_path: "alpha".to_string(),
            found_path: kelvin_dep_path.to_string_lossy().to_string(),
            frontmatter_name: Some("alpha".to_string()),
            fingerprint: None,
            ownership_class: OwnershipClass::AgentAuthored,
            matched_skill_id: None,
            user_disposition: crate::core::target_registry::UserDisposition::Inbox,
            owner_hint: None,
            link_target: None,
            first_seen_at: 1,
            last_seen_at: 1,
        };

        let deployments = vec![(&dep_record, kelvin_dep_path.clone())];
        let entries = vec![&te_record];
        let mut index = RootRowIndex::build(
            &validated_root,
            &verified_aliases,
            &deployments,
            &entries,
            true,
        );

        // Exact alias spelling (`Key\alpha`) DOES rebase onto `validated_root`.
        assert_eq!(
            index.resolve_direct_child_under_validated_root(&key_parent.join("alpha")),
            Some(validated_root.join("alpha"))
        );
        // Distinct Kelvin spelling (`Key\alpha`) and case-differing (`KEY\alpha`) MUST NOT rebase!
        assert_eq!(
            index.resolve_direct_child_under_validated_root(&kelvin_dep_path),
            None,
            "Kelvin sibling parent must never rebase onto Key's validated_root"
        );
        assert_eq!(
            index.resolve_direct_child_under_validated_root(&base.join("KEY").join("alpha")),
            None,
            "case-differing parent spelling must never rebase onto validated_root"
        );

        if kelvin_created {
            let candidate_path = validated_root.join("alpha");
            let mut phys_cache = None;
            assert!(
                index
                    .find_matching_deployment(
                        &candidate_path,
                        "alpha",
                        &mut phys_cache,
                        Some("global:codex"),
                    )
                    .is_none(),
                "historical deployment under distinct Kelvin parent must NOT match Key's child"
            );
            assert!(
                index
                    .find_matching_target_entry(&candidate_path, "alpha", &mut phys_cache)
                    .is_none(),
                "historical target_entry under distinct Kelvin parent must NOT match Key's child"
            );
        }
    }

    #[test]
    fn w3_r1_preview_delta_zero_fs_probes_after_alias_rename_and_project_wins_over_home() {
        let scratch = central_repo::Scratch::new();
        let real_home = scratch.path().join("real-home");
        let alias_home = scratch.path().join("alias-home");
        let moved_alias_home = scratch.path().join("moved-alias-home");
        let real_proj = real_home.join("real-repos").join("my-long-project-name");
        let proj_alias = real_home.join("work").join("proj-link");

        fs::create_dir_all(real_home.join(".codex").join("skills")).unwrap();
        fs::create_dir_all(real_proj.join(".agents").join("skills")).unwrap();
        fs::create_dir_all(proj_alias.parent().unwrap()).unwrap();
        make_w3_r1_dir_link(&real_home, &alias_home);
        make_w3_r1_dir_link(&real_proj, &proj_alias);

        // 1. Project compaction wins over home compaction even when project is a
        //    symlink inside canonical `$HOME` (`AGY-W8-W3-3`, `CODEX-W8-W3-11`).
        let canon_home = dunce::canonicalize(&real_home).unwrap();
        let canon_proj_skill = dunce::canonicalize(&real_proj)
            .unwrap()
            .join(".agents")
            .join("skills")
            .join("demo");
        let compacted = compact_display_path(
            &canon_proj_skill.to_string_lossy(),
            Some(&canon_home),
            Some(&proj_alias),
        );
        assert_eq!(
            compacted, ".agents/skills/demo",
            "resolved project root must beat canonical home prefix"
        );

        // 2. Capture Codex report under `alias_home`, rename the alias away, then
        //    verify `preview_surface_with_delta` issues ZERO OS path probes and
        //    preserves exact token totals for empty & non-empty deltas (`CODEX-W8-W3-5`).
        central_repo::set_test_home_dir_override(Some(alias_home.clone()));
        let store = SkillStore::new(&scratch.path().join("preview-zero-fs.db")).unwrap();
        write_skill(
            &real_home.join(".codex").join("skills").join("alpha"),
            "alpha",
            "alpha desc",
            "",
        );

        let base = evaluate_surface(
            &store,
            "codex",
            &EffectiveLoadOptions {
                project_id: None,
                include_vendor_tiers: false,
            },
        )
        .unwrap();
        assert!(base.display_compaction.is_some());
        assert!(base.budget.total_tokens > 0);

        // Rename the temporary home junction alias AFTER capturing `base`.
        fs::rename(&alias_home, &moved_alias_home).unwrap();

        let empty_log = skill_identity::FsAccessLogGuard::start();
        let empty_delta = preview_surface_with_delta(
            &base,
            &EffectiveLoadSimulationInput {
                additions: Vec::new(),
                removals: Vec::new(),
            },
        )
        .unwrap();
        let empty_probes = empty_log.snapshot();

        assert!(
            empty_probes.is_empty(),
            "empty preview_surface_with_delta must issue 0 OS probes, got: {empty_probes:?}"
        );
        assert_eq!(empty_delta.before_tokens, empty_delta.after_tokens);
        assert_eq!(empty_delta.token_delta, 0);
        assert!(empty_delta.newly_active.is_empty());
        assert!(empty_delta.newly_shadowed.is_empty());
        assert!(empty_delta.newly_unshadowed.is_empty());

        let add_log = skill_identity::FsAccessLogGuard::start();
        let add_delta = preview_surface_with_delta(
            &base,
            &EffectiveLoadSimulationInput {
                additions: vec![SimulatedSkillAddition {
                    target_id: Some("global:codex".to_string()),
                    root_path: None,
                    skill_id: Some("sk-beta".to_string()),
                    slug: "beta".to_string(),
                    frontmatter_name: Some("beta".to_string()),
                    description_len: 20,
                    disable_model_invocation: false,
                }],
                removals: Vec::new(),
            },
        )
        .unwrap();
        let add_probes = add_log.snapshot();

        assert!(
            add_probes.is_empty(),
            "non-empty preview_surface_with_delta must issue 0 OS probes, got: {add_probes:?}"
        );
        assert_eq!(add_delta.newly_active.len(), 1);
        assert!(add_delta.token_delta > 0);
    }

    #[test]
    fn w3_r1_foreign_real_dir_suppresses_relink_and_compare_effective_skill_paths_works_non_waking() {
        let scratch = central_repo::Scratch::new();
        let home = scratch.path().join("home-compare");
        let claude_skills = home.join(".claude").join("skills");
        fs::create_dir_all(&claude_skills).unwrap();
        fs::create_dir_all(central_repo::skills_dir()).unwrap();
        central_repo::set_test_home_dir_override(Some(home.clone()));

        let store = SkillStore::new(&scratch.path().join("compare.db")).unwrap();
        let central_a = central_repo::skills_dir().join("real-occ");
        write_skill(&central_a, "real-occ", "central version", "");
        let skill_rec = crate::core::skill_store::SkillRecord {
            id: "sk-real-occ".to_string(),
            name: "real-occ".to_string(),
            description: Some("central version".to_string()),
            source_type: "local".to_string(),
            source_ref: None,
            source_ref_resolved: None,
            source_subpath: None,
            source_branch: None,
            source_revision: None,
            remote_revision: None,
            central_path: central_a.to_string_lossy().to_string(),
            content_hash: None,
            enabled: true,
            created_at: 1,
            updated_at: 1,
            status: "ok".to_string(),
            update_status: "local_only".to_string(),
            last_checked_at: None,
            last_check_error: None,
        };
        store.insert_skill(&skill_rec).unwrap();

        // Replace symlink deployment with a REAL directory -> must emit ForgetDeploymentDbOnly, NOT RelinkDeployment!
        store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: "global:claude_code".to_string(),
                kind: TargetKind::GlobalAgent,
                agent_key: "claude_code".to_string(),
                instance_key: None,
                project_id: None,
                display_name: "Claude Code".to_string(),
                skills_dir: claude_skills.to_string_lossy().to_string(),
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
        let real_slot = claude_skills.join("real-occ");
        write_skill(&real_slot, "real-occ", "local real dir", "");
        store
            .upsert_deployment(&DeploymentRecord {
                id: "dep-real-occ".to_string(),
                skill_id: skill_rec.id.clone(),
                target_id: "global:claude_code".to_string(),
                relative_path: "real-occ".to_string(),
                target_path: real_slot.to_string_lossy().to_string(),
                mode: "symlink".to_string(),
                enabled: true,
                status: "ok".to_string(),
                synced_at: Some(1),
                last_error: None,
                source_hash: None,
                deployed_tree_oid: None,
            })
            .unwrap();

        let report = evaluate_surface(
            &store,
            "claude_code",
            &EffectiveLoadOptions {
                project_id: None,
                include_vendor_tiers: false,
            },
        )
        .unwrap();
        let entry = report
            .entries
            .iter()
            .find(|e| e.slug == "real-occ")
            .expect("real-occ entry");
        assert!(entry.is_foreign_replaced);
        assert!(entry.remediations.iter().any(|h| matches!(
            h,
            EffectiveLoadActionHint::ForgetDeploymentDbOnly { deployment_id, .. }
                if deployment_id == "dep-real-occ"
        )));
        assert!(
            !entry
                .remediations
                .iter()
                .any(|h| matches!(h, EffectiveLoadActionHint::RelinkDeployment { .. })),
            "real directory occupant must NOT advertise RelinkDeployment: {:?}",
            entry.remediations
        );

        // Compare identical vs differing vs offline SKILL.md paths cleanly.
        let copy_same = scratch.path().join("copy-same");
        write_skill(&copy_same, "real-occ", "central version", "");
        let same_res = compare_effective_skill_paths(
            &central_a.to_string_lossy(),
            &copy_same.to_string_lossy(),
        )
        .unwrap();
        assert!(same_res.left_exists && same_res.right_exists);
        assert!(same_res.identical_content);
        assert_eq!(same_res.left_name.as_deref(), Some("real-occ"));

        let diff_res = compare_effective_skill_paths(
            &central_a.to_string_lossy(),
            &real_slot.to_string_lossy(),
        )
        .unwrap();
        assert!(!diff_res.identical_content);
        assert!(diff_res.left_excerpt.as_deref().unwrap().contains("central version"));
        assert!(diff_res.right_excerpt.as_deref().unwrap().contains("local real dir"));

        let offline_path = scratch.path().join("offline-compare");
        fs::create_dir_all(&offline_path).unwrap();
        let _offline = skill_identity::OfflineRootGuard::new(vec![offline_path.clone()]);
        let fs_log = skill_identity::FsAccessLogGuard::start();
        let offline_res = compare_effective_skill_paths(
            &central_a.to_string_lossy(),
            &offline_path.to_string_lossy(),
        )
        .unwrap();
        let probed = fs_log.snapshot();
        assert!(!offline_res.right_exists);
        assert_eq!(offline_res.comparison_status, "incomplete");
        assert!(offline_res.warning.is_some());
        assert!(
            !probed.iter().any(|p| p.starts_with(&offline_path)),
            "compare_effective_skill_paths must not probe offline root: {probed:?}"
        );
    }

    #[test]
    fn w3_r2_posix_literal_backslash_does_not_alias_slash_components() {
        // POSIX (`is_windows = false`): `\` is a literal filename character, never a separator,
        // and `\\?\` is NOT stripped.
        assert_eq!(
            strip_exact_codepoint_root_prefix_for_os(
                r"/tmp/a\b/root/skill",
                "/tmp/a/b/root",
                false
            ),
            None,
            "POSIX path with literal backslash component must NOT match slash-separated root"
        );
        assert!(!paths_lexically_exact_same_for_os(
            r"/tmp/a\b/root/skill",
            "/tmp/a/b/root/skill",
            false
        ));
        assert!(!paths_lexically_exact_same_for_os(
            r"\\?\tmp/root/skill",
            "tmp/root/skill",
            false
        ));
        assert_eq!(
            strip_exact_codepoint_root_prefix_for_os("/tmp/a/b/root/skill", "/tmp/a/b/root", false),
            Some("skill")
        );
        assert_eq!(
            strip_exact_codepoint_root_prefix_for_os(
                r"/tmp/a\b/root/skill",
                r"/tmp/a\b/root",
                false
            ),
            Some("skill")
        );

        // Windows (`is_windows = true`): `/` and `\` are interchangeable, `\\?\` is stripped,
        // and case/Kelvin sign (`K` vs `K`) are NEVER folded.
        assert_eq!(
            strip_exact_codepoint_root_prefix_for_os(
                r"\\?\C:\Users\dev\root\skill",
                "C:/Users/dev/root",
                true
            ),
            Some("skill")
        );
        assert_eq!(
            strip_exact_codepoint_root_prefix_for_os(
                r"C:\Users\dev\Key\skill",
                r"C:\Users\dev\Key",
                true
            ),
            None,
            "Windows helper must never fold Kelvin sign U+212A to ASCII K"
        );
        assert!(paths_lexically_exact_same_for_os(
            r"\\?\C:\Users\dev\root\skill",
            "C:/Users/dev/root/skill",
            true
        ));

        // Relative-path normalizer & alias fast-path suffix matcher (`CODEX-W8-W3-3`):
        // on POSIX, direct child `a\b` stays `a\b` and NEVER matches nested `a/b`.
        assert_eq!(normalize_relative_path_for_os(r"a\b", false), r"a\b");
        assert_eq!(normalize_relative_path_for_os("a/b", false), "a/b");
        assert_eq!(normalize_relative_path_for_os(r"dir/a\b", false), r"dir/a\b");
        assert_eq!(normalize_relative_path_for_os(r"a\b", true), "a/b");
        assert_eq!(normalize_relative_path_cow_for_os(r"a\b", false).as_ref(), r"a\b");

        let posix_aliases = vec!["/alias/root".to_string()];
        assert!(
            !matches_entry_exact_for_os(
                "/real/root",
                &posix_aliases,
                Path::new(r"/real/root/a\b"),
                Path::new("/alias/root/a/b"),
                false
            ),
            "POSIX direct child `a\\b` must NEVER match nested stored `/alias/root/a/b`"
        );
        assert!(
            !matches_entry_exact_for_os(
                "/real/root",
                &posix_aliases,
                Path::new("/real/root/a/b"),
                Path::new(r"/alias/root/a\b"),
                false
            ),
            "POSIX nested child `a/b` must NEVER match literal stored `/alias/root/a\\b`"
        );
        assert!(matches_entry_exact_for_os(
            "/real/root",
            &posix_aliases,
            Path::new(r"/real/root/a\b"),
            Path::new(r"/alias/root/a\b"),
            false
        ));
        assert!(matches_entry_exact_for_os(
            "/real/root",
            &posix_aliases,
            Path::new("/real/root/a/b"),
            Path::new("/alias/root/a/b"),
            false
        ));
    }

    #[cfg_attr(not(unix), allow(dead_code))]
    fn assert_posix_literal_backslash_vs_nested_deployment(
        scratch: &Scratch,
        alias_root: &Path,
    ) {
        clear_frontmatter_cache();
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();

        let central_dir = scratch.path().join("central-nested");
        write_skill(&central_dir, "nested-slash-skill", "nested skill a/b", "");
        insert_skill(&store, "sk-nested-ab", "nested-slash-skill", &central_dir);

        insert_target(
            &store,
            "global:codex",
            TargetKind::GlobalAgent,
            "codex",
            None,
            None,
            alias_root,
            true,
        );
        insert_deployment(
            &store,
            "dep-nested-ab",
            "sk-nested-ab",
            "global:codex",
            "a/b",
            &alias_root.join("a").join("b"),
            "copy",
        );

        let report = evaluate_surface(
            &store,
            "codex",
            &EffectiveLoadOptions {
                project_id: None,
                include_vendor_tiers: false,
            },
        )
        .unwrap();

        let literal_entry = report
            .entries
            .iter()
            .find(|e| e.frontmatter_name == "literal-backslash-skill")
            .expect("literal a\\b skill discovered");
        assert_eq!(literal_entry.relative_path, r"a\b");
        assert!(
            literal_entry.deployment_id.is_none(),
            "literal a\\b skill must NOT match nested a/b deployment: {literal_entry:?}"
        );

        let nested_entry = report
            .entries
            .iter()
            .find(|e| e.frontmatter_name == "nested-slash-skill")
            .expect("nested a/b skill discovered");
        assert_eq!(nested_entry.relative_path, "a/b");
        assert_eq!(nested_entry.deployment_id.as_deref(), Some("dep-nested-ab"));
    }

    #[cfg(unix)]
    #[test]
    fn w3_r3_posix_literal_backslash_child_does_not_match_nested_deployment_under_aliased_root() {
        let scratch = Scratch::new();
        let real_root = scratch.path().join("real-codex-skills");
        let alias_root = scratch.path().join("alias-codex-skills");
        let literal_child = real_root.join(r"a\b");
        let nested_child = real_root.join("a").join("b");
        fs::create_dir_all(&literal_child).unwrap();
        fs::create_dir_all(&nested_child).unwrap();
        std::os::unix::fs::symlink(&real_root, &alias_root).unwrap();

        write_skill(
            &literal_child,
            "literal-backslash-skill",
            "direct child with backslash",
            "",
        );
        write_skill(&nested_child, "nested-slash-skill", "nested skill a/b", "");

        assert_posix_literal_backslash_vs_nested_deployment(&scratch, &alias_root);
    }

    #[test]
    fn w3_r2_compare_effective_skill_paths_tri_state_and_single_bounded_read() {
        let scratch = central_repo::Scratch::new();
        let left_big = scratch.path().join("big-left");
        let right_big = scratch.path().join("big-right");
        let diff_big = scratch.path().join("big-diff");
        let small_same_a = scratch.path().join("small-a");
        let small_same_b = scratch.path().join("small-b");
        for d in [&left_big, &right_big, &diff_big, &small_same_a, &small_same_b] {
            fs::create_dir_all(d).unwrap();
        }

        // Two byte-identical 257 KiB SKILL.md files -> comparison_status == "incomplete" (NOT "different").
        let header = "---\nname: giant-skill\ndescription: huge guide\n---\n";
        let padding = "x".repeat(257 * 1024);
        let big_body = format!("{header}{padding}");
        fs::write(left_big.join("SKILL.md"), &big_body).unwrap();
        fs::write(right_big.join("SKILL.md"), &big_body).unwrap();

        let big_identical = compare_effective_skill_paths(
            &left_big.to_string_lossy(),
            &right_big.to_string_lossy(),
        )
        .unwrap();
        assert!(big_identical.left_exists && big_identical.right_exists);
        assert!(!big_identical.identical_content);
        assert_eq!(big_identical.comparison_status, "incomplete");
        assert_eq!(big_identical.left_name.as_deref(), Some("giant-skill"));
        assert_eq!(big_identical.right_name.as_deref(), Some("giant-skill"));
        assert!(big_identical.warning.is_some());

        // Two 257 KiB files that already differ in the first 256 KiB -> "different".
        let diff_body = format!("---\nname: giant-skill-alt\ndescription: huge guide\n---\n{padding}");
        fs::write(diff_big.join("SKILL.md"), &diff_body).unwrap();
        let big_diff = compare_effective_skill_paths(
            &left_big.to_string_lossy(),
            &diff_big.to_string_lossy(),
        )
        .unwrap();
        assert!(!big_diff.identical_content);
        assert_eq!(big_diff.comparison_status, "different");

        // Small identical files -> "identical".
        fs::write(small_same_a.join("SKILL.md"), header).unwrap();
        fs::write(small_same_b.join("SKILL.md"), header).unwrap();
        let small_eq = compare_effective_skill_paths(
            &small_same_a.to_string_lossy(),
            &small_same_b.to_string_lossy(),
        )
        .unwrap();
        assert!(small_eq.identical_content);
        assert_eq!(small_eq.comparison_status, "identical");
        assert!(small_eq.warning.is_none());

        // Missing file -> "incomplete".
        let missing = compare_effective_skill_paths(
            &small_same_a.to_string_lossy(),
            &scratch.path().join("does-not-exist").to_string_lossy(),
        )
        .unwrap();
        assert!(!missing.identical_content);
        assert_eq!(missing.comparison_status, "incomplete");
    }

    #[cfg(windows)]
    #[test]
    fn win83_aliased_home_compact_display_path_and_token_parity() {
        let scratch = Scratch::new();
        clear_frontmatter_cache();

        let long_base = scratch.path().join("runneradmin_long_home");
        fs::create_dir_all(&long_base).unwrap();
        let Some(short_base) = skill_identity::windows_short_path_for_test(&long_base) else {
            eprintln!(
                "[win83] volume has 8dot3name disabled for {}; skipping live 8.3 probe",
                long_base.display()
            );
            return;
        };
        assert!(
            short_base.to_string_lossy().contains('~'),
            "expected 8.3 short path containing '~', got {}",
            short_base.display()
        );

        let real_home = short_base.join("real-home");
        let alias_home = short_base.join("alias-home");
        fs::create_dir_all(&real_home).unwrap();
        if std::os::windows::fs::symlink_dir(&real_home, &alias_home).is_err() {
            junction::create(&real_home, &alias_home).unwrap();
        }
        central_repo::set_test_home_dir_override(Some(alias_home.clone()));

        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();

        // 1. Home-relative Codex skill discovered through `short_base\alias-home -> real-home`.
        let home_skill_dir = real_home.join(".codex").join("skills").join("unicode-日本語");
        write_skill(&home_skill_dir, "unicode-日本語", "Ignored description", "");
        let canon_home_skill = dunce::canonicalize(&home_skill_dir).unwrap();
        assert_eq!(
            compact_display_path(&canon_home_skill.to_string_lossy(), Some(&alias_home), None),
            "~/.codex/skills/unicode-日本語"
        );

        let home_report = evaluate_surface(
            &store,
            "codex",
            &EffectiveLoadOptions {
                project_id: None,
                include_vendor_tiers: false,
            },
        )
        .unwrap();
        let home_entry = home_report
            .entries
            .iter()
            .find(|e| e.frontmatter_name == "unicode-日本語")
            .expect("home unicode-日本語 entry");
        let expected_home_compact = agent_surfaces::estimate_entry_listing_tokens(
            PromptListingFormat::CompactNamePath,
            "unicode-日本語",
            "Ignored description",
            "~/.codex/skills/unicode-日本語",
        );
        assert_eq!(expected_home_compact, 12);
        assert_eq!(home_entry.estimated_tokens, expected_home_compact);

        // 2. Project-relative Codex skill whose registered `project.path` is also under `short_base`.
        let real_proj = short_base.join("real-proj");
        let alias_proj = short_base.join("alias-proj");
        fs::create_dir_all(&real_proj).unwrap();
        if std::os::windows::fs::symlink_dir(&real_proj, &alias_proj).is_err() {
            junction::create(&real_proj, &alias_proj).unwrap();
        }
        let proj_skill_dir = real_proj.join(".agents").join("skills").join("unicode-日本語");
        write_skill(&proj_skill_dir, "unicode-日本語", "Ignored description", "");
        store
            .insert_project(&ProjectRecord {
                id: "proj-win83-alias-parity".to_string(),
                name: "alias-proj".to_string(),
                path: alias_proj.to_string_lossy().to_string(),
                disabled_path: None,
                workspace_type: "project".to_string(),
                linked_agent_key: None,
                linked_agent_name: None,
                sort_order: 0,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();

        let proj_report = evaluate_surface(
            &store,
            "codex",
            &EffectiveLoadOptions {
                project_id: Some("proj-win83-alias-parity".to_string()),
                include_vendor_tiers: false,
            },
        )
        .unwrap();
        let proj_entry = proj_report
            .entries
            .iter()
            .find(|e| {
                e.frontmatter_name == "unicode-日本語"
                    && e.source_root_label.starts_with("Project")
            })
            .expect("project unicode-日本語 entry");
        let expected_proj_compact = agent_surfaces::estimate_entry_listing_tokens(
            PromptListingFormat::CompactNamePath,
            "unicode-日本語",
            "Ignored description",
            ".agents/skills/unicode-日本語",
        );
        assert_eq!(expected_proj_compact, 12);
        assert_eq!(proj_entry.estimated_tokens, expected_proj_compact);

        let delta = preview_surface_with_delta(
            &proj_report,
            &EffectiveLoadSimulationInput::default(),
        )
        .unwrap();
        assert_eq!(delta.token_delta, 0);
        assert_eq!(delta.after_tokens, proj_report.budget.total_tokens);
    }

    #[cfg(windows)]
    #[test]
    fn win83_aliased_home_warm_150_skills_is_fast_and_bounded_accesses() {
        let scratch = Scratch::new();
        clear_frontmatter_cache();

        let long_base = scratch.path().join("runneradmin_long_home");
        fs::create_dir_all(&long_base).unwrap();
        let Some(short_base) = skill_identity::windows_short_path_for_test(&long_base) else {
            eprintln!(
                "[win83] volume has 8dot3name disabled for {}; skipping live 8.3 probe",
                long_base.display()
            );
            return;
        };

        let real_home = short_base.join("real-home");
        let alias_home = short_base.join("alias-home");
        fs::create_dir_all(&real_home).unwrap();
        if std::os::windows::fs::symlink_dir(&real_home, &alias_home).is_err() {
            junction::create(&real_home, &alias_home).unwrap();
        }
        central_repo::set_test_home_dir_override(Some(alias_home.clone()));
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();

        let central = central_repo::skills_dir();
        let alias_gemini_dir = alias_home.join(".gemini").join("skills");
        fs::create_dir_all(&alias_gemini_dir).unwrap();
        let tid = global_target_id("gemini_cli");
        insert_target(
            &store,
            &tid,
            TargetKind::GlobalAgent,
            "gemini_cli",
            None,
            None,
            &alias_gemini_dir,
            false,
        );

        for idx in 0..150usize {
            let slug = format!("skill-{idx:03}");
            let entry_dir = alias_gemini_dir.join(&slug);
            write_skill(
                &entry_dir,
                &slug,
                &format!("Win83 aliased home warm benchmark skill {idx:03}"),
                "",
            );
            if idx % 3 == 0 {
                let cdir = central.join(&slug);
                write_skill(&cdir, &slug, "Central copy", "");
                let sid = format!("sk-win83-{idx:03}");
                insert_skill(&store, &sid, &slug, &cdir);
                insert_deployment(
                    &store,
                    &format!("dep-win83-{idx:03}"),
                    &sid,
                    &tid,
                    &slug,
                    &entry_dir,
                    "copy",
                );
            }
            insert_target_entry(
                &store,
                &format!("te-win83-{idx:03}"),
                &tid,
                &slug,
                &entry_dir,
                OwnershipClass::AgentAuthored,
            );
        }

        let cold =
            evaluate_surface(&store, "gemini_cli", &EffectiveLoadOptions::default()).unwrap();
        assert_eq!(cold.counts.active_visible, 150);

        let mut warm = {
            let access_log = skill_identity::FsAccessLogGuard::start();
            let first_warm =
                evaluate_surface(&store, "gemini_cli", &EffectiveLoadOptions::default()).unwrap();
            let warm_accesses = access_log.snapshot();
            assert!(
                warm_accesses.len() <= 32,
                "win83 aliased-home warm 150-skill pass must not re-walk per-skill ancestors; got {} accesses (sample={:?})",
                warm_accesses.len(),
                &warm_accesses[..warm_accesses.len().min(20)]
            );
            first_warm
        };

        let mut min_warm = std::time::Duration::MAX;
        for _ in 0..50 {
            let start = std::time::Instant::now();
            let report =
                evaluate_surface(&store, "gemini_cli", &EffectiveLoadOptions::default()).unwrap();
            let elapsed = start.elapsed();
            if elapsed < min_warm {
                min_warm = elapsed;
            }
            warm = report;
        }

        eprintln!(
            "[win83_aliased_home_150_skills] min_warm={:.3}ms entries={}",
            min_warm.as_secs_f64() * 1000.0,
            warm.entries.len()
        );

        assert_eq!(warm.counts, cold.counts);
        assert_eq!(warm.budget, cold.budget);
        assert_eq!(
            warm.entries.iter().filter(|e| e.deployment_id.is_some()).count(),
            50
        );
        assert_eq!(
            warm.entries.iter().filter(|e| e.target_entry_id.is_some()).count(),
            150
        );
        assert!(
            min_warm < std::time::Duration::from_millis(25),
            "win83 aliased-home warm 150-skill evaluation took {:.3}ms (expected <25ms)",
            min_warm.as_secs_f64() * 1000.0
        );

        write_skill(
            &alias_gemini_dir.join("skill-017"),
            "skill-017",
            "Significantly longer updated description to prove immediate cache invalidation through 8.3 aliased home",
            "",
        );
        let after_edit =
            evaluate_surface(&store, "gemini_cli", &EffectiveLoadOptions::default()).unwrap();
        assert!(after_edit.budget.total_tokens > warm.budget.total_tokens);
    }

    #[cfg(windows)]
    #[test]
    fn win83_compare_effective_skill_paths_rejects_interior_nul_without_probes() {
        let scratch = Scratch::new();
        let long_skill = scratch.path().join("runneradmin_compare_skill");
        let tilde_skill = scratch.path().join("my~compare-skill");
        fs::create_dir_all(&long_skill).unwrap();
        fs::create_dir_all(&tilde_skill).unwrap();
        write_skill(&long_skill, "runneradmin-skill", "Valid skill", "");
        write_skill(&tilde_skill, "tilde-skill", "Valid tilde skill", "");

        let short_skill =
            skill_identity::windows_short_path_for_test(&long_skill).unwrap_or_else(|| long_skill.clone());
        let bad_short = format!("{}\0suffix", short_skill.display());
        let bad_tilde = format!("{}\0suffix", tilde_skill.display());

        let fs_log = skill_identity::FsAccessLogGuard::start();
        let compared = compare_effective_skill_paths(&bad_short, &bad_tilde).unwrap();
        let probed = fs_log.snapshot();

        assert!(
            !compared.left_exists && !compared.right_exists,
            "interior NUL paths must not resolve to existing skill directories: {compared:?}"
        );
        assert!(!compared.identical_content);
        assert_eq!(compared.comparison_status, "incomplete");
        assert!(
            compared
                .warning
                .as_deref()
                .is_some_and(|w| w.to_ascii_lowercase().contains("nul")),
            "expected NUL invalid-input warning, got {:?}",
            compared.warning
        );
        assert!(
            probed.is_empty(),
            "compare_effective_skill_paths must issue 0 FS probes on interior NUL paths: {probed:?}"
        );
    }

    #[test]
    fn w2_effective_load_populates_preset_provenance_and_ad_hoc_on_active_and_shadowed_entries() {
        let scratch = Scratch::new();
        clear_frontmatter_cache();
        let home = scratch.path().join("home");
        let shared_dir = home.join(".agents").join("skills");
        let gemini_dir = home.join(".gemini").join("skills");
        fs::create_dir_all(&shared_dir).unwrap();
        fs::create_dir_all(&gemini_dir).unwrap();
        fs::create_dir_all(central_repo::skills_dir()).unwrap();

        let store = SkillStore::new(&central_repo::db_path()).unwrap();
        store.set_setting("sync_mode", "copy").unwrap();
        store.set_setting("disabled_tools", "[]").unwrap();

        // Register shared:user_agents (rank 0) and global:gemini_cli (rank 1).
        insert_target(
            &store,
            SHARED_USER_AGENTS_TARGET_ID,
            TargetKind::SharedDir,
            "shared_agents",
            None,
            None,
            &shared_dir,
            false,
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

        // Create 3 skills: s-bound (in preset), s-shadow (in both roots), s-adhoc (deployed outside preset).
        for sid in ["s-bound", "s-shadow", "s-adhoc"] {
            let dir = central_repo::skills_dir().join(sid);
            fs::create_dir_all(&dir).unwrap();
            write_skill(&dir, sid, &format!("Skill {sid}"), "");
            store
                .insert_skill(&crate::core::skill_store::SkillRecord {
                    id: sid.into(),
                    name: sid.into(),
                    description: Some(format!("Skill {sid}")),
                    source_type: "local".into(),
                    source_ref: None,
                    source_ref_resolved: None,
                    source_subpath: None,
                    source_branch: None,
                    source_revision: None,
                    remote_revision: None,
                    central_path: dir.to_string_lossy().to_string(),
                    content_hash: crate::core::content_hash::hash_directory(&dir).ok(),
                    enabled: true,
                    created_at: 1,
                    updated_at: 1,
                    status: "ok".into(),
                    update_status: "local_only".into(),
                    last_checked_at: None,
                    last_check_error: None,
                })
                .unwrap();
        }
        store
            .insert_scenario(&crate::core::skill_store::ScenarioRecord {
                id: "p-core".into(),
                name: "Core Pack".into(),
                description: None,
                icon: None,
                sort_order: 0,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();
        store
            .insert_scenario(&crate::core::skill_store::ScenarioRecord {
                id: "p-eng".into(),
                name: "Eng Stack".into(),
                description: None,
                icon: None,
                sort_order: 1,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();
        store.add_skill_to_scenario("p-core", "s-bound").unwrap();
        store.add_skill_to_scenario("p-eng", "s-shadow").unwrap();
        crate::core::preset_composition::add_preset_include(&store, "p-eng", "p-core").unwrap();

        // Bind p-eng to global:gemini_cli (so s-bound is inherited via p-core and s-shadow is direct).
        crate::core::preset_bindings::bind_preset_to_target(&store, &gemini_tid, "p-eng").unwrap();
        // Deploy s-bound, s-shadow, and s-adhoc to global:gemini_cli; also deploy s-shadow to shared:user_agents
        // so global:gemini_cli's s-shadow is SHADOWED!
        for sid in ["s-bound", "s-shadow", "s-adhoc"] {
            crate::core::target_deploy::deploy_skill_to_target(
                &store,
                sid,
                &gemini_tid,
                crate::core::target_deploy::TargetDeployOptions::default(),
            )
            .unwrap();
        }
        crate::core::target_deploy::deploy_skill_to_target(
            &store,
            "s-shadow",
            SHARED_USER_AGENTS_TARGET_ID,
            crate::core::target_deploy::TargetDeployOptions::default(),
        )
        .unwrap();

        let report = evaluate_surface(&store, "gemini_cli", &EffectiveLoadOptions::default()).unwrap();

        // Active entry `s-bound` on bound `global:gemini_cli` carries provenance `["Eng Stack"]`.
        let bound_entry = report
            .entries
            .iter()
            .find(|e| e.skill_id.as_deref() == Some("s-bound") && e.target_id.as_deref() == Some(&gemini_tid))
            .expect("s-bound entry");
        assert_eq!(bound_entry.status, EffectiveEntryStatus::Active);
        assert_eq!(bound_entry.bound_preset_ids, vec!["p-eng"]);
        assert_eq!(bound_entry.preset_provenance, vec!["Eng Stack"]);
        assert!(!bound_entry.is_ad_hoc_on_bound_target);

        // Shadowed entry `s-shadow` on bound `global:gemini_cli` ALSO carries provenance `["Eng Stack"]`!
        let shadowed_entry = report
            .entries
            .iter()
            .find(|e| e.skill_id.as_deref() == Some("s-shadow") && e.target_id.as_deref() == Some(&gemini_tid))
            .expect("shadowed s-shadow entry");
        assert_eq!(shadowed_entry.status, EffectiveEntryStatus::Shadowed);
        assert_eq!(shadowed_entry.bound_preset_ids, vec!["p-eng"]);
        assert_eq!(shadowed_entry.preset_provenance, vec!["Eng Stack"]);
        assert!(!shadowed_entry.is_ad_hoc_on_bound_target);

        // Ad-hoc entry `s-adhoc` on bound `global:gemini_cli` is flagged `is_ad_hoc_on_bound_target == true`!
        let adhoc_entry = report
            .entries
            .iter()
            .find(|e| e.skill_id.as_deref() == Some("s-adhoc") && e.target_id.as_deref() == Some(&gemini_tid))
            .expect("s-adhoc entry");
        assert!(adhoc_entry.preset_provenance.is_empty());
        assert!(adhoc_entry.bound_preset_ids.is_empty());
        assert!(adhoc_entry.is_ad_hoc_on_bound_target);

        // Active entry `s-shadow` on UNBOUND `shared:user_agents` has empty provenance & `is_ad_hoc == false`.
        let unbound_entry = report
            .entries
            .iter()
            .find(|e| {
                e.skill_id.as_deref() == Some("s-shadow")
                    && e.target_id.as_deref() == Some(SHARED_USER_AGENTS_TARGET_ID)
            })
            .expect("unbound shared s-shadow entry");
        assert!(unbound_entry.preset_provenance.is_empty());
        assert!(!unbound_entry.is_ad_hoc_on_bound_target);
    }

    #[test]
    fn w2_r1_effective_load_ad_hoc_parity_on_dormant_exclusion_and_broken_foreign() {
        let scratch = Scratch::new();
        clear_frontmatter_cache();
        let home = scratch.path().join("home");
        let shared_dir = home.join(".agents").join("skills");
        let gemini_dir = home.join(".gemini").join("skills");
        fs::create_dir_all(&shared_dir).unwrap();
        fs::create_dir_all(&gemini_dir).unwrap();
        fs::create_dir_all(central_repo::skills_dir()).unwrap();

        let store = SkillStore::new(&central_repo::db_path()).unwrap();
        store.set_setting("sync_mode", "copy").unwrap();
        store.set_setting("disabled_tools", "[]").unwrap();

        insert_target(
            &store,
            SHARED_USER_AGENTS_TARGET_ID,
            TargetKind::SharedDir,
            "shared_agents",
            None,
            None,
            &shared_dir,
            false,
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

        for sid in ["s-keep", "s-excl", "s-foreign", "s-broken"] {
            let dir = central_repo::skills_dir().join(sid);
            fs::create_dir_all(&dir).unwrap();
            write_skill(&dir, sid, &format!("Skill {sid}"), "");
            store
                .insert_skill(&crate::core::skill_store::SkillRecord {
                    id: sid.into(),
                    name: sid.into(),
                    description: Some(format!("Skill {sid}")),
                    source_type: "local".into(),
                    source_ref: None,
                    source_ref_resolved: None,
                    source_subpath: None,
                    source_branch: None,
                    source_revision: None,
                    remote_revision: None,
                    central_path: dir.to_string_lossy().to_string(),
                    content_hash: crate::core::content_hash::hash_directory(&dir).ok(),
                    enabled: true,
                    created_at: 1,
                    updated_at: 1,
                    status: "ok".into(),
                    update_status: "local_only".into(),
                    last_checked_at: None,
                    last_check_error: None,
                })
                .unwrap();
        }

        // Preset `p-main` initially owns `s-keep` + `s-excl`.
        store
            .insert_scenario(&crate::core::skill_store::ScenarioRecord {
                id: "p-main".into(),
                name: "Main".into(),
                description: None,
                icon: None,
                sort_order: 0,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();
        store.add_skill_to_scenario("p-main", "s-keep").unwrap();
        store.add_skill_to_scenario("p-main", "s-excl").unwrap();

        // Bind `p-main` to BOTH `shared:user_agents` (rank 0, active) and
        // `global:gemini_cli` (rank 1, shadowed), and exclude `s-excl` on BOTH.
        for tid in [SHARED_USER_AGENTS_TARGET_ID, gemini_tid.as_str()] {
            crate::core::preset_bindings::bind_preset_to_target(&store, tid, "p-main").unwrap();
            crate::core::preset_bindings::set_target_skill_exclusion(
                &store,
                tid,
                "s-excl",
                true,
                Some("excluded while in preset"),
            )
            .unwrap();
        }

        // Deploy `s-keep` + `s-excl` to BOTH roots so `s-excl` has an Active
        // entry on `shared` and a Shadowed entry on `gemini_cli`.
        for tid in [SHARED_USER_AGENTS_TARGET_ID, gemini_tid.as_str()] {
            for sid in ["s-keep", "s-excl"] {
                crate::core::target_deploy::deploy_skill_to_target(
                    &store,
                    sid,
                    tid,
                    crate::core::target_deploy::TargetDeployOptions::default(),
                )
                .unwrap();
            }
        }

        // Deploy `s-foreign` to `gemini_cli` and replace its directory with a
        // foreign symlink/junction pointing outside central skills_dir!
        let foreign_outside = scratch.path().join("outside-foreign-skill");
        fs::create_dir_all(&foreign_outside).unwrap();
        write_skill(&foreign_outside, "s-foreign", "Outside foreign", "");
        crate::core::target_deploy::deploy_skill_to_target(
            &store,
            "s-foreign",
            &gemini_tid,
            crate::core::target_deploy::TargetDeployOptions::default(),
        )
        .unwrap();
        let foreign_slot = gemini_dir.join("s-foreign");
        fs::remove_dir_all(&foreign_slot).unwrap();
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_dir(&foreign_outside, &foreign_slot).is_err() {
                junction::create(&foreign_outside, &foreign_slot).unwrap();
            }
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&foreign_outside, &foreign_slot).unwrap();
        }

        // Deploy `s-broken` to `gemini_cli` and replace it with a dangling symlink!
        let dangling_target = scratch.path().join("nonexistent-broken-target");
        crate::core::target_deploy::deploy_skill_to_target(
            &store,
            "s-broken",
            &gemini_tid,
            crate::core::target_deploy::TargetDeployOptions::default(),
        )
        .unwrap();
        let broken_slot = gemini_dir.join("s-broken");
        fs::remove_dir_all(&broken_slot).unwrap();
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_dir(&dangling_target, &broken_slot).is_err() {
                junction::create(&dangling_target, &broken_slot).unwrap();
            }
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&dangling_target, &broken_slot).unwrap();
        }

        // 1. Warm evaluation while `s-excl` is an ACTIVE exclusion: `is_ad_hoc == false`
        //    on both active & shadowed `s-excl`, AND `false` on foreign/broken slots.
        let before = evaluate_surface(&store, "gemini_cli", &EffectiveLoadOptions::default()).unwrap();
        for tid in [SHARED_USER_AGENTS_TARGET_ID, gemini_tid.as_str()] {
            let entry = before
                .entries
                .iter()
                .find(|e| e.skill_id.as_deref() == Some("s-excl") && e.target_id.as_deref() == Some(tid))
                .expect("s-excl entry before");
            assert!(
                !entry.is_ad_hoc_on_bound_target,
                "active exclusion on {tid} must not be marked ad-hoc"
            );
        }
        let foreign_entry = before
            .entries
            .iter()
            .find(|e| e.target_id.as_deref() == Some(&gemini_tid) && e.slug == "s-foreign")
            .expect("s-foreign entry");
        assert!(foreign_entry.is_foreign_replaced);
        assert!(
            !foreign_entry.is_ad_hoc_on_bound_target,
            "foreign_replaced entry must not be marked ad-hoc"
        );
        if let Some(broken_entry) = before
            .entries
            .iter()
            .find(|e| e.target_id.as_deref() == Some(&gemini_tid) && e.slug == "s-broken")
        {
            assert_eq!(broken_entry.status, EffectiveEntryStatus::BrokenLink);
            assert!(
                !broken_entry.is_ad_hoc_on_bound_target,
                "broken link entry must not be marked ad-hoc"
            );
        }

        // 2. Remove `s-excl` from `p-main` -> exclusion becomes DORMANT while
        //    targets stay bound via `s-keep`. Warm cache must invalidate and
        //    classify BOTH active (`shared`) and shadowed (`gemini_cli`) `s-excl`
        //    as `is_ad_hoc_on_bound_target == true` (matching drift!).
        store.remove_skill_from_scenario("p-main", "s-excl").unwrap();
        let after = evaluate_surface(&store, "gemini_cli", &EffectiveLoadOptions::default()).unwrap();
        let active_excl = after
            .entries
            .iter()
            .find(|e| {
                e.skill_id.as_deref() == Some("s-excl")
                    && e.target_id.as_deref() == Some(SHARED_USER_AGENTS_TARGET_ID)
            })
            .expect("active s-excl after");
        assert_eq!(active_excl.status, EffectiveEntryStatus::Active);
        assert!(
            active_excl.is_ad_hoc_on_bound_target,
            "dormant exclusion on active entry must be marked ad-hoc"
        );

        let shadowed_excl = after
            .entries
            .iter()
            .find(|e| {
                e.skill_id.as_deref() == Some("s-excl")
                    && e.target_id.as_deref() == Some(&gemini_tid)
            })
            .expect("shadowed s-excl after");
        assert_eq!(shadowed_excl.status, EffectiveEntryStatus::Shadowed);
        assert!(
            shadowed_excl.is_ad_hoc_on_bound_target,
            "dormant exclusion on shadowed entry must be marked ad-hoc"
        );
    }

    #[test]
    fn effective_load_skips_wsl_root_fail_closed_on_probe_timeout() {
        let scratch = central_repo::Scratch::new();
        let store = SkillStore::new(&scratch.path().join("db.sqlite")).unwrap();
        let _guard = hermes_profiles::scoped_test_running_wsl_probe(Some(
            hermes_profiles::WslRunningProbeResult::TimedOut(
                hermes_profiles::WSL_RUNNING_PROBE_TIMEOUT,
            ),
        ));
        let wsl_root = r"\\wsl.localhost\timeout-el-sm-a9x\home\u\.hermes\skills";
        store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: "instance:hermes:wsl:timeout-el-sm-a9x".to_string(),
                kind: TargetKind::AgentInstance,
                agent_key: "hermes".to_string(),
                instance_key: Some("wsl:timeout-el-sm-a9x".to_string()),
                project_id: None,
                display_name: "Hermes (WSL timeout-el-sm-a9x)".to_string(),
                skills_dir: wsl_root.to_string(),
                disabled_dir: None,
                recursive_scan: true,
                sync_mode_override: Some("copy".to_string()),
                auto_link_identical: false,
                discovery_source: "wsl_manual".to_string(),
                enabled: true,
                hidden: false,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();

        let report = evaluate_surface(
            &store,
            "wsl:timeout-el-sm-a9x:hermes",
            &EffectiveLoadOptions::default(),
        )
        .unwrap();
        assert!(
            !report.incomplete_roots.is_empty(),
            "timed-out WSL probe must record an incomplete_root rather than treating root as empty"
        );
        assert!(
            report
                .incomplete_roots
                .iter()
                .any(|r| r.kind == "wsl_stopped" && r.message.contains("timed out")),
            "expected wsl_stopped skip with timeout message, got: {:?}",
            report.incomplete_roots
        );
    }
}
