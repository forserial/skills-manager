//! Declarative Agent Surface read-set and context-budget catalog (`B-1`, `B-2`).
//!
//! Keeps **Write Targets** (`deployment_targets` in SQLite) cleanly separated from
//! **Agent Surfaces** (the ordered set of directories and vendor tiers a real agent
//! runtime reads). All home-relative paths are routed through
//! `target_registry::effective_home_dir()` so unit tests and CI sandboxes never
//! read the live host user profile (`sm-n6r`).

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

use super::error::{AppError, TargetConflictDetail};
use super::hermes_profiles;
use super::skill_store::SkillStore;
use super::target_registry::{
    effective_home_dir, global_target_id, DeploymentTargetRecord, TargetKind,
    SHARED_USER_AGENTS_TARGET_ID,
};
use super::tool_adapters::{self, ToolAdapter};

/// SQLite `settings` key storing device-local surface read-set customizations.
pub const SURFACE_READSET_OVERRIDES_SETTING_KEY: &str = "surface_readset_overrides";

/// Empirically observed shared prompt skill/tool ceiling for Antigravity surfaces.
pub const ANTIGRAVITY_SHARED_BUDGET_TOKENS: u32 = 20_000;

const ANTIGRAVITY_SHARED_BUDGET_NOTE: &str =
    "Shared across user skills, enabled plugins, built-ins, rules, workflows, and MCP tools";

const BUILTIN_COVERED_AGENT_KEYS: &[&str] = &[
    "antigravity",
    "gemini_cli",
    "codex",
    "claude_code",
    "hermes",
];

/// Classification of one read root inside an [`AgentSurfaceSpec`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SurfaceRootKind {
    ProjectRelative {
        relative_dir: String,
        #[serde(default)]
        recursive: bool,
    },
    SharedUserDir,
    GlobalAgentDir {
        agent_key: String,
        #[serde(default)]
        recursive: bool,
    },
    InstanceTargetDir {
        target_id: String,
        #[serde(default)]
        recursive: bool,
    },
    VendorSystemDir {
        relative_to_home: String,
    },
    VendorSyncedDir {
        relative_to_home: String,
    },
    VendorAntigravityPlugins,
    VendorCodexPlugins,
    VendorClaudePlugins,
    CustomPath {
        path: String,
        #[serde(default)]
        recursive: bool,
    },
}

impl SurfaceRootKind {
    pub fn is_vendor_tier(&self) -> bool {
        matches!(
            self,
            Self::VendorSystemDir { .. }
                | Self::VendorSyncedDir { .. }
                | Self::VendorAntigravityPlugins
                | Self::VendorCodexPlugins
                | Self::VendorClaudePlugins
        )
    }

    pub fn is_recursive(&self) -> bool {
        match self {
            Self::ProjectRelative { recursive, .. }
            | Self::GlobalAgentDir { recursive, .. }
            | Self::InstanceTargetDir { recursive, .. }
            | Self::CustomPath { recursive, .. } => *recursive,
            Self::VendorSystemDir { .. } | Self::VendorSyncedDir { .. } => true,
            Self::SharedUserDir
            | Self::VendorAntigravityPlugins
            | Self::VendorCodexPlugins
            | Self::VendorClaudePlugins => false,
        }
    }
}

/// One ordered read root in an agent surface's precedence stack.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SurfaceReadRoot {
    pub label: String,
    pub root: SurfaceRootKind,
    #[serde(default)]
    pub is_vendor_tier: bool,
    /// Resolved absolute path on this machine when known (`None` for
    /// `ProjectRelative` without an active project context).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_path: Option<String>,
    /// Matching `deployment_targets.id` when this root corresponds to a writable target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_id: Option<String>,
}

/// How an agent surface resolves same-name skills across its read roots.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CollisionPolicy {
    /// Higher-precedence root shadows lower-precedence entries with the same name.
    FirstWinsByName,
    /// Duplicate entries across roots are all loaded into the session prompt.
    LoadsAllDuplicates,
    /// Vendor/plugin entries are namespaced (`plugin:skill`) and coexist with user skills.
    NamespacedVendor,
}

/// Prompt listing wire format used to estimate session context cost.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptListingFormat {
    /// Full listing: name + description + display path + framing (~chars / 4).
    NameDescPath,
    /// Compact listing (Codex 0.178+): name + short path + framing, omitting description.
    CompactNamePath,
}

/// Optional documented/observed token ceiling for a surface's skill listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenBudgetSpec {
    pub ceiling_tokens: u32,
    pub shared_budget_note: String,
}

/// Declarative specification of one runtime agent surface.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSurfaceSpec {
    pub surface_id: String,
    pub display_name: String,
    pub primary_agent_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_target_id: Option<String>,
    /// Ordered from highest precedence to lowest precedence.
    pub read_roots: Vec<SurfaceReadRoot>,
    pub collision_policy: CollisionPolicy,
    pub prompt_format: PromptListingFormat,
    #[serde(default)]
    pub honors_disable_model_invocation: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_budget: Option<TokenBudgetSpec>,
    /// Unoverridden base visibility before `surface_readset_overrides` is applied
    /// (`false` for built-ins/adapters; `target.hidden` for target-projected surfaces).
    #[serde(default)]
    pub default_hidden: bool,
    #[serde(default)]
    pub hidden: bool,
    #[serde(default)]
    pub is_builtin: bool,
}

/// User-configured extra custom read root appended to a surface's read-set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtraReadRootOverride {
    pub label: String,
    pub path: String,
    #[serde(default)]
    pub recursive: bool,
}

/// Per-surface device-local override stored under `surface_readset_overrides`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SurfaceOverrideConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ceiling_tokens_override: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_read_roots: Vec<ExtraReadRootOverride>,
}

/// Map of `surface_id -> SurfaceOverrideConfig` persisted in device-local SQLite `settings`.
pub type SurfaceOverridesMap = BTreeMap<String, SurfaceOverrideConfig>;

/// Canonical framing character overhead added to each non-empty `NameDescPath`
/// prompt listing entry (`§2.1` & `§4.2`).
pub const NAME_DESC_PATH_FRAMING_CHARS: usize = 12;

/// Canonical framing character overhead added to each non-empty `CompactNamePath`
/// prompt listing entry (Codex 0.178+, `§2.1` & `§4.2`).
pub const COMPACT_NAME_PATH_FRAMING_CHARS: usize = 8;

/// Estimate the token cost of one skill entry from pre-computed Unicode scalar
/// character counts (shared by [`estimate_entry_listing_tokens`] and
/// `core::effective_load`).
///
/// Matches §2.1 & §4.2 empirical measurements:
/// - `NameDescPath`: `ceil((name_chars + description_chars + display_path_chars + 12) / 4)`
/// - `CompactNamePath` (Codex 0.178+): `ceil((name_chars + display_path_chars + 8) / 4)`
pub fn estimate_entry_listing_tokens_from_char_counts(
    format: PromptListingFormat,
    name_chars: usize,
    description_chars: usize,
    display_path_chars: usize,
) -> u32 {
    let total_chars = match format {
        PromptListingFormat::NameDescPath => {
            if name_chars == 0 && description_chars == 0 && display_path_chars == 0 {
                return 0;
            }
            name_chars + description_chars + display_path_chars + NAME_DESC_PATH_FRAMING_CHARS
        }
        PromptListingFormat::CompactNamePath => {
            if name_chars == 0 && display_path_chars == 0 {
                return 0;
            }
            name_chars + display_path_chars + COMPACT_NAME_PATH_FRAMING_CHARS
        }
    };
    total_chars.div_ceil(4) as u32
}

/// Estimate the token cost of one skill entry in a surface's prompt listing.
///
/// Matches §2.1 & §4.2 empirical measurements:
/// - `NameDescPath`: `ceil((len(name) + len(description) + len(display_path) + 12) / 4)`
/// - `CompactNamePath` (Codex 0.178+): `ceil((len(name) + len(display_path) + 8) / 4)`
pub fn estimate_entry_listing_tokens(
    format: PromptListingFormat,
    name: &str,
    description: &str,
    display_path: &str,
) -> u32 {
    estimate_entry_listing_tokens_from_char_counts(
        format,
        name.trim().chars().count(),
        description.trim().chars().count(),
        display_path.trim().chars().count(),
    )
}

/// Parse and validate a raw JSON `surface_readset_overrides` payload.
pub fn parse_surface_overrides_json(raw: &str) -> Result<SurfaceOverridesMap> {
    let parsed: SurfaceOverridesMap = serde_json::from_str(raw)
        .context("Invalid JSON in surface_readset_overrides setting")?;
    validate_surface_overrides(&parsed)?;
    Ok(parsed)
}

/// Load device-local surface read-set overrides from SQLite `settings`.
pub fn load_surface_overrides(store: &SkillStore) -> Result<SurfaceOverridesMap> {
    let Some(raw) = store.get_setting(SURFACE_READSET_OVERRIDES_SETTING_KEY)? else {
        return Ok(SurfaceOverridesMap::new());
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(SurfaceOverridesMap::new());
    }
    parse_surface_overrides_json(trimmed)
}

/// Validate all entries in a [`SurfaceOverridesMap`] before persisting or applying.
///
/// Rejects empty/non-canonical/control surface IDs, zero ceilings, empty labels,
/// device paths, malformed UNC roots, OS-incompatible/relative custom paths, and
/// any `..` path traversal segments.
pub fn validate_surface_overrides(overrides: &SurfaceOverridesMap) -> Result<()> {
    let home = effective_home_dir();
    for (surface_id, cfg) in overrides {
        let id_trimmed = surface_id.trim();
        if id_trimmed.is_empty()
            || surface_id != id_trimmed
            || id_trimmed.chars().any(char::is_control)
        {
            bail!("Invalid surface_id in surface_readset_overrides: {surface_id:?}");
        }
        if let Some(ceiling) = cfg.ceiling_tokens_override {
            if ceiling == 0 {
                bail!(
                    "Invalid ceiling_tokens_override (0) for surface '{id_trimmed}': must be greater than 0"
                );
            }
        }
        for extra in &cfg.extra_read_roots {
            let label = extra.label.trim();
            if label.is_empty() || label.chars().any(char::is_control) {
                bail!("Invalid extra read root label for surface '{id_trimmed}'");
            }
            validate_custom_root_path(&extra.path, id_trimmed, home.as_deref())?;
        }
    }
    Ok(())
}

/// Validate and persist device-local surface read-set overrides in SQLite `settings`.
pub fn save_surface_overrides(
    store: &SkillStore,
    overrides: &SurfaceOverridesMap,
) -> Result<()> {
    validate_surface_overrides(overrides)?;
    let serialized = serde_json::to_string(overrides)
        .context("Failed to serialize surface_readset_overrides")?;
    store.set_setting(SURFACE_READSET_OVERRIDES_SETTING_KEY, &serialized)
}

/// Validate and atomically persist device-local surface read-set overrides in
/// SQLite `settings` using an optional expected-snapshot compare-and-swap
/// (`CODEX-W8-W3-4`).
///
/// When `check_expected_raw` is `true`, reads `settings["surface_readset_overrides"]`
/// inside an atomic `BEGIN IMMEDIATE` write transaction (`SkillStore::update_setting`),
/// normalizes absent (`None` or `Some("")`) -> `None`, and refuses with
/// `ErrorKind::TargetConflict` without writing if another writer modified the setting.
pub fn save_surface_overrides_checked(
    store: &SkillStore,
    overrides: &SurfaceOverridesMap,
    check_expected_raw: bool,
    expected_raw_json: Option<&str>,
) -> std::result::Result<(), AppError> {
    validate_surface_overrides(overrides).map_err(|err| AppError::invalid_input(format!("{err:#}")))?;
    let serialized = serde_json::to_string(overrides)
        .map_err(|err| AppError::internal(format!("Failed to serialize surface_readset_overrides: {err}")))?;

    if !check_expected_raw {
        return store
            .set_setting(SURFACE_READSET_OVERRIDES_SETTING_KEY, &serialized)
            .map_err(AppError::db);
    }

    let expected_norm = expected_raw_json.filter(|s| !s.is_empty());
    let outcome = store
        .update_setting(SURFACE_READSET_OVERRIDES_SETTING_KEY, |current| {
            let current_norm = current.as_deref().filter(|s| !s.is_empty());
            if current_norm != expected_norm {
                return Err(AppError::target_conflict(
                    "Surface overrides were modified concurrently; reload latest settings before saving",
                    vec![TargetConflictDetail {
                        path: SURFACE_READSET_OVERRIDES_SETTING_KEY.to_string(),
                        reason: "concurrent modification detected".to_string(),
                    }],
                ));
            }
            Ok((Some(serialized.clone()), ()))
        })
        .map_err(AppError::db)?;
    outcome
}

/// Reset surface read-set overrides for a single `surface_id`, or clear all overrides
/// when `surface_id` is `None`.
///
/// Executes atomically inside `SkillStore::update_setting` (`BEGIN IMMEDIATE`) so
/// resetting one surface cannot lose a concurrent override written to a sibling
/// surface (`CODEX-W8-W3-4`).
pub fn reset_surface_overrides(store: &SkillStore, surface_id: Option<&str>) -> Result<()> {
    match surface_id {
        Some(id) => {
            let trimmed = id.trim();
            if trimmed.is_empty() || id != trimmed || trimmed.chars().any(char::is_control) {
                bail!("Invalid surface_id in reset_surface_overrides: {id:?}");
            }
            store
                .update_setting(SURFACE_READSET_OVERRIDES_SETTING_KEY, |current| {
                    let mut overrides = match current.as_deref().map(str::trim) {
                        Some(raw) if !raw.is_empty() => parse_surface_overrides_json(raw)?,
                        _ => SurfaceOverridesMap::new(),
                    };
                    overrides.remove(trimmed);
                    let serialized = serde_json::to_string(&overrides)
                        .context("Failed to serialize surface_readset_overrides")?;
                    Ok::<_, anyhow::Error>((Some(serialized), ()))
                })??;
            Ok(())
        }
        None => {
            store
                .update_setting(SURFACE_READSET_OVERRIDES_SETTING_KEY, |_current| {
                    Ok::<_, anyhow::Error>((Some("{}".to_string()), ()))
                })??;
            Ok(())
        }
    }
}

/// Resolve the concrete filesystem path for one [`SurfaceRootKind`] using the
/// store's configured overrides/targets and `target_registry::effective_home_dir()`.
pub fn resolve_surface_root_path(
    store: &SkillStore,
    root: &SurfaceRootKind,
    project_root: Option<&Path>,
) -> Option<PathBuf> {
    let home = effective_home_dir();
    match root {
        SurfaceRootKind::ProjectRelative { relative_dir, .. } => {
            project_root.map(|proj| proj.join(relative_dir))
        }
        SurfaceRootKind::SharedUserDir => store
            .get_deployment_target(SHARED_USER_AGENTS_TARGET_ID)
            .ok()
            .flatten()
            .and_then(|t| non_placeholder_path(&t.skills_dir))
            .map(PathBuf::from)
            .or_else(|| home.map(|h| h.join(".agents").join("skills"))),
        SurfaceRootKind::GlobalAgentDir { agent_key, .. } => {
            resolve_global_agent_dir_path(store, agent_key, home.as_deref())
        }
        SurfaceRootKind::InstanceTargetDir { target_id, .. } => store
            .get_deployment_target(target_id)
            .ok()
            .flatten()
            .map(|t| PathBuf::from(t.skills_dir)),
        SurfaceRootKind::VendorSystemDir { relative_to_home }
        | SurfaceRootKind::VendorSyncedDir { relative_to_home } => {
            home.map(|h| h.join(relative_to_home))
        }
        SurfaceRootKind::VendorAntigravityPlugins => {
            home.map(|h| h.join(".gemini").join("config").join("plugins"))
        }
        SurfaceRootKind::VendorCodexPlugins => {
            home.map(|h| h.join(".codex").join("plugins").join("cache"))
        }
        SurfaceRootKind::VendorClaudePlugins => home.map(|h| h.join(".claude").join("plugins")),
        SurfaceRootKind::CustomPath { path, .. } => {
            expand_custom_root_path(path, home.as_deref(), cfg!(windows))
        }
    }
}

/// Return all agent surfaces (built-in catalog + dynamic enabled instances +
/// enabled/installed other global/custom tools) with device-local overrides applied.
pub fn list_agent_surfaces(
    store: &SkillStore,
    include_hidden: bool,
) -> Result<Vec<AgentSurfaceSpec>> {
    crate::core::target_registry::hermes_profiles::with_wsl_probe_pass(|| {
        list_agent_surfaces_in_pass(store, include_hidden)
    })
}

fn list_agent_surfaces_in_pass(
    store: &SkillStore,
    include_hidden: bool,
) -> Result<Vec<AgentSurfaceSpec>> {
    let home = effective_home_dir();
    let all_targets = store.list_deployment_targets()?;
    let target_by_id: HashMap<&str, &DeploymentTargetRecord> = all_targets
        .iter()
        .map(|target| (target.id.as_str(), target))
        .collect();
    let adapters = tool_adapters::all_tool_adapters(store);
    let adapter_by_key: HashMap<&str, &ToolAdapter> = adapters
        .iter()
        .map(|adapter| (adapter.key.as_str(), adapter))
        .collect();

    let ctx = ResolutionContext {
        store,
        home: home.as_deref(),
        target_by_id: &target_by_id,
        adapter_by_key: &adapter_by_key,
    };

    let mut surfaces = build_builtin_surfaces(&ctx);
    let mut seen_ids: HashSet<String> = surfaces.iter().map(|s| s.surface_id.clone()).collect();

    // Dynamic projection 1: enabled `AgentInstance` targets (Hermes profiles, WSL instances, etc.).
    let mut instances: Vec<&DeploymentTargetRecord> = all_targets
        .iter()
        .filter(|t| t.kind == TargetKind::AgentInstance && t.enabled)
        .collect();
    instances.sort_by(|a, b| {
        a.agent_key
            .cmp(&b.agent_key)
            .then_with(|| a.display_name.cmp(&b.display_name))
            .then_with(|| a.id.cmp(&b.id))
    });
    for instance in instances {
        let mut spec = project_instance_surface(instance);
        if !seen_ids.insert(spec.surface_id.clone()) {
            let disambiguated = format!("{}::{}", spec.surface_id, instance.id);
            if !seen_ids.insert(disambiguated.clone()) {
                bail!(
                    "Duplicate agent surface_id '{}' generated for target '{}'",
                    spec.surface_id,
                    instance.id
                );
            }
            spec.surface_id = disambiguated;
        }
        surfaces.push(spec);
    }

    // Dynamic projection 2: other enabled & installed built-in or custom tools.
    let disabled_tools: HashSet<String> = store
        .get_setting("disabled_tools")
        .ok()
        .flatten()
        .and_then(|v| serde_json::from_str::<Vec<String>>(&v).ok())
        .unwrap_or_default()
        .into_iter()
        .collect();

    for adapter in &adapters {
        if BUILTIN_COVERED_AGENT_KEYS.contains(&adapter.key.as_str()) {
            continue;
        }
        if disabled_tools.contains(&adapter.key) {
            continue;
        }
        let has_enabled_target = target_by_id
            .get(global_target_id(&adapter.key).as_str())
            .is_some_and(|t| t.enabled && !t.hidden);
        if !adapter.is_installed() && !has_enabled_target {
            continue;
        }
        let spec = project_adapter_surface(&ctx, adapter);
        if seen_ids.insert(spec.surface_id.clone()) {
            surfaces.push(spec);
        }
    }

    // Also project any enabled `GlobalAgent` target row not backed by an adapter in `adapters`.
    let mut extra_globals: Vec<&DeploymentTargetRecord> = all_targets
        .iter()
        .filter(|t| {
            t.kind == TargetKind::GlobalAgent
                && t.instance_key.is_none()
                && t.enabled
                && !BUILTIN_COVERED_AGENT_KEYS.contains(&t.agent_key.as_str())
                && !disabled_tools.contains(&t.agent_key)
                && !seen_ids.contains(&t.agent_key)
        })
        .collect();
    extra_globals.sort_by(|a, b| a.agent_key.cmp(&b.agent_key));
    for target in extra_globals {
        let spec = AgentSurfaceSpec {
            surface_id: target.agent_key.clone(),
            display_name: target.display_name.clone(),
            primary_agent_key: target.agent_key.clone(),
            instance_target_id: None,
            read_roots: vec![SurfaceReadRoot {
                label: target.display_name.clone(),
                root: SurfaceRootKind::GlobalAgentDir {
                    agent_key: target.agent_key.clone(),
                    recursive: target.recursive_scan,
                },
                is_vendor_tier: false,
                resolved_path: non_placeholder_path(&target.skills_dir),
                target_id: Some(target.id.clone()),
            }],
            collision_policy: CollisionPolicy::FirstWinsByName,
            prompt_format: PromptListingFormat::NameDescPath,
            honors_disable_model_invocation: false,
            token_budget: None,
            default_hidden: target.hidden,
            hidden: target.hidden,
            is_builtin: false,
        };
        if seen_ids.insert(spec.surface_id.clone()) {
            surfaces.push(spec);
        }
    }

    let overrides = load_surface_overrides(store)?;
    for surface in &mut surfaces {
        if let Some(cfg) = overrides.get(&surface.surface_id) {
            apply_surface_override(surface, cfg, home.as_deref());
        }
    }

    if !include_hidden {
        surfaces.retain(|surface| !surface.hidden);
    }

    Ok(surfaces)
}

/// Look up one [`AgentSurfaceSpec`] by `surface_id` (including hidden surfaces)
/// without probing unrelated tool adapters or Hermes roots on disk (`CODEX-W8-W2-18`).
pub fn get_agent_surface(
    store: &SkillStore,
    surface_id: &str,
) -> Result<Option<AgentSurfaceSpec>> {
    let all_targets = store.list_deployment_targets()?;
    get_agent_surface_with_targets(store, surface_id, &all_targets, None)
}

/// Same as [`get_agent_surface`], reusing a preloaded `all_targets` slice and
/// optional preloaded `overrides` map from a single SQLite read snapshot
/// (`CODEX-W8-W2-18`).
pub(crate) fn get_agent_surface_with_targets(
    store: &SkillStore,
    surface_id: &str,
    all_targets: &[DeploymentTargetRecord],
    preloaded_overrides: Option<&SurfaceOverridesMap>,
) -> Result<Option<AgentSurfaceSpec>> {
    let wanted = surface_id.trim();
    if wanted.is_empty() {
        return Ok(None);
    }

    let home = effective_home_dir();
    let target_by_id: HashMap<&str, &DeploymentTargetRecord> = all_targets
        .iter()
        .map(|target| (target.id.as_str(), target))
        .collect();

    // Fast path for the 6 built-in surfaces: avoid instantiating all ~54
    // built-in tool adapters when only 0–2 adapter keys are referenced
    // (`CODEX-W8-W2-18`).
    if BUILTIN_SURFACE_IDS.contains(&wanted) {
        let empty_adapters: HashMap<&str, &ToolAdapter> = HashMap::new();
        let ctx = ResolutionContext {
            store,
            home: home.as_deref(),
            target_by_id: &target_by_id,
            adapter_by_key: &empty_adapters,
        };
        let Some(mut surface) = build_builtin_surface_by_id(&ctx, wanted) else {
            return Ok(None);
        };
        let owned_overrides;
        let overrides = match preloaded_overrides {
            Some(ov) => ov,
            None => {
                owned_overrides = load_surface_overrides(store)?;
                &owned_overrides
            }
        };
        if let Some(cfg) = overrides.get(&surface.surface_id) {
            apply_surface_override(&mut surface, cfg, home.as_deref());
        }
        return Ok(Some(surface));
    }

    let adapters = tool_adapters::all_tool_adapters(store);
    let adapter_by_key: HashMap<&str, &ToolAdapter> = adapters
        .iter()
        .map(|adapter| (adapter.key.as_str(), adapter))
        .collect();

    let ctx = ResolutionContext {
        store,
        home: home.as_deref(),
        target_by_id: &target_by_id,
        adapter_by_key: &adapter_by_key,
    };

    let mut found = None;

    if found.is_none() {
        // Dynamic projection 1: enabled `AgentInstance` targets (pure DB, no FS).
        let mut instances: Vec<&DeploymentTargetRecord> = all_targets
            .iter()
            .filter(|t| t.kind == TargetKind::AgentInstance && t.enabled)
            .collect();
        instances.sort_by(|a, b| {
            a.agent_key
                .cmp(&b.agent_key)
                .then_with(|| a.display_name.cmp(&b.display_name))
                .then_with(|| a.id.cmp(&b.id))
        });
        let mut seen_ids: HashSet<String> = BUILTIN_SURFACE_IDS
            .iter()
            .map(|id| (*id).to_string())
            .collect();
        for instance in instances {
            let mut spec = project_instance_surface(instance);
            if !seen_ids.insert(spec.surface_id.clone()) {
                let disambiguated = format!("{}::{}", spec.surface_id, instance.id);
                if !seen_ids.insert(disambiguated.clone()) {
                    bail!(
                        "Duplicate agent surface_id '{}' generated for target '{}'",
                        spec.surface_id,
                        instance.id
                    );
                }
                spec.surface_id = disambiguated;
            }
            if spec.surface_id == wanted {
                found = Some(spec);
                break;
            }
        }
    }

    if found.is_none() && !BUILTIN_COVERED_AGENT_KEYS.contains(&wanted) {
        let disabled_tools: HashSet<String> = store
            .get_setting("disabled_tools")
            .ok()
            .flatten()
            .and_then(|v| serde_json::from_str::<Vec<String>>(&v).ok())
            .unwrap_or_default()
            .into_iter()
            .collect();
        if !disabled_tools.contains(wanted) {
            if let Some(adapter) = adapter_by_key.get(wanted).copied() {
                let has_enabled_target = target_by_id
                    .get(global_target_id(&adapter.key).as_str())
                    .is_some_and(|t| t.enabled && !t.hidden);
                if adapter.is_installed() || has_enabled_target {
                    found = Some(project_adapter_surface(&ctx, adapter));
                }
            } else if let Some(target) = all_targets.iter().find(|t| {
                t.kind == TargetKind::GlobalAgent
                    && t.instance_key.is_none()
                    && t.enabled
                    && t.agent_key == wanted
            }) {
                found = Some(AgentSurfaceSpec {
                    surface_id: target.agent_key.clone(),
                    display_name: target.display_name.clone(),
                    primary_agent_key: target.agent_key.clone(),
                    instance_target_id: None,
                    read_roots: vec![SurfaceReadRoot {
                        label: target.display_name.clone(),
                        root: SurfaceRootKind::GlobalAgentDir {
                            agent_key: target.agent_key.clone(),
                            recursive: target.recursive_scan,
                        },
                        is_vendor_tier: false,
                        resolved_path: non_placeholder_path(&target.skills_dir),
                        target_id: Some(target.id.clone()),
                    }],
                    collision_policy: CollisionPolicy::FirstWinsByName,
                    prompt_format: PromptListingFormat::NameDescPath,
                    honors_disable_model_invocation: false,
                    token_budget: None,
                    default_hidden: target.hidden,
                    hidden: target.hidden,
                    is_builtin: false,
                });
            }
        }
    }

    let Some(mut surface) = found else {
        return Ok(None);
    };
    let overrides = load_surface_overrides(store)?;
    if let Some(cfg) = overrides.get(&surface.surface_id) {
        apply_surface_override(&mut surface, cfg, home.as_deref());
    }
    Ok(Some(surface))
}

// ── Internal builders & helpers ──

struct ResolutionContext<'a> {
    store: &'a SkillStore,
    home: Option<&'a Path>,
    target_by_id: &'a HashMap<&'a str, &'a DeploymentTargetRecord>,
    adapter_by_key: &'a HashMap<&'a str, &'a ToolAdapter>,
}

impl<'a> ResolutionContext<'a> {
    fn project_root(&self, label: &str, relative_dir: &str, recursive: bool) -> SurfaceReadRoot {
        SurfaceReadRoot {
            label: label.to_string(),
            root: SurfaceRootKind::ProjectRelative {
                relative_dir: relative_dir.to_string(),
                recursive,
            },
            is_vendor_tier: false,
            resolved_path: None,
            target_id: None,
        }
    }

    fn shared_user_root(&self) -> SurfaceReadRoot {
        let resolved_path = self
            .target_by_id
            .get(SHARED_USER_AGENTS_TARGET_ID)
            .and_then(|t| non_placeholder_path(&t.skills_dir))
            .or_else(|| {
                self.home
                    .map(|h| h.join(".agents").join("skills").to_string_lossy().to_string())
            });
        SurfaceReadRoot {
            label: "Shared (~/.agents/skills)".to_string(),
            root: SurfaceRootKind::SharedUserDir,
            is_vendor_tier: false,
            resolved_path,
            target_id: Some(SHARED_USER_AGENTS_TARGET_ID.to_string()),
        }
    }

    fn global_agent_root(
        &self,
        label: &str,
        agent_key: &str,
        recursive: bool,
    ) -> SurfaceReadRoot {
        let target_id = global_target_id(agent_key);
        let resolved = self.resolve_global_path(agent_key);
        SurfaceReadRoot {
            label: label.to_string(),
            root: SurfaceRootKind::GlobalAgentDir {
                agent_key: agent_key.to_string(),
                recursive,
            },
            is_vendor_tier: false,
            resolved_path: resolved.map(|p| p.to_string_lossy().to_string()),
            target_id: Some(target_id),
        }
    }

    fn vendor_root(&self, label: &str, root: SurfaceRootKind) -> SurfaceReadRoot {
        let resolved_path = match &root {
            SurfaceRootKind::VendorSystemDir { relative_to_home }
            | SurfaceRootKind::VendorSyncedDir { relative_to_home } => self
                .home
                .map(|h| h.join(relative_to_home).to_string_lossy().to_string()),
            SurfaceRootKind::VendorAntigravityPlugins => self
                .home
                .map(|h| {
                    h.join(".gemini")
                        .join("config")
                        .join("plugins")
                        .to_string_lossy()
                        .to_string()
                }),
            SurfaceRootKind::VendorCodexPlugins => self.home.map(|h| {
                h.join(".codex")
                    .join("plugins")
                    .join("cache")
                    .to_string_lossy()
                    .to_string()
            }),
            SurfaceRootKind::VendorClaudePlugins => self
                .home
                .map(|h| h.join(".claude").join("plugins").to_string_lossy().to_string()),
            _ => None,
        };
        SurfaceReadRoot {
            label: label.to_string(),
            root,
            is_vendor_tier: true,
            resolved_path,
            target_id: None,
        }
    }

    fn resolve_global_path(&self, agent_key: &str) -> Option<PathBuf> {
        let target_id = global_target_id(agent_key);
        if let Some(target) = self.target_by_id.get(target_id.as_str()) {
            if let Some(path) = non_placeholder_path(&target.skills_dir) {
                return Some(PathBuf::from(path));
            }
        }
        if agent_key == "hermes" {
            if let Some(hermes_dir) = hermes_profiles::resolve_hermes_skills_dir(self.store) {
                return Some(hermes_dir);
            }
        }
        if let Some(adapter) = self.adapter_by_key.get(agent_key) {
            return Some(adapter.skills_dir());
        }
        resolve_global_agent_dir_path(self.store, agent_key, self.home)
    }
}

fn non_placeholder_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with("global://") {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn resolve_global_agent_dir_path(
    store: &SkillStore,
    agent_key: &str,
    home: Option<&Path>,
) -> Option<PathBuf> {
    let target_id = global_target_id(agent_key);
    if let Ok(Some(target)) = store.get_deployment_target(&target_id) {
        if let Some(path) = non_placeholder_path(&target.skills_dir) {
            return Some(PathBuf::from(path));
        }
    }
    if agent_key == "hermes" {
        if let Some(hermes_dir) = hermes_profiles::resolve_hermes_skills_dir(store) {
            return Some(hermes_dir);
        }
        return home.map(|h| h.join(".hermes").join("skills"));
    }
    if let Some(adapter) = tool_adapters::find_adapter_with_store(store, agent_key) {
        return Some(adapter.skills_dir());
    }
    None
}

const BUILTIN_SURFACE_IDS: &[&str] = &[
    "antigravity_cli",
    "antigravity_ide",
    "gemini_cli",
    "codex",
    "claude_code",
    "hermes",
];

fn build_builtin_surface_by_id(
    ctx: &ResolutionContext<'_>,
    surface_id: &str,
) -> Option<AgentSurfaceSpec> {
    let agy_budget = || TokenBudgetSpec {
        ceiling_tokens: ANTIGRAVITY_SHARED_BUDGET_TOKENS,
        shared_budget_note: ANTIGRAVITY_SHARED_BUDGET_NOTE.to_string(),
    };

    match surface_id {
        "antigravity_cli" => Some(AgentSurfaceSpec {
            surface_id: "antigravity_cli".to_string(),
            display_name: "Antigravity CLI".to_string(),
            primary_agent_key: "antigravity".to_string(),
            instance_target_id: None,
            read_roots: vec![
                ctx.project_root("Project (.agents/skills)", ".agents/skills", false),
                ctx.project_root("Project (.gemini/skills)", ".gemini/skills", false),
                ctx.global_agent_root("Gemini CLI (~/.gemini/skills)", "gemini_cli", false),
                ctx.global_agent_root(
                    "Antigravity (~/.gemini/config/skills)",
                    "antigravity",
                    false,
                ),
                ctx.shared_user_root(),
                ctx.vendor_root(
                    "Antigravity Plugins (~/.gemini/config/plugins)",
                    SurfaceRootKind::VendorAntigravityPlugins,
                ),
            ],
            collision_policy: CollisionPolicy::FirstWinsByName,
            prompt_format: PromptListingFormat::NameDescPath,
            honors_disable_model_invocation: false,
            token_budget: Some(agy_budget()),
            default_hidden: false,
            hidden: false,
            is_builtin: true,
        }),
        "antigravity_ide" => Some(AgentSurfaceSpec {
            surface_id: "antigravity_ide".to_string(),
            display_name: "Antigravity App / IDE".to_string(),
            primary_agent_key: "antigravity".to_string(),
            instance_target_id: None,
            read_roots: vec![
                ctx.project_root("Project (.agents/skills)", ".agents/skills", false),
                ctx.global_agent_root(
                    "Antigravity (~/.gemini/config/skills)",
                    "antigravity",
                    false,
                ),
                ctx.vendor_root(
                    "Antigravity Plugins (~/.gemini/config/plugins)",
                    SurfaceRootKind::VendorAntigravityPlugins,
                ),
            ],
            collision_policy: CollisionPolicy::FirstWinsByName,
            prompt_format: PromptListingFormat::NameDescPath,
            honors_disable_model_invocation: false,
            token_budget: Some(agy_budget()),
            default_hidden: false,
            hidden: false,
            is_builtin: true,
        }),
        "gemini_cli" => Some(AgentSurfaceSpec {
            surface_id: "gemini_cli".to_string(),
            display_name: "Gemini CLI".to_string(),
            primary_agent_key: "gemini_cli".to_string(),
            instance_target_id: None,
            read_roots: vec![
                ctx.project_root("Project (.agents/skills)", ".agents/skills", false),
                ctx.project_root("Project (.gemini/skills)", ".gemini/skills", false),
                ctx.shared_user_root(),
                ctx.global_agent_root("Gemini CLI (~/.gemini/skills)", "gemini_cli", false),
            ],
            collision_policy: CollisionPolicy::FirstWinsByName,
            prompt_format: PromptListingFormat::NameDescPath,
            honors_disable_model_invocation: false,
            token_budget: None,
            default_hidden: false,
            hidden: false,
            is_builtin: true,
        }),
        "codex" => Some(AgentSurfaceSpec {
            surface_id: "codex".to_string(),
            display_name: "Codex".to_string(),
            primary_agent_key: "codex".to_string(),
            instance_target_id: None,
            read_roots: vec![
                ctx.project_root("Project (.agents/skills)", ".agents/skills", true),
                ctx.project_root("Project (.codex/skills)", ".codex/skills", true),
                ctx.global_agent_root("Codex (~/.codex/skills)", "codex", true),
                ctx.shared_user_root(),
                ctx.vendor_root(
                    "Codex System (~/.codex/skills/.system)",
                    SurfaceRootKind::VendorSystemDir {
                        relative_to_home: ".codex/skills/.system".to_string(),
                    },
                ),
                ctx.vendor_root(
                    "Codex Plugins (~/.codex/plugins/cache)",
                    SurfaceRootKind::VendorCodexPlugins,
                ),
            ],
            collision_policy: CollisionPolicy::LoadsAllDuplicates,
            prompt_format: PromptListingFormat::CompactNamePath,
            honors_disable_model_invocation: true,
            token_budget: None,
            default_hidden: false,
            hidden: false,
            is_builtin: true,
        }),
        "claude_code" => Some(AgentSurfaceSpec {
            surface_id: "claude_code".to_string(),
            display_name: "Claude Code".to_string(),
            primary_agent_key: "claude_code".to_string(),
            instance_target_id: None,
            read_roots: vec![
                ctx.project_root("Project (.claude/skills)", ".claude/skills", false),
                ctx.global_agent_root("Claude Code (~/.claude/skills)", "claude_code", false),
                ctx.vendor_root(
                    "Claude Synced (~/.claude/skills/synced)",
                    SurfaceRootKind::VendorSyncedDir {
                        relative_to_home: ".claude/skills/synced".to_string(),
                    },
                ),
                ctx.vendor_root(
                    "Claude Plugins (~/.claude/plugins)",
                    SurfaceRootKind::VendorClaudePlugins,
                ),
            ],
            collision_policy: CollisionPolicy::NamespacedVendor,
            prompt_format: PromptListingFormat::NameDescPath,
            honors_disable_model_invocation: true,
            token_budget: None,
            default_hidden: false,
            hidden: false,
            is_builtin: true,
        }),
        "hermes" => Some(AgentSurfaceSpec {
            surface_id: "hermes".to_string(),
            display_name: "Hermes (Default)".to_string(),
            primary_agent_key: "hermes".to_string(),
            instance_target_id: None,
            read_roots: vec![ctx.global_agent_root("Hermes (Default)", "hermes", true)],
            collision_policy: CollisionPolicy::FirstWinsByName,
            prompt_format: PromptListingFormat::NameDescPath,
            honors_disable_model_invocation: false,
            token_budget: None,
            default_hidden: false,
            hidden: false,
            is_builtin: true,
        }),
        _ => None,
    }
}

fn build_builtin_surfaces(ctx: &ResolutionContext<'_>) -> Vec<AgentSurfaceSpec> {
    BUILTIN_SURFACE_IDS
        .iter()
        .filter_map(|id| build_builtin_surface_by_id(ctx, id))
        .collect()
}

fn instance_surface_id(target: &DeploymentTargetRecord) -> String {
    match target.instance_key.as_deref().map(str::trim) {
        Some(inst) if !inst.is_empty() => {
            if inst.starts_with("wsl:") {
                // Always append `:{agent_key}` so `wsl:<distro>`,
                // `wsl:<distro>:<user>`, `wsl:<distro>:<user>:profile:<name>`,
                // and legacy `wsl:<distro>:<user>:<profile>` remain injective
                // even when `<user>` or `<profile>` matches `agent_key`.
                format!("{inst}:{}", target.agent_key)
            } else {
                format!("{}:{inst}", target.agent_key)
            }
        }
        _ => target.id.clone(),
    }
}

fn project_instance_surface(target: &DeploymentTargetRecord) -> AgentSurfaceSpec {
    let collision_policy = match target.agent_key.as_str() {
        "codex" => CollisionPolicy::LoadsAllDuplicates,
        "claude_code" => CollisionPolicy::NamespacedVendor,
        _ => CollisionPolicy::FirstWinsByName,
    };
    let prompt_format = if target.agent_key == "codex" {
        PromptListingFormat::CompactNamePath
    } else {
        PromptListingFormat::NameDescPath
    };
    let honors_disable_model_invocation =
        matches!(target.agent_key.as_str(), "codex" | "claude_code");

    AgentSurfaceSpec {
        surface_id: instance_surface_id(target),
        display_name: target.display_name.clone(),
        primary_agent_key: target.agent_key.clone(),
        instance_target_id: Some(target.id.clone()),
        read_roots: vec![SurfaceReadRoot {
            label: target.display_name.clone(),
            root: SurfaceRootKind::InstanceTargetDir {
                target_id: target.id.clone(),
                recursive: target.recursive_scan,
            },
            is_vendor_tier: false,
            resolved_path: Some(target.skills_dir.clone()),
            target_id: Some(target.id.clone()),
        }],
        collision_policy,
        prompt_format,
        honors_disable_model_invocation,
        token_budget: None,
        default_hidden: target.hidden,
        hidden: target.hidden,
        is_builtin: false,
    }
}

fn project_adapter_surface(
    ctx: &ResolutionContext<'_>,
    adapter: &ToolAdapter,
) -> AgentSurfaceSpec {
    let mut read_roots = Vec::new();
    let project_rel = adapter
        .project_relative_skills_dir()
        .replace('\\', "/")
        .trim_matches('/')
        .to_string();

    if !project_rel.is_empty() {
        read_roots.push(ctx.project_root(
            &format!("Project ({project_rel})"),
            &project_rel,
            adapter.recursive_scan,
        ));
    }
    if project_rel != ".agents/skills" && adapter.reads_project_relative_dir(".agents/skills") {
        read_roots.push(ctx.project_root("Project (.agents/skills)", ".agents/skills", false));
    }

    read_roots.push(ctx.global_agent_root(
        &adapter.display_name,
        &adapter.key,
        adapter.recursive_scan,
    ));

    if adapter
        .additional_scan_dirs
        .iter()
        .any(|dir| dir.replace('\\', "/").trim_matches('/') == ".agents/skills")
    {
        read_roots.push(ctx.shared_user_root());
    }

    AgentSurfaceSpec {
        surface_id: adapter.key.clone(),
        display_name: adapter.display_name.clone(),
        primary_agent_key: adapter.key.clone(),
        instance_target_id: None,
        read_roots,
        collision_policy: CollisionPolicy::FirstWinsByName,
        prompt_format: PromptListingFormat::NameDescPath,
        honors_disable_model_invocation: false,
        token_budget: None,
        default_hidden: false,
        hidden: false,
        is_builtin: false,
    }
}

fn apply_surface_override(
    surface: &mut AgentSurfaceSpec,
    cfg: &SurfaceOverrideConfig,
    home: Option<&Path>,
) {
    if let Some(hidden) = cfg.hidden {
        surface.hidden = hidden;
    }
    if let Some(ceiling) = cfg.ceiling_tokens_override {
        match surface.token_budget.as_mut() {
            Some(budget) => budget.ceiling_tokens = ceiling,
            None => {
                surface.token_budget = Some(TokenBudgetSpec {
                    ceiling_tokens: ceiling,
                    shared_budget_note: "Custom token ceiling override".to_string(),
                });
            }
        }
    }
    for extra in &cfg.extra_read_roots {
        let trimmed_path = extra.path.trim().to_string();
        let resolved = expand_custom_root_path(&trimmed_path, home, cfg!(windows))
            .map(|p| p.to_string_lossy().to_string());
        surface.read_roots.push(SurfaceReadRoot {
            label: extra.label.trim().to_string(),
            root: SurfaceRootKind::CustomPath {
                path: trimmed_path,
                recursive: extra.recursive,
            },
            is_vendor_tier: false,
            resolved_path: resolved,
            target_id: None,
        });
    }
}

fn expand_custom_root_path(
    raw: &str,
    home: Option<&Path>,
    is_windows_host: bool,
) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed == "~" {
        return home.map(Path::to_path_buf);
    }
    if let Some(rest) = trimmed
        .strip_prefix("~/")
        .or_else(|| is_windows_host.then(|| trimmed.strip_prefix(r"~\")).flatten())
    {
        return home.map(|h| h.join(rest));
    }
    Some(PathBuf::from(trimmed))
}

fn validate_custom_root_path(raw: &str, surface_id: &str, home: Option<&Path>) -> Result<()> {
    validate_custom_root_path_for_host(raw, surface_id, home, cfg!(windows))
}

fn validate_custom_root_path_for_host(
    raw: &str,
    surface_id: &str,
    home: Option<&Path>,
    is_windows_host: bool,
) -> Result<()> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        bail!("Invalid custom read root path for surface '{surface_id}': path must not be empty or contain control characters");
    }

    // Reject path traversal (`..`) regardless of separator style or host OS.
    if trimmed
        .split(['/', '\\'])
        .any(|segment| segment == "..")
    {
        bail!(
            "Invalid custom read root path '{trimmed}' for surface '{surface_id}': path traversal ('..') is not allowed"
        );
    }

    // Expand `~` / `~/...` (and `~\...` on Windows) against `effective_home_dir()`.
    let candidate = if trimmed == "~"
        || trimmed.starts_with("~/")
        || (is_windows_host && trimmed.starts_with(r"~\"))
    {
        let expanded = expand_custom_root_path(trimmed, home, is_windows_host).ok_or_else(|| {
            anyhow::anyhow!(
                "Invalid custom read root path '{trimmed}' for surface '{surface_id}': home directory is unavailable"
            )
        })?;
        expanded.to_string_lossy().to_string()
    } else if trimmed.starts_with('~') {
        bail!(
            "Invalid custom read root path '{trimmed}' for surface '{surface_id}': only '~' or '~/...' home-relative paths are supported"
        );
    } else {
        trimmed.to_string()
    };

    // Reject Windows device namespace paths (`\\.\`, `//./`, `\\?\`, `//?/`).
    let slash_norm = candidate.replace('\\', "/");
    if slash_norm == "//."
        || slash_norm.starts_with("//./")
        || slash_norm == "//?"
        || slash_norm.starts_with("//?/")
    {
        bail!(
            "Invalid custom read root path '{trimmed}' for surface '{surface_id}': Windows device paths are not allowed"
        );
    }

    // Reject drive-relative Windows paths like `C:foo`.
    let bytes = candidate.as_bytes();
    if bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && !matches!(bytes.get(2), Some(b'\\') | Some(b'/'))
    {
        bail!(
            "Invalid custom read root path '{trimmed}' for surface '{surface_id}': drive-relative paths are not allowed"
        );
    }

    if is_windows_host {
        let is_windows_drive_abs = bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && matches!(bytes[2], b'\\' | b'/');
        let is_valid_unc = if let Some(rest) = candidate
            .strip_prefix(r"\\")
            .or_else(|| candidate.strip_prefix("//"))
        {
            let mut segs = rest.split(['/', '\\']);
            match (segs.next(), segs.next()) {
                (Some(server), Some(share)) => {
                    !server.is_empty()
                        && server != "."
                        && server != "?"
                        && server != ".."
                        && !share.is_empty()
                        && share != "."
                        && share != ".."
                }
                _ => false,
            }
        } else {
            false
        };

        if !(is_windows_drive_abs || is_valid_unc) {
            bail!(
                "Invalid custom read root path '{trimmed}' for surface '{surface_id}': path must be a Windows absolute path or valid UNC share"
            );
        }
    } else {
        let is_unix_abs = candidate.starts_with('/') && !candidate.starts_with("//");
        if !is_unix_abs {
            bail!(
                "Invalid custom read root path '{trimmed}' for surface '{surface_id}': path must be a POSIX absolute path"
            );
        }
    }

    if is_windows_host == cfg!(windows) {
        let native = Path::new(&candidate);
        if !native.is_absolute() {
            bail!(
                "Invalid custom read root path '{trimmed}' for surface '{surface_id}': path must be absolute on this host"
            );
        }
        if native
            .components()
            .any(|comp| matches!(comp, Component::ParentDir))
        {
            bail!(
                "Invalid custom read root path '{trimmed}' for surface '{surface_id}': path traversal ('..') is not allowed"
            );
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::central_repo::Scratch;
    use crate::core::target_registry::{
        agent_instance_target_id, same_platform_path, DeploymentTargetRecord,
    };
    use crate::core::tool_adapters::{CustomToolDef, ToolCategory};
    use std::fs;

    #[test]
    fn builtin_surfaces_match_empirical_order_policies_and_budgets() {
        let scratch = Scratch::new();
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();
        let surfaces = list_agent_surfaces(&store, true).unwrap();

        let ids: Vec<&str> = surfaces.iter().map(|s| s.surface_id.as_str()).collect();
        assert_eq!(
            &ids[..6],
            &[
                "antigravity_cli",
                "antigravity_ide",
                "gemini_cli",
                "codex",
                "claude_code",
                "hermes",
            ]
        );

        let agy_cli = &surfaces[0];
        assert_eq!(agy_cli.display_name, "Antigravity CLI");
        assert_eq!(agy_cli.collision_policy, CollisionPolicy::FirstWinsByName);
        assert_eq!(agy_cli.prompt_format, PromptListingFormat::NameDescPath);
        assert!(!agy_cli.honors_disable_model_invocation);
        assert_eq!(
            agy_cli.token_budget.as_ref().map(|b| b.ceiling_tokens),
            Some(20_000)
        );
        assert_eq!(
            agy_cli
                .read_roots
                .iter()
                .map(|r| r.root.clone())
                .collect::<Vec<_>>(),
            vec![
                SurfaceRootKind::ProjectRelative {
                    relative_dir: ".agents/skills".into(),
                    recursive: false,
                },
                SurfaceRootKind::ProjectRelative {
                    relative_dir: ".gemini/skills".into(),
                    recursive: false,
                },
                SurfaceRootKind::GlobalAgentDir {
                    agent_key: "gemini_cli".into(),
                    recursive: false,
                },
                SurfaceRootKind::GlobalAgentDir {
                    agent_key: "antigravity".into(),
                    recursive: false,
                },
                SurfaceRootKind::SharedUserDir,
                SurfaceRootKind::VendorAntigravityPlugins,
            ]
        );

        // Gemini CLI puts SharedUserDir (~/.agents/skills) ABOVE ~/.gemini/skills.
        let gemini = &surfaces[2];
        assert_eq!(gemini.collision_policy, CollisionPolicy::FirstWinsByName);
        assert_eq!(gemini.read_roots[2].root, SurfaceRootKind::SharedUserDir);
        assert_eq!(
            gemini.read_roots[2].target_id.as_deref(),
            Some(SHARED_USER_AGENTS_TARGET_ID)
        );
        assert_eq!(
            agy_cli.read_roots[4].target_id.as_deref(),
            Some(SHARED_USER_AGENTS_TARGET_ID)
        );
        assert_eq!(
            gemini.read_roots[3].root,
            SurfaceRootKind::GlobalAgentDir {
                agent_key: "gemini_cli".into(),
                recursive: false,
            }
        );

        // Codex loads duplicates, uses CompactNamePath, honors disable-model-invocation, and scans recursively.
        let codex = &surfaces[3];
        assert_eq!(codex.collision_policy, CollisionPolicy::LoadsAllDuplicates);
        assert_eq!(codex.prompt_format, PromptListingFormat::CompactNamePath);
        assert!(codex.honors_disable_model_invocation);
        assert_eq!(
            codex
                .read_roots
                .iter()
                .map(|r| r.root.clone())
                .collect::<Vec<_>>(),
            vec![
                SurfaceRootKind::ProjectRelative {
                    relative_dir: ".agents/skills".into(),
                    recursive: true,
                },
                SurfaceRootKind::ProjectRelative {
                    relative_dir: ".codex/skills".into(),
                    recursive: true,
                },
                SurfaceRootKind::GlobalAgentDir {
                    agent_key: "codex".into(),
                    recursive: true,
                },
                SurfaceRootKind::SharedUserDir,
                SurfaceRootKind::VendorSystemDir {
                    relative_to_home: ".codex/skills/.system".into(),
                },
                SurfaceRootKind::VendorCodexPlugins,
            ]
        );

        // Claude Code uses NamespacedVendor and honors disable-model-invocation.
        let claude = &surfaces[4];
        assert_eq!(claude.collision_policy, CollisionPolicy::NamespacedVendor);
        assert_eq!(claude.prompt_format, PromptListingFormat::NameDescPath);
        assert!(claude.honors_disable_model_invocation);
        assert!(claude.read_roots[2].is_vendor_tier);
        assert!(claude.read_roots[3].is_vendor_tier);

        // Hermes has a single recursive GlobalAgentDir root.
        let hermes = &surfaces[5];
        assert_eq!(hermes.display_name, "Hermes (Default)");
        assert_eq!(hermes.read_roots.len(), 1);
        assert_eq!(
            hermes.read_roots[0].root,
            SurfaceRootKind::GlobalAgentDir {
                agent_key: "hermes".into(),
                recursive: true,
            }
        );
    }

    #[test]
    fn resolves_home_relative_roots_inside_test_override_sandbox() {
        let scratch = Scratch::new();
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();
        let scratch_home = scratch.path().join("home");

        let shared = resolve_surface_root_path(&store, &SurfaceRootKind::SharedUserDir, None)
            .expect("shared user dir should resolve");
        assert!(same_platform_path(
            &shared.to_string_lossy(),
            &scratch_home.join(".agents/skills").to_string_lossy()
        ));

        let agy_plugins =
            resolve_surface_root_path(&store, &SurfaceRootKind::VendorAntigravityPlugins, None)
                .expect("antigravity plugins dir should resolve");
        assert!(same_platform_path(
            &agy_plugins.to_string_lossy(),
            &scratch_home.join(".gemini/config/plugins").to_string_lossy()
        ));

        let proj_dir = scratch.path().join("repo-a");
        let proj_root = resolve_surface_root_path(
            &store,
            &SurfaceRootKind::ProjectRelative {
                relative_dir: ".agents/skills".into(),
                recursive: false,
            },
            Some(&proj_dir),
        )
        .expect("project relative root should resolve when project_root given");
        assert!(same_platform_path(
            &proj_root.to_string_lossy(),
            &proj_dir.join(".agents/skills").to_string_lossy()
        ));
    }

    #[test]
    fn projects_enabled_instances_wsl_and_installed_or_custom_tools() {
        let scratch = Scratch::new();
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();
        let home = scratch.path().join("home");

        // Install cursor detect dir so cursor projects dynamically.
        fs::create_dir_all(home.join(".cursor")).unwrap();

        // Register a custom tool (`freehand`).
        let freehand_dir = home.join(".freehand/skills");
        let custom_tools = vec![CustomToolDef {
            key: "freehand".into(),
            display_name: "Freehand".into(),
            skills_dir: freehand_dir.to_string_lossy().to_string(),
            project_relative_skills_dir: Some(".freehand/skills".into()),
            category: ToolCategory::Coding,
            icon: None,
        }];
        store
            .set_setting(
                "custom_tools",
                &serde_json::to_string(&custom_tools).unwrap(),
            )
            .unwrap();

        // Register enabled Hermes profile, hidden Hermes profile, disabled instance, and WSL instance.
        for (id, agent, inst, label, dir, enabled, hidden) in [
            (
                agent_instance_target_id("hermes", "profile:work"),
                "hermes",
                "profile:work",
                "Hermes (Work)",
                home.join("hermes/profiles/work/skills")
                    .to_string_lossy()
                    .to_string(),
                true,
                false,
            ),
            (
                agent_instance_target_id("hermes", "profile:hidden-test"),
                "hermes",
                "profile:hidden-test",
                "Hermes (Hidden)",
                home.join("hermes/profiles/hidden-test/skills")
                    .to_string_lossy()
                    .to_string(),
                true,
                true,
            ),
            (
                agent_instance_target_id("hermes", "profile:disabled"),
                "hermes",
                "profile:disabled",
                "Hermes (Disabled)",
                home.join("hermes/profiles/disabled/skills")
                    .to_string_lossy()
                    .to_string(),
                false,
                false,
            ),
            (
                agent_instance_target_id("hermes", "wsl:openclaw"),
                "hermes",
                "wsl:openclaw",
                "Hermes (WSL openclaw)",
                r"\\wsl.localhost\openclaw\home\openclaw\.hermes\skills".to_string(),
                true,
                false,
            ),
        ] {
            store
                .upsert_deployment_target(&DeploymentTargetRecord {
                    id,
                    kind: TargetKind::AgentInstance,
                    agent_key: agent.into(),
                    instance_key: Some(inst.into()),
                    project_id: None,
                    display_name: label.into(),
                    skills_dir: dir,
                    disabled_dir: None,
                    recursive_scan: true,
                    sync_mode_override: Some("copy".into()),
                    auto_link_identical: false,
                    discovery_source: "hermes_profile".into(),
                    enabled,
                    hidden,
                    created_at: 10,
                    updated_at: 10,
                })
                .unwrap();
        }

        let visible = list_agent_surfaces(&store, false).unwrap();
        let visible_ids: Vec<&str> = visible.iter().map(|s| s.surface_id.as_str()).collect();
        assert!(visible_ids.contains(&"hermes:profile:work"));
        assert!(visible_ids.contains(&"wsl:openclaw:hermes"));
        assert!(visible_ids.contains(&"cursor"));
        assert!(visible_ids.contains(&"freehand"));
        assert!(!visible_ids.contains(&"hermes:profile:hidden-test"));
        assert!(!visible_ids.contains(&"hermes:profile:disabled"));

        let all = list_agent_surfaces(&store, true).unwrap();
        assert!(all
            .iter()
            .any(|s| s.surface_id == "hermes:profile:hidden-test" && s.hidden));
    }

    #[test]
    fn overrides_validate_round_trip_apply_and_reset() {
        let scratch = Scratch::new();
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();
        let custom_dir = scratch.path().join("extra-skills");

        let mut overrides = SurfaceOverridesMap::new();
        overrides.insert(
            "antigravity_ide".into(),
            SurfaceOverrideConfig {
                hidden: Some(true),
                ceiling_tokens_override: None,
                extra_read_roots: vec![],
            },
        );
        overrides.insert(
            "antigravity_cli".into(),
            SurfaceOverrideConfig {
                hidden: Some(false),
                ceiling_tokens_override: Some(32_000),
                extra_read_roots: vec![ExtraReadRootOverride {
                    label: "Team Shared".into(),
                    path: custom_dir.to_string_lossy().to_string(),
                    recursive: true,
                }],
            },
        );

        save_surface_overrides(&store, &overrides).unwrap();
        assert_eq!(load_surface_overrides(&store).unwrap(), overrides);

        let visible = list_agent_surfaces(&store, false).unwrap();
        assert!(
            !visible.iter().any(|s| s.surface_id == "antigravity_ide"),
            "hidden override must exclude surface from default listing"
        );
        let agy_cli = get_agent_surface(&store, "antigravity_cli")
            .unwrap()
            .expect("antigravity_cli should exist");
        assert_eq!(
            agy_cli.token_budget.as_ref().map(|b| b.ceiling_tokens),
            Some(32_000)
        );
        assert!(agy_cli.read_roots.iter().any(|r| {
            r.label == "Team Shared"
                && matches!(
                    &r.root,
                    SurfaceRootKind::CustomPath { recursive: true, .. }
                )
        }));

        // Reset a single surface override and confirm the other stays.
        reset_surface_overrides(&store, Some("antigravity_ide")).unwrap();
        assert!(list_agent_surfaces(&store, false)
            .unwrap()
            .iter()
            .any(|s| s.surface_id == "antigravity_ide"));
        assert!(load_surface_overrides(&store)
            .unwrap()
            .contains_key("antigravity_cli"));

        // Reset all overrides.
        reset_surface_overrides(&store, None).unwrap();
        assert!(load_surface_overrides(&store).unwrap().is_empty());

        // Validation rejections: relative path, traversal, drive-relative, zero ceiling, negative JSON ceiling.
        let mut bad_rel = SurfaceOverridesMap::new();
        bad_rel.insert(
            "codex".into(),
            SurfaceOverrideConfig {
                hidden: None,
                ceiling_tokens_override: None,
                extra_read_roots: vec![ExtraReadRootOverride {
                    label: "Bad".into(),
                    path: "relative/skills".into(),
                    recursive: false,
                }],
            },
        );
        assert!(validate_surface_overrides(&bad_rel).is_err());

        let mut bad_trav = SurfaceOverridesMap::new();
        bad_trav.insert(
            "codex".into(),
            SurfaceOverrideConfig {
                hidden: None,
                ceiling_tokens_override: None,
                extra_read_roots: vec![ExtraReadRootOverride {
                    label: "Traversal".into(),
                    path: r"C:\Users\me\..\other\skills".into(),
                    recursive: false,
                }],
            },
        );
        assert!(validate_surface_overrides(&bad_trav).is_err());

        let mut bad_drive_rel = SurfaceOverridesMap::new();
        bad_drive_rel.insert(
            "codex".into(),
            SurfaceOverrideConfig {
                hidden: None,
                ceiling_tokens_override: None,
                extra_read_roots: vec![ExtraReadRootOverride {
                    label: "DriveRel".into(),
                    path: "C:relative".into(),
                    recursive: false,
                }],
            },
        );
        assert!(validate_surface_overrides(&bad_drive_rel).is_err());

        let mut bad_zero = SurfaceOverridesMap::new();
        bad_zero.insert(
            "codex".into(),
            SurfaceOverrideConfig {
                hidden: None,
                ceiling_tokens_override: Some(0),
                extra_read_roots: vec![],
            },
        );
        assert!(validate_surface_overrides(&bad_zero).is_err());

        assert!(
            parse_surface_overrides_json(r#"{"codex":{"ceiling_tokens_override":-5}}"#).is_err()
        );

        // Reject non-canonical (padded) surface_id keys on save, parse, and reset.
        let mut padded_key = SurfaceOverridesMap::new();
        padded_key.insert(
            " codex ".into(),
            SurfaceOverrideConfig {
                hidden: Some(true),
                ceiling_tokens_override: None,
                extra_read_roots: vec![],
            },
        );
        assert!(validate_surface_overrides(&padded_key).is_err());
        assert!(save_surface_overrides(&store, &padded_key).is_err());
        assert!(parse_surface_overrides_json(r#"{" codex ":{"hidden":true}}"#).is_err());
        assert!(reset_surface_overrides(&store, Some(" codex ")).is_err());

        // Reject Windows device paths, malformed UNC roots, and OS-incompatible paths.
        let scratch_home = scratch.path().join("home");
        let win_home = Path::new(r"C:\Users\alice");
        for bad_win in [
            r"\\.\PhysicalDrive0",
            r"\\?\C:\Users\me\skills",
            "//./pipe/test",
            "//?/Volume{1}/skills",
            r"\\",
            "//",
            r"\\server",
            r"\\wsl.localhost",
            "/foo/bar",
        ] {
            assert!(
                validate_custom_root_path_for_host(bad_win, "codex", Some(win_home), true).is_err(),
                "Windows host must reject {bad_win:?}"
            );
        }

        // Windows host accepts valid drive paths, valid 2+ segment UNC shares, and `~/...`.
        for good_win in [
            r"C:\Users\me\custom-skills",
            r"\\server\share\skills",
            r"\\wsl.localhost\openclaw\home\alice\.claude\skills",
            "~/team-skills",
            r"~\team-skills",
        ] {
            assert!(
                validate_custom_root_path_for_host(good_win, "codex", Some(win_home), true).is_ok(),
                "Windows host should accept {good_win:?}"
            );
        }

        // Unix host rejects Windows drive paths, UNC paths, and `~\...`, while accepting `/...` and `~/...`.
        let unix_home = Path::new("/home/alice");
        for bad_unix in [
            r"C:\Users\me\skills",
            "C:/Users/me/skills",
            r"\\server\share\skills",
            "//server/share/skills",
            r"~\team-skills",
            "relative/skills",
        ] {
            assert!(
                validate_custom_root_path_for_host(bad_unix, "codex", Some(unix_home), false)
                    .is_err(),
                "Unix host must reject {bad_unix:?}"
            );
        }
        for good_unix in ["/opt/shared-skills", "~/team-skills", "~"] {
            assert!(
                validate_custom_root_path_for_host(good_unix, "codex", Some(unix_home), false)
                    .is_ok(),
                "Unix host should accept {good_unix:?}"
            );
        }

        // Tilde override expands cleanly against the test sandbox home directory.
        let mut tilde_override = SurfaceOverridesMap::new();
        tilde_override.insert(
            "codex".into(),
            SurfaceOverrideConfig {
                hidden: None,
                ceiling_tokens_override: None,
                extra_read_roots: vec![ExtraReadRootOverride {
                    label: "Home Extra".into(),
                    path: "~/team-skills".into(),
                    recursive: false,
                }],
            },
        );
        save_surface_overrides(&store, &tilde_override).unwrap();
        let codex = get_agent_surface(&store, "codex").unwrap().unwrap();
        let extra_root = codex
            .read_roots
            .iter()
            .find(|r| r.label == "Home Extra")
            .expect("tilde extra root should be appended");
        assert!(same_platform_path(
            extra_root.resolved_path.as_deref().unwrap(),
            &scratch_home.join("team-skills").to_string_lossy()
        ));
    }

    #[test]
    fn wsl_instance_surface_ids_are_injective_and_support_independent_overrides() {
        for reverse_labels in [false, true] {
            let scratch = Scratch::new();
            let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();

            let label_default = if reverse_labels {
                "Z Hermes Default"
            } else {
                "A Hermes Default"
            };
            let label_profile = if reverse_labels {
                "A Hermes Profile Named Hermes"
            } else {
                "Z Hermes Profile Named Hermes"
            };

            let rows = [
                (
                    agent_instance_target_id("hermes", "wsl:openclaw"),
                    "hermes",
                    "wsl:openclaw",
                    "Hermes Legacy WSL",
                    r"\\wsl.localhost\openclaw\home\legacy\.hermes\skills",
                ),
                (
                    agent_instance_target_id("hermes", "wsl:openclaw:hermes"),
                    "hermes",
                    "wsl:openclaw:hermes",
                    "Hermes User Named Hermes",
                    r"\\wsl.localhost\openclaw\home\hermes\.hermes\skills",
                ),
                (
                    agent_instance_target_id("hermes", "wsl:Ubuntu:alice"),
                    "hermes",
                    "wsl:Ubuntu:alice",
                    label_default,
                    r"\\wsl.localhost\Ubuntu\home\alice\.hermes\skills",
                ),
                (
                    agent_instance_target_id("hermes", "wsl:Ubuntu:alice:profile:hermes"),
                    "hermes",
                    "wsl:Ubuntu:alice:profile:hermes",
                    label_profile,
                    r"\\wsl.localhost\Ubuntu\home\alice\.hermes\profiles\hermes\skills",
                ),
                (
                    agent_instance_target_id("freehand", "wsl:freehand:freehand"),
                    "freehand",
                    "wsl:freehand:freehand",
                    "Freehand WSL",
                    r"\\wsl.localhost\freehand\home\freehand\.freehand\skills",
                ),
            ];

            for (id, agent, inst, label, dir) in rows {
                store
                    .upsert_deployment_target(&DeploymentTargetRecord {
                        id,
                        kind: TargetKind::AgentInstance,
                        agent_key: agent.into(),
                        instance_key: Some(inst.into()),
                        project_id: None,
                        display_name: label.into(),
                        skills_dir: dir.into(),
                        disabled_dir: None,
                        recursive_scan: true,
                        sync_mode_override: Some("copy".into()),
                        auto_link_identical: false,
                        discovery_source: "wsl_probe".into(),
                        enabled: true,
                        hidden: false,
                        created_at: 10,
                        updated_at: 10,
                    })
                    .unwrap();
            }

            let all = list_agent_surfaces(&store, true).unwrap();
            let ids: HashSet<&str> = all.iter().map(|s| s.surface_id.as_str()).collect();
            for expected in [
                "wsl:openclaw:hermes",
                "wsl:openclaw:hermes:hermes",
                "wsl:Ubuntu:alice:hermes",
                "wsl:Ubuntu:alice:profile:hermes:hermes",
                "wsl:freehand:freehand:freehand",
            ] {
                assert!(
                    ids.contains(expected),
                    "expected surface_id '{expected}' (reverse_labels={reverse_labels}); got {ids:?}"
                );
            }

            // Apply an override ONLY to the named profile and verify default remains visible.
            let mut overrides = SurfaceOverridesMap::new();
            overrides.insert(
                "wsl:Ubuntu:alice:profile:hermes:hermes".into(),
                SurfaceOverrideConfig {
                    hidden: Some(true),
                    ceiling_tokens_override: Some(12_000),
                    extra_read_roots: vec![],
                },
            );
            save_surface_overrides(&store, &overrides).unwrap();

            let visible = list_agent_surfaces(&store, false).unwrap();
            assert!(visible
                .iter()
                .any(|s| s.surface_id == "wsl:Ubuntu:alice:hermes"));
            assert!(!visible
                .iter()
                .any(|s| s.surface_id == "wsl:Ubuntu:alice:profile:hermes:hermes"));
            let profile_spec =
                get_agent_surface(&store, "wsl:Ubuntu:alice:profile:hermes:hermes")
                    .unwrap()
                    .unwrap();
            assert!(profile_spec.hidden);
            assert_eq!(
                profile_spec.token_budget.as_ref().map(|b| b.ceiling_tokens),
                Some(12_000)
            );
        }
    }

    #[test]
    fn estimate_entry_listing_tokens_matches_format_semantics() {
        let name = "readable-code";
        let desc = "Improve code readability while preserving behavior across scoped edits.";
        let path = "~/.agents/skills/readable-code/SKILL.md";

        let full = estimate_entry_listing_tokens(PromptListingFormat::NameDescPath, name, desc, path);
        let compact =
            estimate_entry_listing_tokens(PromptListingFormat::CompactNamePath, name, desc, path);
        let compact_no_desc =
            estimate_entry_listing_tokens(PromptListingFormat::CompactNamePath, name, "", path);

        assert!(full > compact);
        assert_eq!(
            compact, compact_no_desc,
            "CompactNamePath must ignore description text"
        );
        assert_eq!(
            estimate_entry_listing_tokens(PromptListingFormat::NameDescPath, "", "", ""),
            0
        );
        assert_eq!(
            estimate_entry_listing_tokens(PromptListingFormat::CompactNamePath, "", "ignored", ""),
            0
        );
    }

    #[test]
    fn w3_r4_default_hidden_preserves_unoverridden_base_visibility_across_overrides() {
        let scratch = crate::core::central_repo::Scratch::new();
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();

        let hidden_hermes_dir = scratch.path().join("hermes-hidden-bot-skills");
        std::fs::create_dir_all(&hidden_hermes_dir).unwrap();
        store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: "instance:hermes:profile:hidden-bot".to_string(),
                kind: TargetKind::AgentInstance,
                agent_key: "hermes".to_string(),
                instance_key: Some("profile:hidden-bot".to_string()),
                project_id: None,
                display_name: "Hermes · hidden-bot".to_string(),
                skills_dir: hidden_hermes_dir.to_string_lossy().to_string(),
                disabled_dir: None,
                recursive_scan: true,
                sync_mode_override: None,
                auto_link_identical: false,
                discovery_source: "hermes_profile".to_string(),
                enabled: true,
                hidden: true,
                created_at: 10,
                updated_at: 10,
            })
            .unwrap();

        // Without overrides: built-ins have default_hidden=false, hidden=false;
        // target-hidden Hermes profile has default_hidden=true, hidden=true.
        let initial_all = list_agent_surfaces(&store, true).unwrap();
        let codex_initial = initial_all
            .iter()
            .find(|s| s.surface_id == "codex")
            .expect("codex built-in surface");
        assert!(!codex_initial.default_hidden);
        assert!(!codex_initial.hidden);

        let hermes_initial = initial_all
            .iter()
            .find(|s| s.surface_id == "hermes:profile:hidden-bot")
            .expect("target-hidden hermes profile surface");
        assert!(hermes_initial.default_hidden);
        assert!(hermes_initial.hidden);

        let visible_initial = list_agent_surfaces(&store, false).unwrap();
        assert!(
            !visible_initial
                .iter()
                .any(|s| s.surface_id == "hermes:profile:hidden-bot"),
            "target-hidden Hermes profile must be excluded from visible surfaces by default"
        );

        // Apply opposite overrides: hide built-in `codex`, unhide target-hidden Hermes profile.
        let mut overrides = SurfaceOverridesMap::new();
        overrides.insert(
            "codex".to_string(),
            SurfaceOverrideConfig {
                hidden: Some(true),
                ceiling_tokens_override: None,
                extra_read_roots: vec![],
            },
        );
        overrides.insert(
            "hermes:profile:hidden-bot".to_string(),
            SurfaceOverrideConfig {
                hidden: Some(false),
                ceiling_tokens_override: None,
                extra_read_roots: vec![],
            },
        );
        save_surface_overrides(&store, &overrides).unwrap();

        let overridden_all = list_agent_surfaces(&store, true).unwrap();
        let codex_after = overridden_all
            .iter()
            .find(|s| s.surface_id == "codex")
            .unwrap();
        assert!(
            !codex_after.default_hidden,
            "default_hidden must stay false for built-in codex even when overridden hidden"
        );
        assert!(codex_after.hidden);

        let hermes_after = overridden_all
            .iter()
            .find(|s| s.surface_id == "hermes:profile:hidden-bot")
            .unwrap();
        assert!(
            hermes_after.default_hidden,
            "default_hidden must stay true for target-hidden Hermes profile even when overridden visible"
        );
        assert!(!hermes_after.hidden);

        let visible_after = list_agent_surfaces(&store, false).unwrap();
        assert!(
            visible_after
                .iter()
                .any(|s| s.surface_id == "hermes:profile:hidden-bot"),
            "explicit hidden=false override must make target-hidden Hermes profile visible"
        );
        assert!(
            !visible_after.iter().any(|s| s.surface_id == "codex"),
            "explicit hidden=true override must hide built-in codex"
        );

        // get_agent_surface must preserve the same default_hidden contract.
        let codex_single = get_agent_surface(&store, "codex").unwrap().unwrap();
        assert!(!codex_single.default_hidden);
        assert!(codex_single.hidden);
        let hermes_single = get_agent_surface(&store, "hermes:profile:hidden-bot")
            .unwrap()
            .unwrap();
        assert!(hermes_single.default_hidden);
        assert!(!hermes_single.hidden);
    }
}
