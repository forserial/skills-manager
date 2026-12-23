use anyhow::{bail, Result};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use unicode_normalization::UnicodeNormalization;

use super::skill_store::{SkillStore, SkillTargetRecord};
use super::tool_adapters::{self, CustomToolDef};

#[path = "hermes_profiles.rs"]
pub mod hermes_profiles;

/// Canonical target id for the opt-in shared `~/.agents/skills` write root.
pub const SHARED_USER_AGENTS_TARGET_ID: &str = "shared:user_agents";
/// Logical `agent_key` for `shared:user_agents`.
pub const SHARED_USER_AGENTS_KEY: &str = "agents_shared";
/// Default display name for `shared:user_agents`.
pub const SHARED_USER_AGENTS_DISPLAY_NAME: &str = "Shared (~/.agents/skills)";

/// Classification of a skill deployment root on this machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetKind {
    GlobalAgent,
    SharedDir,
    AgentInstance,
    ProjectDir,
    LinkedWorkspace,
}

impl TargetKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::GlobalAgent => "global_agent",
            Self::SharedDir => "shared_dir",
            Self::AgentInstance => "agent_instance",
            Self::ProjectDir => "project_dir",
            Self::LinkedWorkspace => "linked_workspace",
        }
    }

    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "global_agent" => Ok(Self::GlobalAgent),
            "shared_dir" => Ok(Self::SharedDir),
            "agent_instance" => Ok(Self::AgentInstance),
            "project_dir" => Ok(Self::ProjectDir),
            "linked_workspace" => Ok(Self::LinkedWorkspace),
            other => bail!("Unknown deployment target kind: {other}"),
        }
    }
}

/// Ownership classification for unmanaged entries discovered inside a target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OwnershipClass {
    AgentAuthored,
    VendorBundled,
    VendorBundledEdited,
    ThirdParty,
    BrokenLink,
    Archived,
    Stray,
    LibraryMatch,
    LibraryDiverged,
}

impl OwnershipClass {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::AgentAuthored => "agent_authored",
            Self::VendorBundled => "vendor_bundled",
            Self::VendorBundledEdited => "vendor_bundled_edited",
            Self::ThirdParty => "third_party",
            Self::BrokenLink => "broken_link",
            Self::Archived => "archived",
            Self::Stray => "stray",
            Self::LibraryMatch => "library_match",
            Self::LibraryDiverged => "library_diverged",
        }
    }

    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "agent_authored" => Ok(Self::AgentAuthored),
            "vendor_bundled" => Ok(Self::VendorBundled),
            "vendor_bundled_edited" => Ok(Self::VendorBundledEdited),
            "third_party" => Ok(Self::ThirdParty),
            "broken_link" => Ok(Self::BrokenLink),
            "archived" => Ok(Self::Archived),
            "stray" => Ok(Self::Stray),
            "library_match" => Ok(Self::LibraryMatch),
            "library_diverged" => Ok(Self::LibraryDiverged),
            other => bail!("Unknown target entry ownership class: {other}"),
        }
    }
}

/// User review disposition for an unmanaged target entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UserDisposition {
    Inbox,
    Ignored,
    ExternalOwned,
}

impl UserDisposition {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Inbox => "inbox",
            Self::Ignored => "ignored",
            Self::ExternalOwned => "external_owned",
        }
    }

    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "inbox" => Ok(Self::Inbox),
            "ignored" => Ok(Self::Ignored),
            "external_owned" => Ok(Self::ExternalOwned),
            other => bail!("Unknown target entry user disposition: {other}"),
        }
    }
}

/// Device-local skill deployment root (global agent, Hermes profile/WSL instance,
/// project skill directory, or linked workspace).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeploymentTargetRecord {
    pub id: String,
    pub kind: TargetKind,
    pub agent_key: String,
    pub instance_key: Option<String>,
    pub project_id: Option<String>,
    pub display_name: String,
    pub skills_dir: String,
    pub disabled_dir: Option<String>,
    pub recursive_scan: bool,
    pub sync_mode_override: Option<String>,
    /// Opt-in toggle (Owner Decision #2): auto-convert byte-identical non-bundled
    /// copies into symlinks for this target. Defaults to `false`.
    pub auto_link_identical: bool,
    pub discovery_source: String,
    pub enabled: bool,
    pub hidden: bool,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Tracked deployment of a managed library skill into a `DeploymentTargetRecord`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeploymentRecord {
    pub id: String,
    pub skill_id: String,
    pub target_id: String,
    /// Normalized POSIX `/` relative path beneath the target's skills_dir.
    pub relative_path: String,
    pub target_path: String,
    pub mode: String,
    pub enabled: bool,
    pub status: String,
    pub synced_at: Option<i64>,
    pub last_error: Option<String>,
    pub source_hash: Option<String>,
    pub deployed_tree_oid: Option<String>,
}

fn default_true() -> bool {
    true
}

/// Denormalized deployment projection returned in batched queries for UI/CLI views.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillDeploymentProjection {
    pub id: String,
    pub skill_id: String,
    pub target_id: String,
    pub target_kind: TargetKind,
    pub agent_key: String,
    pub instance_key: Option<String>,
    pub display_name: String,
    pub project_id: Option<String>,
    pub project_name: Option<String>,
    pub relative_path: String,
    pub target_path: String,
    pub mode: String,
    pub enabled: bool,
    /// Whether the parent `deployment_targets` row is enabled (`M7`).
    #[serde(default = "default_true")]
    pub target_enabled: bool,
    /// Physical skills directory of the parent `deployment_targets` row (`M10`).
    #[serde(default)]
    pub target_skills_dir: String,
    pub status: String,
    pub synced_at: Option<i64>,
}

impl SkillDeploymentProjection {
    /// True only when both the deployment row and its parent target are enabled (`M7`).
    pub fn is_effectively_enabled(&self) -> bool {
        self.enabled && self.target_enabled
    }
}

/// Unmanaged entry discovered inside a deployment target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetEntryRecord {
    pub id: String,
    pub target_id: String,
    pub relative_path: String,
    pub found_path: String,
    pub frontmatter_name: Option<String>,
    pub fingerprint: Option<String>,
    pub ownership_class: OwnershipClass,
    pub matched_skill_id: Option<String>,
    pub user_disposition: UserDisposition,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_hint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link_target: Option<String>,
    pub first_seen_at: i64,
    pub last_seen_at: i64,
}

/// Consistent SQLite deferred-transaction snapshot of `deployment_targets`,
/// per-target `target_mutation_epoch:*` counters, and global `ToolAdapter`
/// settings (`R2-09`).
#[derive(Debug, Clone)]
pub(crate) struct DeploymentTargetsSnapshot {
    pub primary: Option<(DeploymentTargetRecord, u64)>,
    pub primary_epoch: u64,
    pub all_targets_with_epochs: Vec<(DeploymentTargetRecord, u64)>,
    pub tool_settings: tool_adapters::GlobalToolSettingsSnapshot,
}

/// Pure DB-backed metadata about a global tool used when deriving `deployment_targets`
/// without touching the live filesystem or calling `dirs::home_dir()`.
#[derive(Debug, Clone)]
pub(crate) struct GlobalToolSpec {
    pub display_name: String,
    pub relative_skills_dir: Option<String>,
    pub configured_skills_dir: Option<String>,
    pub recursive_scan: bool,
    pub is_custom: bool,
    pub enabled: bool,
}

/// Load global tool metadata purely from the SQLite `settings` table and static
/// built-in adapter definitions (zero filesystem I/O).
pub(crate) fn load_global_tool_specs(conn: &Connection) -> Result<HashMap<String, GlobalToolSpec>> {
    let has_settings: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'settings')",
        [],
        |row| row.get(0),
    )?;

    let read_setting = |key: &str| -> Option<String> {
        if !has_settings {
            return None;
        }
        conn.query_row(
            "SELECT value FROM settings WHERE key = ?1",
            params![key],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .ok()
        .flatten()
    };

    let custom_paths: HashMap<String, String> = read_setting("custom_tool_paths")
        .and_then(|v| serde_json::from_str(&v).ok())
        .unwrap_or_default();
    let custom_tools: Vec<CustomToolDef> = read_setting("custom_tools")
        .and_then(|v| serde_json::from_str(&v).ok())
        .unwrap_or_default();
    let disabled_tools: Vec<String> = read_setting("disabled_tools")
        .and_then(|v| serde_json::from_str(&v).ok())
        .unwrap_or_default();

    let mut specs = HashMap::new();
    for adapter in tool_adapters::default_tool_adapters() {
        let configured_skills_dir = custom_paths.get(&adapter.key).cloned();
        let enabled = !disabled_tools.contains(&adapter.key);
        specs.insert(
            adapter.key.clone(),
            GlobalToolSpec {
                display_name: adapter.display_name,
                relative_skills_dir: Some(adapter.relative_skills_dir),
                configured_skills_dir,
                recursive_scan: adapter.recursive_scan,
                is_custom: false,
                enabled,
            },
        );
    }

    for custom in custom_tools {
        if specs.contains_key(&custom.key) {
            continue;
        }
        let enabled = !disabled_tools.contains(&custom.key);
        specs.insert(
            custom.key,
            GlobalToolSpec {
                display_name: custom.display_name,
                relative_skills_dir: custom.project_relative_skills_dir,
                configured_skills_dir: Some(custom.skills_dir),
                recursive_scan: false,
                is_custom: true,
                enabled,
            },
        );
    }

    Ok(specs)
}

/// Normalize a relative path to POSIX `/` separators with no leading or trailing slashes.
pub(crate) fn normalize_relative_path_cow(path: &str) -> std::borrow::Cow<'_, str> {
    if !path.is_empty() && path != "." && !path.bytes().any(|b| b == b'\\' || b == b'/') {
        return std::borrow::Cow::Borrowed(path);
    }
    std::borrow::Cow::Owned(
        path.replace('\\', "/")
            .trim_matches('/')
            .split('/')
            .filter(|segment| !segment.is_empty() && *segment != ".")
            .collect::<Vec<_>>()
            .join("/"),
    )
}

pub fn normalize_relative_path(path: &str) -> String {
    normalize_relative_path_cow(path).into_owned()
}

/// Path flavor used for platform-aware lexical path normalization and comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LexicalPathFlavor {
    /// Native Windows drive path (`C:\...`, `C:/...`, `\\?\C:\...`): case-insensitive prefix & segments.
    WindowsDrive,
    /// Native Windows SMB UNC share (`\\server\share\...`): case-insensitive server, share & segments.
    WindowsUnc,
    /// WSL UNC share (`\\wsl.localhost\<distro>\...` or `\\wsl$\<distro>\...`):
    /// case-insensitive server & distro share, case-sensitive Linux subpath beneath it.
    WslUnc,
    /// POSIX absolute path (`/...`): case-sensitive segments.
    Posix,
    /// Relative or scheme path.
    Relative,
}

impl LexicalPathFlavor {
    fn prefix_case_insensitive(self) -> bool {
        matches!(self, Self::WindowsDrive | Self::WindowsUnc | Self::WslUnc)
    }

    fn segments_case_insensitive(self) -> bool {
        matches!(self, Self::WindowsDrive | Self::WindowsUnc)
    }
}

/// Whether a lexical prefix represents a native Windows drive or UNC prefix
/// (accepting both `\` and `/` separators, e.g. `C:\`, `C:/`, `\\server\share`).
pub(crate) fn is_windows_prefix(prefix: &str) -> bool {
    if prefix.starts_with(r"\\") || prefix.starts_with("//") {
        return true;
    }
    let bytes = prefix.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn is_wsl_unc_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("wsl.localhost") || host.eq_ignore_ascii_case("wsl$")
}

/// Strip leading Windows verbatim prefix (`\\?\UNC\...` -> `\\...`, `\\?\C:\...` -> `C:\...`).
fn strip_windows_verbatim_prefix(raw: &str) -> std::borrow::Cow<'_, str> {
    if let Some(rest) = raw
        .strip_prefix(r"\\?\UNC\")
        .or_else(|| raw.strip_prefix(r"\\?\unc\"))
        .or_else(|| raw.strip_prefix("//?/UNC/"))
        .or_else(|| raw.strip_prefix("//?/unc/"))
    {
        return std::borrow::Cow::Owned(format!(r"\\{rest}"));
    }
    if let Some(rest) = raw
        .strip_prefix(r"\\?\")
        .or_else(|| raw.strip_prefix("//?/"))
    {
        let bytes = rest.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            return std::borrow::Cow::Borrowed(rest);
        }
    }
    std::borrow::Cow::Borrowed(raw)
}

/// Split an absolute or relative path into `(flavor, prefix, segments, separator)`
/// purely lexically so Windows, UNC, WSL UNC, and POSIX paths work identically on any host OS.
fn split_lexical_path(raw: &str) -> (LexicalPathFlavor, String, Vec<String>, char) {
    let cleaned = strip_windows_verbatim_prefix(raw.trim());
    let raw = cleaned.as_ref();
    let sep = if raw.contains('\\') && !raw.starts_with('/') {
        '\\'
    } else {
        '/'
    };
    let trimmed = raw.trim_end_matches(['/', '\\']);

    if let Some(rest) = trimmed
        .strip_prefix(r"\\")
        .or_else(|| trimmed.strip_prefix("//"))
    {
        let parts: Vec<&str> = rest
            .split(['\\', '/'])
            .filter(|s| !s.is_empty() && *s != ".")
            .collect();
        if parts.len() >= 2 {
            let flavor = if is_wsl_unc_host(parts[0]) {
                LexicalPathFlavor::WslUnc
            } else {
                LexicalPathFlavor::WindowsUnc
            };
            let unc_sep = if raw.starts_with("//") { '/' } else { '\\' };
            let prefix = if unc_sep == '/' {
                format!("//{}/{}", parts[0], parts[1])
            } else {
                format!(r"\\{}\{}", parts[0], parts[1])
            };
            let segments = parts[2..].iter().map(|s| s.to_string()).collect();
            return (flavor, prefix, segments, unc_sep);
        }
    }

    let bytes = trimmed.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let drive = &trimmed[..2];
        let rest = trimmed[2..].trim_start_matches(['\\', '/']);
        let prefix = format!("{drive}{sep}");
        let segments = rest
            .split(['\\', '/'])
            .filter(|s| !s.is_empty() && *s != ".")
            .map(|s| s.to_string())
            .collect();
        return (LexicalPathFlavor::WindowsDrive, prefix, segments, sep);
    }

    if let Some(rest) = trimmed.strip_prefix('/') {
        let segments = rest
            .split('/')
            .filter(|s| !s.is_empty() && *s != ".")
            .map(|s| s.to_string())
            .collect();
        return (LexicalPathFlavor::Posix, "/".to_string(), segments, '/');
    }

    let segments = trimmed
        .split(['\\', '/'])
        .filter(|s| !s.is_empty() && *s != ".")
        .map(|s| s.to_string())
        .collect();
    (LexicalPathFlavor::Relative, String::new(), segments, sep)
}

/// Normalize a directory or path string into a platform-aware canonical key
/// suitable for SQLite indexing and cross-casing equality checks:
/// - Native Windows drive paths (`C:\Users\Me`, `c:/users/me/`): lowercase + `/` separators,
///   stripping redundant trailing slashes while preserving drive roots (`c:/`).
/// - Native Windows SMB UNC paths (`\\Server\Share\Dir`): lowercase `//server/share/dir`.
/// - WSL UNC paths (`\\wsl.localhost\OpenClaw\home\User`): lowercase server + distro share
///   (`//wsl.localhost/openclaw/...`), preserving exact case for the Linux subpath beneath it.
/// - POSIX paths (`/home/User/.agents/skills/`): exact case, trailing slashes stripped.
pub fn normalize_platform_dir_key(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.contains("://") {
        return trimmed.trim_end_matches('/').to_string();
    }

    let (flavor, prefix, segments, _) = split_lexical_path(trimmed);
    match flavor {
        LexicalPathFlavor::WindowsDrive => {
            let drive_lower = prefix[..2].to_ascii_lowercase();
            if segments.is_empty() {
                format!("{drive_lower}/")
            } else {
                let lowered: Vec<String> = segments.iter().map(|s| s.to_lowercase()).collect();
                format!("{drive_lower}/{}", lowered.join("/"))
            }
        }
        LexicalPathFlavor::WindowsUnc => {
            let unc_prefix = format!(
                "//{}",
                prefix
                    .trim_start_matches(['\\', '/'])
                    .replace('\\', "/")
                    .to_lowercase()
            );
            if segments.is_empty() {
                unc_prefix
            } else {
                let lowered: Vec<String> = segments.iter().map(|s| s.to_lowercase()).collect();
                format!("{unc_prefix}/{}", lowered.join("/"))
            }
        }
        LexicalPathFlavor::WslUnc => {
            let unc_prefix = format!(
                "//{}",
                prefix
                    .trim_start_matches(['\\', '/'])
                    .replace('\\', "/")
                    .to_lowercase()
            );
            if segments.is_empty() {
                unc_prefix
            } else {
                format!("{unc_prefix}/{}", segments.join("/"))
            }
        }
        LexicalPathFlavor::Posix => {
            if segments.is_empty() {
                "/".to_string()
            } else {
                format!("/{}", segments.join("/"))
            }
        }
        LexicalPathFlavor::Relative => normalize_relative_path(trimmed),
    }
}

/// True when two lexical paths normalize to the same platform directory identity.
pub fn same_platform_path(a: &str, b: &str) -> bool {
    let ka = normalize_platform_dir_key(a);
    let kb = normalize_platform_dir_key(b);
    !ka.is_empty() && ka == kb
}

fn join_lexical_path(prefix: &str, segments: &[String], sep: char) -> String {
    if segments.is_empty() {
        return prefix.to_string();
    }
    let joined = segments.join(&sep.to_string());
    if prefix.is_empty() {
        joined
    } else if prefix.ends_with(['/', '\\']) {
        format!("{prefix}{joined}")
    } else {
        format!("{prefix}{sep}{joined}")
    }
}

fn segments_equal(a: &str, b: &str, case_insensitive: bool) -> bool {
    if case_insensitive {
        a.to_lowercase() == b.to_lowercase()
    } else {
        a == b
    }
}

fn prefixes_equal(a: &str, b: &str, case_insensitive: bool) -> bool {
    if case_insensitive {
        a.replace('/', "\\").eq_ignore_ascii_case(&b.replace('/', "\\"))
    } else {
        a == b
    }
}

/// Trim trailing slashes from a display path while preserving roots (`C:\`, `C:/`, `/`).
fn trim_display_dir(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed == "/" {
        return "/".to_string();
    }
    let bytes = trimmed.as_bytes();
    if bytes.len() == 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
    {
        return trimmed.to_string();
    }
    let stripped = trimmed.trim_end_matches(['/', '\\']);
    let sbytes = stripped.as_bytes();
    if sbytes.len() == 2 && sbytes[0].is_ascii_alphabetic() && sbytes[1] == b':' {
        let sep = if trimmed.contains('\\') { '\\' } else { '/' };
        return format!("{stripped}{sep}");
    }
    stripped.to_string()
}

/// If `target_path` lies strictly beneath `root_dir`, return its normalized POSIX
/// relative path. Works purely lexically across Windows, SMB UNC, WSL UNC, and POSIX paths.
pub(crate) fn strip_lexical_prefix(target_path: &str, root_dir: &str) -> Option<String> {
    let (t_flavor, t_prefix, t_segs, _) = split_lexical_path(target_path);
    let (r_flavor, r_prefix, r_segs, _) = split_lexical_path(root_dir);
    let prefix_ci = t_flavor.prefix_case_insensitive()
        || r_flavor.prefix_case_insensitive()
        || is_windows_prefix(&t_prefix)
        || is_windows_prefix(&r_prefix);
    let seg_ci = t_flavor.segments_case_insensitive() && r_flavor.segments_case_insensitive();

    if !prefixes_equal(&t_prefix, &r_prefix, prefix_ci) || t_segs.len() <= r_segs.len() {
        return None;
    }

    let all_match = r_segs
        .iter()
        .zip(&t_segs)
        .all(|(r, t)| segments_equal(r, t, seg_ci));
    if !all_match {
        return None;
    }

    Some(t_segs[r_segs.len()..].join("/"))
}

/// Canonical volume/root key used to partition multi-volume legacy rows (M5).
pub(crate) fn lexical_volume_key(path: &str) -> String {
    let (flavor, prefix, _, _) = split_lexical_path(path);
    match flavor {
        LexicalPathFlavor::WindowsDrive => {
            format!("drive:{}", prefix[..2].to_ascii_lowercase())
        }
        LexicalPathFlavor::WindowsUnc => format!(
            "unc:{}",
            prefix
                .trim_start_matches(['\\', '/'])
                .replace('\\', "/")
                .to_lowercase()
        ),
        LexicalPathFlavor::WslUnc => format!(
            "wsl:{}",
            prefix
                .trim_start_matches(['\\', '/'])
                .replace('\\', "/")
                .to_lowercase()
        ),
        LexicalPathFlavor::Posix => "posix:/".to_string(),
        LexicalPathFlavor::Relative => "relative".to_string(),
    }
}

pub(crate) fn lexical_parent_and_leaf(path: &str) -> (String, String) {
    let (_, prefix, segments, sep) = split_lexical_path(path);
    if segments.is_empty() {
        return (path.to_string(), "unknown".to_string());
    }
    let leaf = segments[segments.len() - 1].clone();
    let parent = join_lexical_path(&prefix, &segments[..segments.len() - 1], sep);
    (parent, leaf)
}

/// Match an explicit suffix like `[".hermes", "skills"]` or `["hermes", "skills"]`
/// inside the parent chain of `target_path`, returning the matched root directory.
fn match_ancestor_suffix(target_path: &str, suffix: &[&str]) -> Option<String> {
    if suffix.is_empty() {
        return None;
    }
    let (flavor, prefix, segments, sep) = split_lexical_path(target_path);
    if segments.len() <= suffix.len() {
        return None;
    }
    let case_insensitive = flavor.segments_case_insensitive()
        || (is_windows_prefix(&prefix) && flavor != LexicalPathFlavor::WslUnc);
    let max_end = segments.len() - 1; // leaf skill dir must remain after the root
    for end in (suffix.len()..=max_end).rev() {
        let start = end - suffix.len();
        let matches = segments[start..end]
            .iter()
            .zip(suffix)
            .all(|(seg, expected)| segments_equal(seg, expected, case_insensitive));
        if matches {
            return Some(join_lexical_path(&prefix, &segments[..end], sep));
        }
    }
    None
}

fn is_ancestor_of_all(root: &str, target_paths: &[&str]) -> bool {
    !root.is_empty()
        && target_paths
            .iter()
            .all(|path| strip_lexical_prefix(path, root).is_some())
}

/// Derive a tool's `skills_dir` root from its spec and observed `target_path`s
/// purely lexically (zero filesystem I/O).
///
/// Guarantees that whenever `target_paths` is non-empty and shares a common lexical
/// root, `skills_dir + relative_path` resolves back to each observed `target_path`
/// (refusing a configured root that is not an ancestor of the observed rows).
pub(crate) fn derive_global_skills_dir(
    tool: &str,
    spec: Option<&GlobalToolSpec>,
    target_paths: &[&str],
) -> String {
    if target_paths.is_empty() {
        return spec
            .and_then(|s| s.configured_skills_dir.as_deref())
            .map(trim_display_dir)
            .filter(|s| !s.is_empty())
            .unwrap_or_default();
    }

    if let Some(configured) = spec.and_then(|s| s.configured_skills_dir.as_deref()) {
        let trimmed = trim_display_dir(configured);
        if is_ancestor_of_all(&trimmed, target_paths) {
            return trimmed;
        }
    }

    let recursive = spec.is_some_and(|s| s.recursive_scan) || tool == "hermes";

    if let Some(rel) = spec.and_then(|s| s.relative_skills_dir.as_deref()) {
        let rel_segments: Vec<&str> = rel.split(['/', '\\']).filter(|s| !s.is_empty()).collect();
        for path in target_paths {
            if let Some(root) = match_ancestor_suffix(path, &rel_segments) {
                if is_ancestor_of_all(&root, target_paths) {
                    return root;
                }
            }
        }
        // Windows Hermes defaults to `%LOCALAPPDATA%\hermes\skills` (no leading dot).
        if let Some(first) = rel_segments.first().and_then(|s| s.strip_prefix('.')) {
            let mut dotless = vec![first];
            dotless.extend_from_slice(&rel_segments[1..]);
            for path in target_paths {
                if let Some(root) = match_ancestor_suffix(path, &dotless) {
                    if is_ancestor_of_all(&root, target_paths) {
                        return root;
                    }
                }
            }
        }
    }

    if recursive {
        for path in target_paths {
            if let Some(root) = match_ancestor_suffix(path, &[tool, "skills"]) {
                if is_ancestor_of_all(&root, target_paths) {
                    return root;
                }
            }
        }
        for path in target_paths {
            if let Some(root) = match_ancestor_suffix(path, &["skills"]) {
                if is_ancestor_of_all(&root, target_paths) {
                    return root;
                }
            }
        }
    }

    if target_paths.len() > 1 {
        if let Some(common) = longest_common_parent_dir(target_paths) {
            if is_ancestor_of_all(&common, target_paths) {
                return common;
            }
        }
    }

    target_paths
        .first()
        .map(|first| lexical_parent_and_leaf(first).0)
        .unwrap_or_default()
}

fn longest_common_parent_dir(paths: &[&str]) -> Option<String> {
    let first = *paths.first()?;
    let (flavor, prefix, first_segs, sep) = split_lexical_path(first);
    if first_segs.is_empty() {
        return None;
    }
    let prefix_ci = flavor.prefix_case_insensitive() || is_windows_prefix(&prefix);
    let seg_ci = flavor.segments_case_insensitive();
    let mut common_len = first_segs.len() - 1;

    for path in &paths[1..] {
        let (other_flavor, other_prefix, other_segs, _) = split_lexical_path(path);
        let pair_prefix_ci = prefix_ci || other_flavor.prefix_case_insensitive();
        let pair_seg_ci = seg_ci && other_flavor.segments_case_insensitive();
        if !prefixes_equal(&prefix, &other_prefix, pair_prefix_ci) || other_segs.is_empty() {
            return None;
        }
        let max = common_len.min(other_segs.len() - 1);
        let mut matched = 0;
        while matched < max
            && segments_equal(&first_segs[matched], &other_segs[matched], pair_seg_ci)
        {
            matched += 1;
        }
        common_len = matched;
    }

    if common_len == 0 && prefix.is_empty() {
        return None;
    }
    Some(join_lexical_path(&prefix, &first_segs[..common_len], sep))
}

/// Compute the normalized POSIX `relative_path` of `target_path` under `skills_dir`.
/// Falls back to the leaf directory name if `target_path` lies outside `skills_dir`.
pub(crate) fn derive_relative_path(skills_dir: &str, target_path: &str) -> String {
    if !skills_dir.is_empty() {
        if let Some(rel) = strip_lexical_prefix(target_path, skills_dir) {
            let normalized = normalize_relative_path(&rel);
            if !normalized.is_empty() {
                return normalized;
            }
        }
    }
    let (_, leaf) = lexical_parent_and_leaf(target_path);
    normalize_relative_path(&leaf)
}

/// Deterministic `deployment_targets.id` for a global agent target.
pub fn global_target_id(agent_key: &str) -> String {
    format!("global:{agent_key}")
}

/// Deterministic `deployment_targets.id` for a project skills directory target.
pub fn project_dir_target_id(project_id: &str, relative_skills_dir: &str) -> String {
    format!(
        "project:{project_id}:{}",
        normalize_relative_path(relative_skills_dir)
    )
}

/// Deterministic `deployment_targets.id` for a linked workspace target.
pub fn linked_workspace_target_id(project_id: &str) -> String {
    format!("linked:{project_id}")
}

/// Deterministic `deployment_targets.id` for an agent instance (e.g. Hermes profile or WSL instance).
pub fn agent_instance_target_id(agent_key: &str, instance_key: &str) -> String {
    format!("instance:{agent_key}:{instance_key}")
}

/// Resolve the effective user home directory while honoring `central_repo`
/// runtime/test overrides so tests and CI sandboxes never touch the real profile.
pub fn effective_home_dir() -> Option<std::path::PathBuf> {
    if let Some(overridden) = crate::core::central_repo::runtime_home_dir_override() {
        return Some(overridden);
    }
    #[cfg(test)]
    {
        crate::core::central_repo::home_base_dir()
            .parent()
            .map(std::path::Path::to_path_buf)
    }
    #[cfg(not(test))]
    {
        dirs::home_dir()
    }
}

/// Build an in-memory preview record for the opt-in shared `~/.agents/skills`
/// write target (`shared:user_agents`) without mutating SQLite.
pub fn preview_shared_user_agents_target() -> Result<DeploymentTargetRecord> {
    let home = effective_home_dir()
        .ok_or_else(|| anyhow::anyhow!("Cannot determine home directory"))?;
    let skills_dir = home.join(".agents").join("skills");
    let now = chrono::Utc::now().timestamp_millis();
    Ok(DeploymentTargetRecord {
        id: SHARED_USER_AGENTS_TARGET_ID.to_string(),
        kind: TargetKind::SharedDir,
        agent_key: SHARED_USER_AGENTS_KEY.to_string(),
        instance_key: None,
        project_id: None,
        display_name: SHARED_USER_AGENTS_DISPLAY_NAME.to_string(),
        skills_dir: skills_dir.to_string_lossy().to_string(),
        disabled_dir: None,
        recursive_scan: false,
        sync_mode_override: None,
        auto_link_identical: false,
        discovery_source: "builtin_shared".to_string(),
        enabled: true,
        hidden: false,
        created_at: now,
        updated_at: now,
    })
}

/// Idempotently ensure the opt-in shared `~/.agents/skills` write target
/// (`shared:user_agents`) exists in SQLite.
///
/// Inserts with `enabled = true` on initial creation and preserves user toggles
/// (`enabled`, `sync_mode_override`, `auto_link_identical`, `hidden`) on later calls.
pub fn ensure_shared_user_agents_target(store: &SkillStore) -> Result<DeploymentTargetRecord> {
    let record = preview_shared_user_agents_target()?;
    store.upsert_discovered_target_preserving_prefs(&record)
}

/// True when `raw` is a WSL UNC path (`\\wsl.localhost\<distro>\...`, `\\wsl$\<distro>\...`,
/// or forward-slash equivalents). Purely lexical — never touches the filesystem or wakes WSL.
pub fn is_wsl_unc_path(raw: &str) -> bool {
    let trimmed = raw.trim();
    if !(trimmed.starts_with(r"\\") || trimmed.starts_with("//")) {
        return false;
    }
    matches!(split_lexical_path(trimmed).0, LexicalPathFlavor::WslUnc)
}

/// Extract the WSL distribution name from a WSL UNC path (purely lexical, never wakes WSL).
pub fn wsl_distro_from_unc_path(raw: &str) -> Option<String> {
    let (flavor, prefix, _, _) = split_lexical_path(raw.trim());
    if flavor != LexicalPathFlavor::WslUnc {
        return None;
    }
    let parts: Vec<&str> = prefix
        .trim_start_matches(['\\', '/'])
        .split(['\\', '/'])
        .filter(|segment| !segment.is_empty())
        .collect();
    parts.get(1).map(|distro| (*distro).to_string())
}

/// Purely lexical check for whether segments beneath `root_path` use native
/// Windows case-insensitive path spelling (`C:\...`, `\\server\share\...`).
/// Prefer [`dir_uses_case_insensitive_fs`] when operating on real local directories.
pub(crate) fn path_uses_case_insensitive_segments(root_path: &str) -> bool {
    split_lexical_path(root_path.trim())
        .0
        .segments_case_insensitive()
}

#[cfg(test)]
type CaseInsensitiveOverrideFn = Box<dyn Fn(&str) -> Option<bool>>;

#[cfg(test)]
thread_local! {
    static TEST_CASE_INSENSITIVE_OVERRIDE: std::cell::RefCell<Option<CaseInsensitiveOverrideFn>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) struct CaseInsensitiveOverrideGuard(());

#[cfg(test)]
impl Drop for CaseInsensitiveOverrideGuard {
    fn drop(&mut self) {
        TEST_CASE_INSENSITIVE_OVERRIDE.with(|slot| *slot.borrow_mut() = None);
    }
}

/// Scoped test hook for simulating case-insensitive APFS, case-sensitive Linux,
/// or mixed sensitive-cache / insensitive-target volumes on any OS (`R2-03`).
#[cfg(test)]
pub(crate) fn set_test_case_insensitive_override(
    f: impl Fn(&str) -> Option<bool> + 'static,
) -> CaseInsensitiveOverrideGuard {
    TEST_CASE_INSENSITIVE_OVERRIDE.with(|slot| *slot.borrow_mut() = Some(Box::new(f)));
    CaseInsensitiveOverrideGuard(())
}

fn toggle_first_ascii_alpha(input: &str) -> Option<String> {
    let mut chars = input.chars();
    let mut prefix = String::with_capacity(input.len());
    while let Some(ch) = chars.next() {
        if ch.is_ascii_alphabetic() {
            let flipped = if ch.is_ascii_lowercase() {
                ch.to_ascii_uppercase()
            } else {
                ch.to_ascii_lowercase()
            };
            prefix.push(flipped);
            prefix.push_str(chars.as_str());
            return Some(prefix);
        }
        prefix.push(ch);
    }
    None
}

#[cfg(unix)]
fn paths_share_unix_inode(a: &std::path::Path, b: &std::path::Path) -> Option<bool> {
    use std::os::unix::fs::MetadataExt;
    let meta_a = std::fs::symlink_metadata(a).ok()?;
    let Ok(meta_b) = std::fs::symlink_metadata(b) else {
        return Some(false);
    };
    Some(meta_a.dev() == meta_b.dev() && meta_a.ino() == meta_b.ino())
}

/// Read-only, zero-disk-write probe of whether a local POSIX path resides on a
/// case-insensitive filesystem (such as default macOS APFS or a casefold mount).
fn probe_posix_case_insensitivity(path: &std::path::Path) -> bool {
    let mut existing = Some(path);
    while let Some(candidate) = existing {
        if std::fs::symlink_metadata(candidate)
            .is_ok_and(|meta| meta.file_type().is_dir())
        {
            break;
        }
        existing = candidate.parent();
    }
    let Some(existing_dir) = existing else {
        return cfg!(target_os = "macos");
    };

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let existing_dev = std::fs::symlink_metadata(existing_dir)
            .ok()
            .map(|meta| meta.dev());

        // Probe children inside `existing_dir` first so a bare mountpoint root
        // (e.g. a case-sensitive volume mounted under case-insensitive `/Volumes`)
        // tests its own filesystem before walking upward.
        if let Ok(entries) = std::fs::read_dir(existing_dir) {
            for entry in entries.flatten() {
                if let Some(name) = entry.file_name().to_str() {
                    if let Some(toggled) = toggle_first_ascii_alpha(name) {
                        let alt = existing_dir.join(toggled);
                        if let Some(same) = paths_share_unix_inode(&entry.path(), &alt) {
                            return same;
                        }
                    }
                }
            }
        }

        let mut cursor = Some(existing_dir);
        while let Some(cur) = cursor {
            if let (Some(parent), Some(name)) =
                (cur.parent(), cur.file_name().and_then(|n| n.to_str()))
            {
                // Stop before crossing a mountpoint boundary onto a parent volume
                // with a different device ID.
                if let (Some(dev), Ok(parent_meta)) =
                    (existing_dev, std::fs::symlink_metadata(parent))
                {
                    if parent_meta.dev() != dev {
                        break;
                    }
                }
                if let Some(toggled) = toggle_first_ascii_alpha(name) {
                    let alt = parent.join(toggled);
                    if let Some(same) = paths_share_unix_inode(cur, &alt) {
                        return same;
                    }
                }
            }
            cursor = cur.parent();
        }
    }

    #[cfg(not(unix))]
    let _ = (existing_dir, toggle_first_ascii_alpha("a"));

    cfg!(target_os = "macos")
}

/// Volume-aware, non-waking case-insensitivity check for a directory path (`R2-03`):
/// - WSL UNC paths (`\\wsl.localhost\...`, `\\wsl$\...`) NEVER wake stopped distros
///   and treat Linux subpaths as case-sensitive (`false`).
/// - Native Windows drives and SMB UNC shares return `true`.
/// - Local POSIX paths run a zero-write read-only inode probe on the deepest existing
///   directory (falling back to `cfg!(target_os = "macos")` if no ASCII-letter
///   component exists to probe).
pub(crate) fn dir_uses_case_insensitive_fs(root_path: &str) -> bool {
    let trimmed = root_path.trim();
    #[cfg(test)]
    if let Some(override_val) = TEST_CASE_INSENSITIVE_OVERRIDE
        .with(|slot| slot.borrow().as_ref().and_then(|f| f(trimmed)))
    {
        return override_val;
    }

    match split_lexical_path(trimmed).0 {
        LexicalPathFlavor::WslUnc => false,
        LexicalPathFlavor::WindowsDrive | LexicalPathFlavor::WindowsUnc => true,
        LexicalPathFlavor::Posix | LexicalPathFlavor::Relative => {
            probe_posix_case_insensitivity(std::path::Path::new(trimmed))
        }
    }
}

/// List all `global_agent` target rows for `tool`, primary (`global:<tool>`) first.
fn list_global_agent_targets_for_tool_in_conn(
    conn: &Connection,
    tool: &str,
) -> rusqlite::Result<Vec<DeploymentTargetRecord>> {
    let primary_id = global_target_id(tool);
    let mut stmt = conn.prepare(&format!(
        "SELECT {TARGET_COLUMNS}
         FROM deployment_targets
         WHERE kind = 'global_agent' AND agent_key = ?1
         ORDER BY CASE WHEN id = ?2 THEN 0 ELSE 1 END, id ASC"
    ))?;
    let rows = stmt.query_map(params![tool, primary_id], map_target_row)?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
}

/// Remove secondary (`instance_key IS NOT NULL`) `global_agent` targets for
/// `tool` once they hold no remaining deployments or tracked entries.
fn prune_empty_secondary_global_targets_in_conn(
    conn: &Connection,
    tool: &str,
) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM deployment_targets
         WHERE kind = 'global_agent'
           AND agent_key = ?1
           AND instance_key IS NOT NULL
           AND NOT EXISTS (SELECT 1 FROM deployments d WHERE d.target_id = deployment_targets.id)
           AND NOT EXISTS (SELECT 1 FROM target_entries e WHERE e.target_id = deployment_targets.id)",
        params![tool],
    )?;
    Ok(())
}

/// Resolve which `global_agent` target row (`(target_id, skills_dir)`) owns
/// `target.target_path` without overwriting `global:<tool>.skills_dir` out from
/// under other skills that live on a different volume/root (M5).
fn resolve_global_target_for_path(
    conn: &Connection,
    target: &SkillTargetRecord,
    spec: Option<&GlobalToolSpec>,
    now: i64,
) -> Result<(String, String)> {
    let primary_id = global_target_id(&target.tool);
    let existing_targets = list_global_agent_targets_for_tool_in_conn(conn, &target.tool)?;
    let primary = existing_targets.iter().find(|t| t.id == primary_id);

    // 1. If the primary target already contains this path, keep its root intact.
    if let Some(primary) = primary {
        if strip_lexical_prefix(&target.target_path, &primary.skills_dir).is_some() {
            let id = ensure_global_deployment_target(
                conn,
                &target.tool,
                spec,
                &primary.skills_dir,
                now,
            )?;
            return Ok((id, primary.skills_dir.clone()));
        }
    }

    // 2. If an existing secondary legacy target already contains this path, keep it
    //    bound there without mutating the primary target's root.
    if let Some(secondary) = existing_targets
        .iter()
        .filter(|t| t.id != primary_id)
        .find(|t| strip_lexical_prefix(&target.target_path, &t.skills_dir).is_some())
    {
        let id = ensure_secondary_legacy_global_target(
            conn,
            &target.tool,
            spec,
            &secondary.skills_dir,
            now,
        )?;
        return Ok((id, secondary.skills_dir.clone()));
    }

    // 3. Otherwise derive the root from the incoming path. Only rewrite `global:<tool>`
    //    if no other skill remains deployed on `global:<tool>` outside the new root.
    let derived_dir =
        derive_global_skills_dir(&target.tool, spec, &[target.target_path.as_str()]);
    let primary_has_other_outside_skill = if let Some(primary) = primary {
        list_deployments_for_target_in_conn(conn, &primary.id)?
            .into_iter()
            .any(|dep| {
                dep.skill_id != target.skill_id
                    && strip_lexical_prefix(&dep.target_path, &derived_dir).is_none()
            })
    } else {
        false
    };

    if primary_has_other_outside_skill {
        let id = ensure_secondary_legacy_global_target(conn, &target.tool, spec, &derived_dir, now)?;
        return Ok((id, derived_dir));
    }

    let id = ensure_global_deployment_target(conn, &target.tool, spec, &derived_dir, now)?;
    Ok((id, derived_dir))
}

/// Ensure a `deployment_targets` row exists for a global agent tool and upsert
/// the corresponding `deployments` row inside an active SQLite transaction.
pub(crate) fn sync_global_target_deployment(
    conn: &Connection,
    target: &SkillTargetRecord,
    previous_target_path: Option<&str>,
    specs: &HashMap<String, GlobalToolSpec>,
    now: i64,
) -> Result<()> {
    let _ = sync_global_target_deployment_with_oid(
        conn,
        target,
        previous_target_path,
        specs,
        now,
        None,
        false,
    )?;
    Ok(())
}

pub(crate) fn sync_global_target_deployment_with_oid(
    conn: &Connection,
    target: &SkillTargetRecord,
    previous_target_path: Option<&str>,
    specs: &HashMap<String, GlobalToolSpec>,
    now: i64,
    deployed_tree_oid: Option<&str>,
    overwrite_tree_oid: bool,
) -> Result<DeploymentRecord> {
    let spec = specs.get(&target.tool);
    let (target_id, skills_dir) = resolve_global_target_for_path(conn, target, spec, now)?;
    let relative_path = derive_relative_path(&skills_dir, &target.target_path);

    // Clean up any stale deployment row on another `global_agent` target for
    // the same `(skill_id, tool)` when the legacy row moves to a different root.
    conn.execute(
        "DELETE FROM deployments
         WHERE skill_id = ?1
           AND target_id != ?2
           AND target_id IN (
               SELECT id FROM deployment_targets
               WHERE kind = 'global_agent' AND agent_key = ?3
           )",
        params![target.skill_id, target_id, target.tool],
    )?;

    if let Some(old_path) = previous_target_path {
        if !same_platform_path(old_path, &target.target_path) {
            let case_insensitive = split_lexical_path(&target.target_path)
                .0
                .segments_case_insensitive();
            delete_non_matching_deployments_in_target(
                conn,
                &target.skill_id,
                &target_id,
                Some(std::path::Path::new(&skills_dir)),
                &relative_path,
                case_insensitive,
            )?;
        }
    }

    let saved = upsert_deployment_in_conn(
        conn,
        &DeploymentRecord {
            id: target.id.clone(),
            skill_id: target.skill_id.clone(),
            target_id,
            relative_path,
            target_path: target.target_path.clone(),
            mode: target.mode.clone(),
            enabled: true,
            status: target.status.clone(),
            synced_at: target.synced_at,
            last_error: target.last_error.clone(),
            source_hash: target.source_hash.clone(),
            deployed_tree_oid: deployed_tree_oid.map(str::to_string),
        },
        overwrite_tree_oid,
    )?;

    prune_empty_secondary_global_targets_in_conn(conn, &target.tool)?;
    Ok(saved)
}

/// Ensure the logical `global:<tool>` row exists in `deployment_targets`.
/// Each global reader owns its own row (even when sharing `~/.agents/skills`),
/// so updating or removing one reader never mutates or cascades another reader
/// or a project/linked target.
pub(crate) fn ensure_global_deployment_target(
    conn: &Connection,
    tool: &str,
    spec: Option<&GlobalToolSpec>,
    skills_dir: &str,
    now: i64,
) -> Result<String> {
    let id = global_target_id(tool);
    let display_name = spec.map(|s| s.display_name.as_str()).unwrap_or(tool);
    let recursive_scan = spec.is_some_and(|s| s.recursive_scan) || tool == "hermes";
    let discovery_source = if spec.is_some_and(|s| s.is_custom) {
        "custom_tool"
    } else {
        "builtin"
    };
    let enabled = spec.map(|s| s.enabled).unwrap_or(true);
    let effective_skills_dir = if skills_dir.trim().is_empty() {
        format!("global://{tool}")
    } else {
        trim_display_dir(skills_dir)
    };
    let normalized_skills_dir = normalize_platform_dir_key(&effective_skills_dir);

    if conn
        .query_row(
            "SELECT id FROM deployment_targets WHERE id = ?1",
            params![id],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .is_some()
    {
        if !skills_dir.trim().is_empty() {
            conn.execute(
                "UPDATE deployment_targets
                 SET skills_dir = ?1, normalized_skills_dir = ?2, display_name = ?3,
                     recursive_scan = ?4, discovery_source = ?5, enabled = ?6, updated_at = ?7
                 WHERE id = ?8",
                params![
                    effective_skills_dir,
                    normalized_skills_dir,
                    display_name,
                    i32::from(recursive_scan),
                    discovery_source,
                    i32::from(enabled),
                    now,
                    id,
                ],
            )?;
        }
        return Ok(id);
    }

    conn.execute(
        "INSERT INTO deployment_targets (
            id, kind, agent_key, instance_key, project_id, display_name, skills_dir,
            normalized_skills_dir, disabled_dir, recursive_scan, sync_mode_override,
            auto_link_identical, discovery_source, enabled, hidden, created_at, updated_at
         )
         VALUES (?1, 'global_agent', ?2, NULL, NULL, ?3, ?4, ?5, NULL, ?6, NULL, 0, ?7, ?8, 0, ?9, ?9)",
        params![
            id,
            tool,
            display_name,
            effective_skills_dir,
            normalized_skills_dir,
            i32::from(recursive_scan),
            discovery_source,
            i32::from(enabled),
            now,
        ],
    )?;
    Ok(id)
}

/// Ensure a deterministic secondary `global_agent` row (`global:<tool>:legacy:<hash8>`)
/// for out-of-root / other-volume legacy `skill_targets` rows during migration (M5).
pub(crate) fn ensure_secondary_legacy_global_target(
    conn: &Connection,
    tool: &str,
    spec: Option<&GlobalToolSpec>,
    skills_dir: &str,
    now: i64,
) -> Result<String> {
    let effective_skills_dir = trim_display_dir(skills_dir);
    let normalized_skills_dir = normalize_platform_dir_key(&effective_skills_dir);
    let hash_hex = hex::encode(Sha256::digest(normalized_skills_dir.as_bytes()));
    let hash8 = &hash_hex[..8];
    let instance_key = format!("legacy:{hash8}");
    let id = format!("global:{tool}:{instance_key}");

    let display_name = spec.map(|s| s.display_name.as_str()).unwrap_or(tool);
    let recursive_scan = spec.is_some_and(|s| s.recursive_scan) || tool == "hermes";
    let discovery_source = if spec.is_some_and(|s| s.is_custom) {
        "custom_tool"
    } else {
        "builtin"
    };
    let enabled = spec.map(|s| s.enabled).unwrap_or(true);

    conn.execute(
        "INSERT INTO deployment_targets (
            id, kind, agent_key, instance_key, project_id, display_name, skills_dir,
            normalized_skills_dir, disabled_dir, recursive_scan, sync_mode_override,
            auto_link_identical, discovery_source, enabled, hidden, created_at, updated_at
         )
         VALUES (?1, 'global_agent', ?2, ?3, NULL, ?4, ?5, ?6, NULL, ?7, NULL, 0, ?8, ?9, 0, ?10, ?10)
         ON CONFLICT(id) DO UPDATE SET
            skills_dir = excluded.skills_dir,
            normalized_skills_dir = excluded.normalized_skills_dir,
            display_name = excluded.display_name,
            recursive_scan = excluded.recursive_scan,
            discovery_source = excluded.discovery_source,
            enabled = excluded.enabled,
            updated_at = excluded.updated_at",
        params![
            id,
            tool,
            instance_key,
            display_name,
            effective_skills_dir,
            normalized_skills_dir,
            i32::from(recursive_scan),
            discovery_source,
            i32::from(enabled),
            now,
        ],
    )?;
    Ok(id)
}

pub(crate) fn delete_global_target_deployment(
    conn: &Connection,
    skill_id: &str,
    tool: &str,
) -> Result<()> {
    conn.execute(
        "DELETE FROM deployments
         WHERE skill_id = ?1
           AND target_id IN (
               SELECT id FROM deployment_targets
               WHERE kind = 'global_agent' AND agent_key = ?2
           )",
        params![skill_id, tool],
    )?;
    prune_empty_secondary_global_targets_in_conn(conn, tool)?;
    Ok(())
}

/// Canonical lookup key for a skill's relative path under a target root (`R2-03`).
///
/// Normalizes `\` to `/` and trims surrounding slashes. When `case_insensitive`
/// is `true`, applies Unicode NFC normalization followed by Unicode case folding
/// (`caseless::default_case_fold_str`), matching `merge_plan::fold_merge_path`.
pub(crate) fn fold_relative_path_for_fs(rel: &str, case_insensitive: bool) -> String {
    let normalized = normalize_relative_path(rel);
    if case_insensitive {
        if normalized.is_ascii() {
            return normalized.to_ascii_lowercase();
        }
        let nfc: String = normalized.nfc().collect();
        caseless::default_case_fold_str(&nfc)
    } else {
        normalized
    }
}

/// Compares physical directory identity for two normalized relative paths under `skills_dir`.
///
/// - Returns `Some(true)` when `norm_a == norm_b` or both exist on disk and refer to the
///   same physical directory entry (e.g. `Manual` vs `manual` on NTFS, or NFC vs NFD on APFS).
/// - Returns `Some(false)` when both exist as distinct entries (e.g. coexisting NTFS `Straße`
///   vs `STRASSE` or NFC `caf\u{e9}` vs NFD `cafe\u{301}`), OR when one path exists and the
///   other returns `NotFound` (proving the live volume does not alias the two spellings).
/// - Returns `None` only when both paths are absent or a non-`NotFound` I/O error occurs.
fn physical_entry_identity_on_disk(
    skills_dir: &std::path::Path,
    norm_a: &str,
    norm_b: &str,
) -> Option<bool> {
    if norm_a == norm_b {
        return Some(true);
    }

    let path_a = skills_dir.join(norm_a);
    let path_b = skills_dir.join(norm_b);
    let (meta_a, meta_b) = match (
        std::fs::symlink_metadata(&path_a),
        std::fs::symlink_metadata(&path_b),
    ) {
        (Ok(meta_a), Ok(meta_b)) => (meta_a, meta_b),
        (Ok(_), Err(err)) | (Err(err), Ok(_))
            if err.kind() == std::io::ErrorKind::NotFound =>
        {
            return Some(false);
        }
        _ => return None,
    };

    let is_link = |path: &std::path::Path, meta: &std::fs::Metadata| {
        meta.file_type().is_symlink()
            || matches!(
                super::sync_engine::entry_kind(path),
                Ok(super::sync_engine::EntryKind::Symlink
                    | super::sync_engine::EntryKind::Junction)
            )
    };

    // For symlinks/junctions, `canonicalize` follows link targets and could conflate
    // two distinct links pointing at the same central library skill. Compare their
    // canonical parent directory and on-disk directory entry names instead.
    if is_link(&path_a, &meta_a) || is_link(&path_b, &meta_b) {
        let (Some(parent_a), Some(parent_b), Some(name_a), Some(name_b)) = (
            path_a.parent(),
            path_b.parent(),
            path_a.file_name().and_then(|n| n.to_str()),
            path_b.file_name().and_then(|n| n.to_str()),
        ) else {
            return None;
        };
        let (Ok(canon_parent_a), Ok(canon_parent_b)) =
            (dunce::canonicalize(parent_a), dunce::canonicalize(parent_b))
        else {
            return None;
        };
        if canon_parent_a != canon_parent_b {
            return Some(false);
        }
        if name_a == name_b {
            return Some(true);
        }
        if let Ok(entries) = std::fs::read_dir(&canon_parent_a) {
            let mut saw_a = false;
            let mut saw_b = false;
            for entry in entries.flatten() {
                if let Some(entry_name) = entry.file_name().to_str() {
                    if entry_name == name_a {
                        saw_a = true;
                    }
                    if entry_name == name_b {
                        saw_b = true;
                    }
                }
            }
            if saw_a && saw_b {
                return Some(false);
            }
        }
        return Some(true);
    }

    match (dunce::canonicalize(&path_a), dunce::canonicalize(&path_b)) {
        (Ok(canon_a), Ok(canon_b)) => Some(canon_a == canon_b),
        _ => None,
    }
}

/// Returns `true` when both `a` and `b` exist under `skills_dir` and resolve to the
/// same physical directory entry (e.g. `Manual` vs `manual` on NTFS), and `false`
/// when either is absent or they are distinct coexisting directories.
pub(crate) fn paths_are_physical_aliases_on_disk(
    skills_dir: &std::path::Path,
    a: &str,
    b: &str,
) -> bool {
    let norm_a = normalize_relative_path(a);
    let norm_b = normalize_relative_path(b);
    physical_entry_identity_on_disk(skills_dir, &norm_a, &norm_b) == Some(true)
}

/// Returns `true` when `a` and `b` are exact normalized matches, or (under
/// `case_insensitive`) share a folded key AND `skills_dir` confirms on disk that
/// both spellings alias the exact same physical directory entry (`Some(true)`).
///
/// Unlike `same_target_relative_path`, this never falls back to `true` when
/// `skills_dir` is `None` or either path is absent/unreadable, so vanished or
/// offline differently-spelled siblings never collide.
pub(crate) fn exact_or_confirmed_physical_alias(
    skills_dir: Option<&std::path::Path>,
    a: &str,
    b: &str,
    case_insensitive: bool,
) -> bool {
    let norm_a = normalize_relative_path(a);
    let norm_b = normalize_relative_path(b);
    if norm_a == norm_b {
        return true;
    }
    if !case_insensitive {
        return false;
    }
    if fold_relative_path_for_fs(&norm_a, true) != fold_relative_path_for_fs(&norm_b, true) {
        return false;
    }
    skills_dir
        .is_some_and(|root| physical_entry_identity_on_disk(root, &norm_a, &norm_b) == Some(true))
}

/// Returns `true` if `a` and `b` refer to the same skill slot under `skills_dir`.
///
/// Exact normalized paths always match. Under `case_insensitive`, differently-spelled
/// paths with the same folded key check physical directory identity on disk so
/// distinct coexisting or one-absent NTFS/APFS siblings (`Straße` vs `STRASSE`,
/// NFC `caf\u{e9}` vs NFD `cafe\u{301}`) return `false`, falling back to `true`
/// only when `skills_dir` is unavailable or both paths are absent/unreadable.
pub(crate) fn same_target_relative_path(
    skills_dir: Option<&std::path::Path>,
    a: &str,
    b: &str,
    case_insensitive: bool,
) -> bool {
    let norm_a = normalize_relative_path(a);
    let norm_b = normalize_relative_path(b);
    if norm_a == norm_b {
        return true;
    }
    if !case_insensitive {
        return false;
    }
    if fold_relative_path_for_fs(&norm_a, true) != fold_relative_path_for_fs(&norm_b, true) {
        return false;
    }
    let Some(root) = skills_dir else {
        return true;
    };
    physical_entry_identity_on_disk(root, &norm_a, &norm_b).unwrap_or(true)
}

fn delete_non_matching_deployments_in_target(
    conn: &Connection,
    skill_id: &str,
    target_id: &str,
    skills_dir: Option<&std::path::Path>,
    keep_relative_path: &str,
    case_insensitive: bool,
) -> rusqlite::Result<()> {
    if !case_insensitive {
        conn.execute(
            "DELETE FROM deployments
             WHERE skill_id = ?1 AND target_id = ?2 AND relative_path != ?3",
            params![skill_id, target_id, keep_relative_path],
        )?;
        return Ok(());
    }
    let stale_ids: Vec<String> = {
        let mut stmt = conn.prepare(
            "SELECT id, relative_path FROM deployments WHERE skill_id = ?1 AND target_id = ?2",
        )?;
        let rows = stmt.query_map(params![skill_id, target_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .filter(|(_, rel)| !same_target_relative_path(skills_dir, rel, keep_relative_path, true))
            .map(|(id, _)| id)
            .collect()
    };
    for stale_id in stale_ids {
        conn.execute("DELETE FROM deployments WHERE id = ?1", params![stale_id])?;
    }
    Ok(())
}

fn deployment_uses_case_insensitive_rel_paths(
    conn: &Connection,
    deployment: &DeploymentRecord,
) -> bool {
    let target_path = deployment.target_path.trim();
    if !target_path.is_empty() {
        return dir_uses_case_insensitive_fs(target_path);
    }
    conn.query_row(
        "SELECT skills_dir FROM deployment_targets WHERE id = ?1",
        params![deployment.target_id],
        |row| row.get::<_, String>(0),
    )
    .optional()
    .ok()
    .flatten()
    .is_some_and(|skills_dir| dir_uses_case_insensitive_fs(&skills_dir))
}

pub(crate) fn upsert_deployment_in_conn(
    conn: &Connection,
    deployment: &DeploymentRecord,
    overwrite_tree_oid: bool,
) -> Result<DeploymentRecord> {
    let relative_path = normalize_relative_path(&deployment.relative_path);
    let case_insensitive = deployment_uses_case_insensitive_rel_paths(conn, deployment);

    let matched: Option<(String, Option<String>, Vec<String>)> = if !case_insensitive {
        conn.query_row(
            "SELECT id, deployed_tree_oid
             FROM deployments
             WHERE skill_id = ?1 AND target_id = ?2 AND relative_path = ?3",
            params![deployment.skill_id, deployment.target_id, relative_path],
            |row| Ok((row.get(0)?, row.get(1)?, Vec::new())),
        )
        .optional()?
    } else {
        let skills_dir: Option<String> = conn
            .query_row(
                "SELECT skills_dir FROM deployment_targets WHERE id = ?1",
                params![deployment.target_id],
                |row| row.get(0),
            )
            .optional()?;
        let skills_root = skills_dir.as_deref().map(std::path::Path::new);
        let mut all_rows: Vec<(String, String, Option<String>)> = {
            let mut stmt = conn.prepare(
                "SELECT id, relative_path, deployed_tree_oid
                 FROM deployments
                 WHERE skill_id = ?1 AND target_id = ?2
                 ORDER BY id ASC",
            )?;
            let rows = stmt.query_map(params![deployment.skill_id, deployment.target_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };

        // Match exact normalized relative_path first, then exact deployment.id within
        // the same `(skill_id, target_id)`, and fall back to a differently-spelled row
        // only when disk confirms both spellings alias the same physical directory.
        let winner_idx = all_rows
            .iter()
            .position(|(_, rel, _)| normalize_relative_path(rel) == relative_path)
            .or_else(|| {
                (!deployment.id.is_empty())
                    .then(|| all_rows.iter().position(|(id, _, _)| id == &deployment.id))
                    .flatten()
            })
            .or_else(|| {
                all_rows.iter().position(|(_, rel, _)| {
                    exact_or_confirmed_physical_alias(skills_root, rel, &relative_path, true)
                })
            });

        if let Some(idx) = winner_idx {
            let (winner_id, _, winner_oid) = all_rows.remove(idx);
            let duplicate_ids: Vec<String> = all_rows
                .into_iter()
                .filter(|(_, rel, _)| {
                    exact_or_confirmed_physical_alias(skills_root, rel, &relative_path, true)
                })
                .map(|(id, _, _)| id)
                .collect();
            Some((winner_id, winner_oid, duplicate_ids))
        } else {
            None
        }
    };

    if let Some((existing_id, existing_oid, duplicate_ids)) = matched {
        for dup_id in duplicate_ids {
            conn.execute("DELETE FROM deployments WHERE id = ?1", params![dup_id])?;
        }
        let tree_oid = if overwrite_tree_oid {
            deployment.deployed_tree_oid.clone()
        } else {
            deployment.deployed_tree_oid.clone().or(existing_oid)
        };
        conn.execute(
            "UPDATE deployments
             SET relative_path = ?1, target_path = ?2, mode = ?3, enabled = ?4, status = ?5,
                 synced_at = ?6, last_error = ?7, source_hash = ?8, deployed_tree_oid = ?9
             WHERE id = ?10",
            params![
                relative_path,
                deployment.target_path,
                deployment.mode,
                i32::from(deployment.enabled),
                deployment.status,
                deployment.synced_at,
                deployment.last_error,
                deployment.source_hash,
                tree_oid,
                existing_id,
            ],
        )?;
        let mut updated = deployment.clone();
        updated.id = existing_id;
        updated.relative_path = relative_path;
        updated.deployed_tree_oid = tree_oid;
        bump_target_mutation_epoch_in_conn(conn, &updated.target_id)?;
        return Ok(updated);
    }

    let id_taken: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM deployments WHERE id = ?1)",
        params![deployment.id],
        |row| row.get(0),
    )?;
    let persisted_id = if id_taken || deployment.id.is_empty() {
        uuid::Uuid::new_v4().to_string()
    } else {
        deployment.id.clone()
    };

    conn.execute(
        "INSERT INTO deployments (
            id, skill_id, target_id, relative_path, target_path, mode, enabled,
            status, synced_at, last_error, source_hash, deployed_tree_oid
         )
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        params![
            persisted_id,
            deployment.skill_id,
            deployment.target_id,
            relative_path,
            deployment.target_path,
            deployment.mode,
            i32::from(deployment.enabled),
            deployment.status,
            deployment.synced_at,
            deployment.last_error,
            deployment.source_hash,
            deployment.deployed_tree_oid,
        ],
    )?;

    let mut inserted = deployment.clone();
    inserted.id = persisted_id;
    inserted.relative_path = relative_path;
    bump_target_mutation_epoch_in_conn(conn, &inserted.target_id)?;
    Ok(inserted)
}

/// Upsert a deployment and, when its parent target is a `global_agent`,
/// keep the legacy `skill_targets` projection synchronized inside the same transaction.
pub(crate) fn upsert_deployment_with_legacy_sync_in_conn(
    conn: &Connection,
    deployment: &DeploymentRecord,
    overwrite_tree_oid: bool,
) -> rusqlite::Result<DeploymentRecord> {
    let saved = upsert_deployment_in_conn(conn, deployment, overwrite_tree_oid).map_err(|err| {
        rusqlite::Error::ToSqlConversionFailure(Box::new(std::io::Error::other(err.to_string())))
    })?;

    let global_agent: Option<String> = conn
        .query_row(
            "SELECT agent_key FROM deployment_targets WHERE id = ?1 AND kind = 'global_agent'",
            params![saved.target_id],
            |row| row.get(0),
        )
        .optional()?;

    if let Some(tool) = global_agent {
        // Legacy `skill_targets.mode` only models `"symlink"` and `"copy"`;
        // project `"junction"` -> `"symlink"` while preserving `"junction"` in
        // unified `deployments.mode` (`AGY-W2-7`).
        let legacy_mode = if saved.mode == "junction" {
            "symlink"
        } else {
            saved.mode.as_str()
        };
        conn.execute(
            "INSERT INTO skill_targets (
                id, skill_id, tool, target_path, mode, status, synced_at, last_error, source_hash
             )
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(skill_id, tool) DO UPDATE SET
                target_path = excluded.target_path,
                mode = excluded.mode,
                status = excluded.status,
                synced_at = excluded.synced_at,
                last_error = excluded.last_error,
                source_hash = excluded.source_hash",
            params![
                saved.id,
                saved.skill_id,
                tool,
                saved.target_path,
                legacy_mode,
                saved.status,
                saved.synced_at,
                saved.last_error,
                saved.source_hash,
            ],
        )?;
    }

    Ok(saved)
}

/// Scanner/observation-safe deployment upsert (`CODEX-W8-W2-6`):
/// Always updates the owning `deployments` row, while synchronizing the legacy
/// one-row `skill_targets` projection ONLY when:
/// 1. An existing `skill_targets` row for `(skill_id, tool)` already points to
///    this exact or physically identical placement (updating `mode`, `status`,
///    `synced_at`, `last_error`, `source_hash` without altering `id` or
///    `target_path`), OR
/// 2. No `skill_targets` row exists yet for `(skill_id, tool)` AND this target
///    is the primary `GlobalAgent` target (`instance_key IS NULL`).
pub(crate) fn upsert_deployment_observation_with_scoped_legacy_sync_in_conn(
    conn: &Connection,
    deployment: &DeploymentRecord,
    overwrite_tree_oid: bool,
) -> rusqlite::Result<DeploymentRecord> {
    let saved = upsert_deployment_in_conn(conn, deployment, overwrite_tree_oid).map_err(|err| {
        rusqlite::Error::ToSqlConversionFailure(Box::new(std::io::Error::other(err.to_string())))
    })?;

    let global_agent: Option<(String, Option<String>)> = conn
        .query_row(
            "SELECT agent_key, instance_key FROM deployment_targets WHERE id = ?1 AND kind = 'global_agent'",
            params![saved.target_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;

    if let Some((tool, instance_key)) = global_agent {
        let legacy_mode = if saved.mode == "junction" {
            "symlink"
        } else {
            saved.mode.as_str()
        };
        let existing_legacy: Option<(String, String)> = conn
            .query_row(
                "SELECT id, target_path FROM skill_targets WHERE skill_id = ?1 AND tool = ?2",
                params![saved.skill_id, tool],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;

        if let Some((legacy_id, legacy_path)) = existing_legacy {
            let same_placement = legacy_path == saved.target_path
                || crate::core::skill_identity::same_physical_entry_non_waking(
                    std::path::Path::new(&legacy_path),
                    std::path::Path::new(&saved.target_path),
                );
            if same_placement {
                conn.execute(
                    "UPDATE skill_targets
                     SET mode = ?1, status = ?2, synced_at = ?3, last_error = ?4, source_hash = ?5
                     WHERE id = ?6",
                    params![
                        legacy_mode,
                        saved.status,
                        saved.synced_at,
                        saved.last_error,
                        saved.source_hash,
                        legacy_id,
                    ],
                )?;
            }
        } else if instance_key.is_none() {
            conn.execute(
                "INSERT INTO skill_targets (
                    id, skill_id, tool, target_path, mode, status, synced_at, last_error, source_hash
                 )
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    saved.id,
                    saved.skill_id,
                    tool,
                    saved.target_path,
                    legacy_mode,
                    saved.status,
                    saved.synced_at,
                    saved.last_error,
                    saved.source_hash,
                ],
            )?;
        }
    }

    Ok(saved)
}

const TARGET_ENTRY_EXPLICIT_DISPOSITIONS_KEY: &str = "target_entry_explicit_dispositions";
const TARGET_ENTRY_BROKEN_LINK_IDENTITIES_KEY: &str = "target_entry_broken_link_identities";
const TARGET_LAST_SCAN_INCOMPLETE_KEY: &str = "target_last_scan_incomplete";

/// Scan-time physical identity of a `BrokenLink` `target_entries` row stored in
/// the device-local `settings` table (no `v11` DDL change) so broken-link
/// cleanup refuses if a dangling link is replaced at the exact same path with
/// the exact same destination (`CODEX-W8-W2-2`, `CODEX-W8-W2-15`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredBrokenLinkIdentity {
    pub parent_physical_id: String,
    pub leaf_physical_id: String,
    pub entry_kind: String, // "symlink" | "junction"
    pub found_path: String,
    pub link_target: String,
    /// Rename-invariant leaf symlink identity fingerprint captured atomically
    /// with `leaf_physical_id` at scan time (`sm-a9m`, `CODEX-SMA9M-1`,
    /// `CODEX-SMA9M-2`):
    /// - Linux: `mtime` + optional `statx` `btime` + optional unprivileged
    ///   `name_to_handle_at` opaque file handle (`;fh=<type>:<hex>`, encoding
    ///   `i_generation` on `ext4`/`xfs`/`btrfs`/`tmpfs`/`f2fs` so even same-tick
    ///   inode reuse is caught; omitted deterministically on `EOPNOTSUPP`).
    /// - Other Unix (macOS): `mtime` + optional `btime` from a single
    ///   `symlink_metadata` call.
    /// - Windows: `creation_time` + `last_write_time` from the same
    ///   `BY_HANDLE_FILE_INFORMATION` handle as `leaf_physical_id`.
    /// `None` is reserved strictly for legacy rows persisted before this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leaf_timestamp_fingerprint: Option<String>,
}

impl StoredBrokenLinkIdentity {
    /// Returns `true` when the live leaf timestamp fingerprint matches the
    /// scan-time fingerprint, or when a legacy pre-upgrade row omitted it.
    pub fn matches_leaf_timestamp_fingerprint(&self, live: Option<&str>) -> bool {
        match self.leaf_timestamp_fingerprint.as_deref() {
            Some(expected) => live == Some(expected),
            None => true,
        }
    }
}

pub(crate) fn read_broken_link_identities_in_conn(
    conn: &Connection,
) -> rusqlite::Result<BTreeMap<String, StoredBrokenLinkIdentity>> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value FROM settings WHERE key = ?1",
            params![TARGET_ENTRY_BROKEN_LINK_IDENTITIES_KEY],
            |row| row.get(0),
        )
        .optional()?;
    Ok(raw
        .and_then(|json| {
            serde_json::from_str::<BTreeMap<String, StoredBrokenLinkIdentity>>(&json).ok()
        })
        .unwrap_or_default())
}

fn write_broken_link_identities_in_conn(
    conn: &Connection,
    map: &BTreeMap<String, StoredBrokenLinkIdentity>,
) -> rusqlite::Result<()> {
    if map.is_empty() {
        conn.execute(
            "DELETE FROM settings WHERE key = ?1",
            params![TARGET_ENTRY_BROKEN_LINK_IDENTITIES_KEY],
        )?;
        return Ok(());
    }
    let json = serde_json::to_string(map).map_err(|err| {
        rusqlite::Error::ToSqlConversionFailure(Box::new(std::io::Error::other(err.to_string())))
    })?;
    conn.execute(
        "INSERT INTO settings (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![TARGET_ENTRY_BROKEN_LINK_IDENTITIES_KEY, json],
    )?;
    Ok(())
}

pub(crate) fn upsert_broken_link_identity_in_conn(
    conn: &Connection,
    entry_id: &str,
    identity: &StoredBrokenLinkIdentity,
) -> rusqlite::Result<()> {
    let mut map = read_broken_link_identities_in_conn(conn)?;
    map.insert(entry_id.to_string(), identity.clone());
    write_broken_link_identities_in_conn(conn, &map)
}

pub(crate) fn prune_broken_link_identities_in_conn(
    conn: &Connection,
    entry_ids: &[String],
) -> rusqlite::Result<()> {
    if entry_ids.is_empty() {
        return Ok(());
    }
    let mut map = read_broken_link_identities_in_conn(conn)?;
    let mut changed = false;
    for id in entry_ids {
        if map.remove(id).is_some() {
            changed = true;
        }
    }
    if changed {
        write_broken_link_identities_in_conn(conn, &map)?;
    }
    Ok(())
}

pub(crate) fn read_incomplete_scan_targets_in_conn(
    conn: &Connection,
) -> rusqlite::Result<BTreeSet<String>> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value FROM settings WHERE key = ?1",
            params![TARGET_LAST_SCAN_INCOMPLETE_KEY],
            |row| row.get(0),
        )
        .optional()?;
    Ok(raw
        .and_then(|json| serde_json::from_str::<BTreeSet<String>>(&json).ok())
        .unwrap_or_default())
}

fn write_incomplete_scan_targets_in_conn(
    conn: &Connection,
    set: &BTreeSet<String>,
) -> rusqlite::Result<()> {
    if set.is_empty() {
        conn.execute(
            "DELETE FROM settings WHERE key = ?1",
            params![TARGET_LAST_SCAN_INCOMPLETE_KEY],
        )?;
        return Ok(());
    }
    let json = serde_json::to_string(set).map_err(|err| {
        rusqlite::Error::ToSqlConversionFailure(Box::new(std::io::Error::other(err.to_string())))
    })?;
    conn.execute(
        "INSERT INTO settings (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![TARGET_LAST_SCAN_INCOMPLETE_KEY, json],
    )?;
    Ok(())
}

pub(crate) fn set_target_scan_incomplete_in_conn(
    conn: &Connection,
    target_id: &str,
    incomplete: bool,
) -> rusqlite::Result<()> {
    let mut set = read_incomplete_scan_targets_in_conn(conn)?;
    let changed = if incomplete {
        set.insert(target_id.to_string())
    } else {
        set.remove(target_id)
    };
    if changed {
        write_incomplete_scan_targets_in_conn(conn, &set)?;
    }
    Ok(())
}

pub(crate) fn read_explicit_entry_dispositions_in_conn(
    conn: &Connection,
) -> rusqlite::Result<BTreeMap<String, String>> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value FROM settings WHERE key = ?1",
            params![TARGET_ENTRY_EXPLICIT_DISPOSITIONS_KEY],
            |row| row.get(0),
        )
        .optional()?;
    Ok(raw
        .and_then(|json| serde_json::from_str::<BTreeMap<String, String>>(&json).ok())
        .unwrap_or_default())
}

fn write_explicit_entry_dispositions_in_conn(
    conn: &Connection,
    map: &BTreeMap<String, String>,
) -> rusqlite::Result<()> {
    if map.is_empty() {
        conn.execute(
            "DELETE FROM settings WHERE key = ?1",
            params![TARGET_ENTRY_EXPLICIT_DISPOSITIONS_KEY],
        )?;
        return Ok(());
    }
    let json = serde_json::to_string(map).map_err(|err| {
        rusqlite::Error::ToSqlConversionFailure(Box::new(std::io::Error::other(err.to_string())))
    })?;
    conn.execute(
        "INSERT INTO settings (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![TARGET_ENTRY_EXPLICIT_DISPOSITIONS_KEY, json],
    )?;
    Ok(())
}

pub(crate) fn record_explicit_entry_disposition_in_conn(
    conn: &Connection,
    entry_id: &str,
    disposition: UserDisposition,
) -> rusqlite::Result<()> {
    let mut map = read_explicit_entry_dispositions_in_conn(conn)?;
    map.insert(entry_id.to_string(), disposition.as_str().to_string());
    write_explicit_entry_dispositions_in_conn(conn, &map)
}

pub(crate) fn prune_explicit_entry_dispositions_in_conn(
    conn: &Connection,
    entry_ids: &[String],
) -> rusqlite::Result<()> {
    if entry_ids.is_empty() {
        return Ok(());
    }
    let mut map = read_explicit_entry_dispositions_in_conn(conn)?;
    let mut changed = false;
    for id in entry_ids {
        if map.remove(id).is_some() {
            changed = true;
        }
    }
    if changed {
        write_explicit_entry_dispositions_in_conn(conn, &map)?;
    }
    Ok(())
}

fn map_target_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<DeploymentTargetRecord> {
    let kind_raw: String = row.get(1)?;
    let kind = TargetKind::parse(&kind_raw).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(
            1,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                err.to_string(),
            )),
        )
    })?;
    Ok(DeploymentTargetRecord {
        id: row.get(0)?,
        kind,
        agent_key: row.get(2)?,
        instance_key: row.get(3)?,
        project_id: row.get(4)?,
        display_name: row.get(5)?,
        skills_dir: row.get(6)?,
        disabled_dir: row.get(7)?,
        recursive_scan: row.get::<_, i32>(8)? != 0,
        sync_mode_override: row.get(9)?,
        auto_link_identical: row.get::<_, i32>(10)? != 0,
        discovery_source: row.get(11)?,
        enabled: row.get::<_, i32>(12)? != 0,
        hidden: row.get::<_, i32>(13)? != 0,
        created_at: row.get(14)?,
        updated_at: row.get(15)?,
    })
}

fn map_deployment_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<DeploymentRecord> {
    Ok(DeploymentRecord {
        id: row.get(0)?,
        skill_id: row.get(1)?,
        target_id: row.get(2)?,
        relative_path: row.get(3)?,
        target_path: row.get(4)?,
        mode: row.get(5)?,
        enabled: row.get::<_, i32>(6)? != 0,
        status: row.get(7)?,
        synced_at: row.get(8)?,
        last_error: row.get(9)?,
        source_hash: row.get(10)?,
        deployed_tree_oid: row.get(11)?,
    })
}

fn map_projection_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<SkillDeploymentProjection> {
    let kind_raw: String = row.get(3)?;
    let target_kind = TargetKind::parse(&kind_raw).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(
            3,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                err.to_string(),
            )),
        )
    })?;
    Ok(SkillDeploymentProjection {
        id: row.get(0)?,
        skill_id: row.get(1)?,
        target_id: row.get(2)?,
        target_kind,
        agent_key: row.get(4)?,
        instance_key: row.get(5)?,
        display_name: row.get(6)?,
        project_id: row.get(7)?,
        project_name: row.get(8)?,
        relative_path: row.get(9)?,
        target_path: row.get(10)?,
        mode: row.get(11)?,
        enabled: row.get::<_, i32>(12)? != 0,
        status: row.get(13)?,
        synced_at: row.get(14)?,
        target_enabled: row.get::<_, i32>(15)? != 0,
        target_skills_dir: row.get(16)?,
    })
}

fn map_entry_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<TargetEntryRecord> {
    let class_raw: String = row.get(6)?;
    let ownership_class = OwnershipClass::parse(&class_raw).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(
            6,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                err.to_string(),
            )),
        )
    })?;
    let disp_raw: String = row.get(8)?;
    let user_disposition = UserDisposition::parse(&disp_raw).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(
            8,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                err.to_string(),
            )),
        )
    })?;
    Ok(TargetEntryRecord {
        id: row.get(0)?,
        target_id: row.get(1)?,
        relative_path: row.get(2)?,
        found_path: row.get(3)?,
        frontmatter_name: row.get(4)?,
        fingerprint: row.get(5)?,
        ownership_class,
        matched_skill_id: row.get(7)?,
        user_disposition,
        owner_hint: row.get(9)?,
        link_target: row.get(10)?,
        first_seen_at: row.get(11)?,
        last_seen_at: row.get(12)?,
    })
}

const TARGET_COLUMNS: &str = "id, kind, agent_key, instance_key, project_id, display_name,
    skills_dir, disabled_dir, recursive_scan, sync_mode_override, auto_link_identical,
    discovery_source, enabled, hidden, created_at, updated_at";

const DEPLOYMENT_COLUMNS: &str = "id, skill_id, target_id, relative_path, target_path, mode,
    enabled, status, synced_at, last_error, source_hash, deployed_tree_oid";

const ENTRY_COLUMNS: &str = "id, target_id, relative_path, found_path, frontmatter_name,
    fingerprint, ownership_class, matched_skill_id, user_disposition, owner_hint, link_target,
    first_seen_at, last_seen_at";

const PROJECTION_SELECT: &str = "SELECT d.id, d.skill_id, d.target_id, t.kind, t.agent_key,
    t.instance_key, t.display_name, t.project_id, p.name, d.relative_path, d.target_path,
    d.mode, d.enabled, d.status, d.synced_at, t.enabled, t.skills_dir
    FROM deployments d
    INNER JOIN deployment_targets t ON t.id = d.target_id
    LEFT JOIN projects p ON p.id = t.project_id";

pub(crate) fn list_deployment_targets_for_project_in_conn(
    conn: &Connection,
    project_id: &str,
) -> rusqlite::Result<Vec<DeploymentTargetRecord>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {TARGET_COLUMNS} FROM deployment_targets WHERE project_id = ?1 ORDER BY display_name, id"
    ))?;
    let rows = stmt
        .query_map(params![project_id], map_target_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

pub(crate) fn upsert_deployment_target_in_conn(
    conn: &Connection,
    target: &DeploymentTargetRecord,
) -> rusqlite::Result<DeploymentTargetRecord> {
    let display_skills_dir = trim_display_dir(&target.skills_dir);
    let normalized_skills_dir = normalize_platform_dir_key(&display_skills_dir);

    let existing_by_id: Option<(String, i64, String, Option<String>)> = conn
        .query_row(
            "SELECT id, created_at, kind, project_id FROM deployment_targets WHERE id = ?1",
            params![target.id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;

    let existing = match existing_by_id {
        Some((existing_id, created_at, existing_kind, existing_project_id)) => {
            if existing_kind != target.kind.as_str() || existing_project_id != target.project_id {
                return Err(rusqlite::Error::ToSqlConversionFailure(Box::new(
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        format!(
                            "Refusing cross-kind/cross-project target overwrite for '{}' ({} -> {})",
                            existing_id,
                            existing_kind,
                            target.kind.as_str()
                        ),
                    ),
                )));
            }
            Some((existing_id, created_at))
        }
        None => conn
            .query_row(
                "SELECT id, created_at
                 FROM deployment_targets
                 WHERE kind = ?1 AND agent_key = ?2
                   AND COALESCE(instance_key, '') = COALESCE(?3, '')
                   AND COALESCE(project_id, '') = COALESCE(?4, '')",
                params![
                    target.kind.as_str(),
                    target.agent_key,
                    target.instance_key,
                    target.project_id,
                ],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?,
    };

    if let Some((existing_id, created_at)) = existing {
        conn.execute(
            "UPDATE deployment_targets
             SET kind = ?1, agent_key = ?2, instance_key = ?3, project_id = ?4,
                 display_name = ?5, skills_dir = ?6, normalized_skills_dir = ?7,
                 disabled_dir = ?8, recursive_scan = ?9, sync_mode_override = ?10,
                 auto_link_identical = ?11, discovery_source = ?12, enabled = ?13,
                 hidden = ?14, updated_at = ?15
             WHERE id = ?16",
            params![
                target.kind.as_str(),
                target.agent_key,
                target.instance_key,
                target.project_id,
                target.display_name,
                display_skills_dir,
                normalized_skills_dir,
                target.disabled_dir,
                i32::from(target.recursive_scan),
                target.sync_mode_override,
                i32::from(target.auto_link_identical),
                target.discovery_source,
                i32::from(target.enabled),
                i32::from(target.hidden),
                target.updated_at,
                existing_id,
            ],
        )?;
        // Bump mutation epoch on every target root/config update so in-flight
        // scans against a previous root/configuration are fenced (`R2-08`).
        bump_target_mutation_epoch_in_conn(conn, &existing_id)?;
        let mut saved = target.clone();
        saved.id = existing_id;
        saved.skills_dir = display_skills_dir;
        saved.created_at = created_at;
        return Ok(saved);
    }

    conn.execute(
        "INSERT INTO deployment_targets (
            id, kind, agent_key, instance_key, project_id, display_name,
            skills_dir, normalized_skills_dir, disabled_dir, recursive_scan,
            sync_mode_override, auto_link_identical, discovery_source,
            enabled, hidden, created_at, updated_at
         )
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
        params![
            target.id,
            target.kind.as_str(),
            target.agent_key,
            target.instance_key,
            target.project_id,
            target.display_name,
            display_skills_dir,
            normalized_skills_dir,
            target.disabled_dir,
            i32::from(target.recursive_scan),
            target.sync_mode_override,
            i32::from(target.auto_link_identical),
            target.discovery_source,
            i32::from(target.enabled),
            i32::from(target.hidden),
            target.created_at,
            target.updated_at,
        ],
    )?;
    bump_target_mutation_epoch_in_conn(conn, &target.id)?;
    let mut saved = target.clone();
    saved.skills_dir = display_skills_dir;
    Ok(saved)
}

/// Upsert an auto-discovered target while preserving existing user toggles
/// (`enabled`, `auto_link_identical`, `hidden`, `sync_mode_override`) when the
/// row already exists in SQLite.
pub(crate) fn upsert_discovered_target_preserving_prefs_in_conn(
    conn: &Connection,
    target: &DeploymentTargetRecord,
) -> rusqlite::Result<DeploymentTargetRecord> {
    let display_skills_dir = trim_display_dir(&target.skills_dir);
    let normalized_skills_dir = normalize_platform_dir_key(&display_skills_dir);

    let existing: Option<DeploymentTargetRecord> = conn
        .query_row(
            &format!("SELECT {TARGET_COLUMNS} FROM deployment_targets WHERE id = ?1"),
            params![target.id],
            map_target_row,
        )
        .optional()?
        .or_else(|| {
            conn.query_row(
                &format!(
                    "SELECT {TARGET_COLUMNS}
                     FROM deployment_targets
                     WHERE kind = ?1 AND agent_key = ?2
                       AND COALESCE(instance_key, '') = COALESCE(?3, '')
                       AND COALESCE(project_id, '') = COALESCE(?4, '')"
                ),
                params![
                    target.kind.as_str(),
                    target.agent_key,
                    target.instance_key,
                    target.project_id,
                ],
                map_target_row,
            )
            .optional()
            .ok()
            .flatten()
        });

    if let Some(prev) = existing {
        if prev.kind != target.kind || prev.project_id != target.project_id {
            return Err(rusqlite::Error::ToSqlConversionFailure(Box::new(
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!(
                        "Refusing cross-kind/cross-project target overwrite for '{}' ({} -> {})",
                        prev.id,
                        prev.kind.as_str(),
                        target.kind.as_str()
                    ),
                ),
            )));
        }
        let config_changed = prev.skills_dir != display_skills_dir
            || prev.disabled_dir != target.disabled_dir
            || prev.recursive_scan != target.recursive_scan;
        conn.execute(
            "UPDATE deployment_targets
             SET display_name = ?1, skills_dir = ?2, normalized_skills_dir = ?3,
                 disabled_dir = ?4, recursive_scan = ?5, updated_at = ?6
             WHERE id = ?7",
            params![
                target.display_name,
                display_skills_dir,
                normalized_skills_dir,
                target.disabled_dir,
                i32::from(target.recursive_scan),
                target.updated_at,
                prev.id,
            ],
        )?;
        if config_changed {
            bump_target_mutation_epoch_in_conn(conn, &prev.id)?;
        }
        let mut saved = prev;
        saved.display_name = target.display_name.clone();
        saved.skills_dir = display_skills_dir;
        saved.disabled_dir = target.disabled_dir.clone();
        saved.recursive_scan = target.recursive_scan;
        saved.updated_at = target.updated_at;
        return Ok(saved);
    }

    upsert_deployment_target_in_conn(conn, target)
}

pub(crate) fn delete_deployment_target_in_conn(
    conn: &Connection,
    id: &str,
) -> rusqlite::Result<bool> {
    let existing: Option<(String, String, String)> = conn
        .query_row(
            "SELECT kind, agent_key, skills_dir FROM deployment_targets WHERE id = ?1",
            params![id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((kind, agent_key, skills_dir)) = existing else {
        return Ok(false);
    };
    if kind == TargetKind::GlobalAgent.as_str() {
        // Scope legacy `skill_targets` deletion strictly to registrations owned
        // by this target so deleting one target never wipes sibling `global_agent`
        // targets for the same tool (including nested/enclosing roots, M5).
        conn.execute(
            "DELETE FROM skill_targets
             WHERE tool = ?1
               AND skill_id IN (SELECT skill_id FROM deployments WHERE target_id = ?2)
               AND skill_id NOT IN (
                   SELECT d.skill_id
                   FROM deployments d
                   INNER JOIN deployment_targets t ON t.id = d.target_id
                   WHERE t.kind = 'global_agent' AND t.agent_key = ?1 AND t.id != ?2
               )",
            params![agent_key, id],
        )?;

        let has_sibling_global_target: bool = conn.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM deployment_targets
                WHERE kind = 'global_agent' AND agent_key = ?1 AND id != ?2
            )",
            params![agent_key, id],
            |row| row.get(0),
        )?;

        if !has_sibling_global_target {
            conn.execute("DELETE FROM skill_targets WHERE tool = ?1", params![agent_key])?;
        } else if !skills_dir.trim().is_empty() {
            let scoped_ids: Vec<String> = {
                let mut stmt = conn.prepare(
                    "SELECT id, target_path FROM skill_targets
                     WHERE tool = ?1
                       AND skill_id NOT IN (
                           SELECT d.skill_id
                           FROM deployments d
                           INNER JOIN deployment_targets t ON t.id = d.target_id
                           WHERE t.kind = 'global_agent' AND t.agent_key = ?1 AND t.id != ?2
                       )",
                )?;
                let rows = stmt.query_map(params![agent_key, id], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?;
                rows.collect::<rusqlite::Result<Vec<_>>>()?
                    .into_iter()
                    .filter(|(_, target_path)| {
                        strip_lexical_prefix(target_path, &skills_dir).is_some()
                    })
                    .map(|(row_id, _)| row_id)
                    .collect()
            };
            for row_id in scoped_ids {
                conn.execute("DELETE FROM skill_targets WHERE id = ?1", params![row_id])?;
            }
        }
    }
    let target_entry_ids: Vec<String> = {
        let mut stmt = conn.prepare("SELECT id FROM target_entries WHERE target_id = ?1")?;
        let rows = stmt.query_map(params![id], |row| row.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    let changed = conn.execute("DELETE FROM deployment_targets WHERE id = ?1", params![id])?;
    if changed > 0 {
        prune_explicit_entry_dispositions_in_conn(conn, &target_entry_ids)?;
        prune_broken_link_identities_in_conn(conn, &target_entry_ids)?;
        set_target_scan_incomplete_in_conn(conn, id, false)?;
        bump_target_mutation_epoch_in_conn(conn, id)?;
    }
    Ok(changed > 0)
}

pub(crate) fn get_deployment_target_in_conn(
    conn: &Connection,
    id: &str,
) -> rusqlite::Result<Option<DeploymentTargetRecord>> {
    conn.query_row(
        &format!("SELECT {TARGET_COLUMNS} FROM deployment_targets WHERE id = ?1"),
        params![id],
        map_target_row,
    )
    .optional()
}

pub(crate) fn list_deployments_for_target_in_conn(
    conn: &Connection,
    target_id: &str,
) -> rusqlite::Result<Vec<DeploymentRecord>> {
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT {DEPLOYMENT_COLUMNS} FROM deployments WHERE target_id = ?1 ORDER BY relative_path"
    ))?;
    let rows = stmt
        .query_map(params![target_id], map_deployment_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

pub(crate) fn list_all_deployments_in_conn(
    conn: &Connection,
) -> rusqlite::Result<Vec<DeploymentRecord>> {
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT {DEPLOYMENT_COLUMNS} FROM deployments ORDER BY target_id, relative_path, id"
    ))?;
    let rows = stmt
        .query_map([], map_deployment_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

pub(crate) fn list_all_target_deployments_in_conn(
    conn: &Connection,
) -> rusqlite::Result<Vec<DeploymentRecord>> {
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT {DEPLOYMENT_COLUMNS} FROM deployments ORDER BY target_id, relative_path"
    ))?;
    let rows = stmt
        .query_map([], map_deployment_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

const TARGET_MUTATION_EPOCH_PREFIX: &str = "target_mutation_epoch:";

fn target_mutation_epoch_key(target_id: &str) -> String {
    format!("{TARGET_MUTATION_EPOCH_PREFIX}{target_id}")
}

/// Read the durable cross-process monotonic mutation epoch for `target_id`
/// from SQLite `settings` (`AGY-W2-6`, `CODEX-W2-11`).
pub(crate) fn read_target_mutation_epoch_in_conn(
    conn: &Connection,
    target_id: &str,
) -> rusqlite::Result<u64> {
    let key = target_mutation_epoch_key(target_id);
    let raw: Option<String> = conn
        .query_row(
            "SELECT value FROM settings WHERE key = ?1",
            params![key],
            |row| row.get(0),
        )
        .optional()?;
    Ok(raw.and_then(|v| v.parse::<u64>().ok()).unwrap_or(0))
}

/// Increment and persist the durable cross-process mutation epoch for
/// `target_id` inside the active SQLite write transaction (`AGY-W2-6`, `CODEX-W2-11`).
pub(crate) fn bump_target_mutation_epoch_in_conn(
    conn: &Connection,
    target_id: &str,
) -> rusqlite::Result<u64> {
    let current = read_target_mutation_epoch_in_conn(conn, target_id)?;
    let next = current.saturating_add(1);
    let key = target_mutation_epoch_key(target_id);
    conn.execute(
        "INSERT INTO settings (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, next.to_string()],
    )?;
    Ok(next)
}

pub(crate) fn delete_deployment_in_conn(
    conn: &Connection,
    deployment_id: &str,
) -> rusqlite::Result<bool> {
    let existing: Option<(String, String, String, String)> = conn
        .query_row(
            "SELECT d.skill_id, d.target_id, t.agent_key, t.kind
             FROM deployments d
             INNER JOIN deployment_targets t ON t.id = d.target_id
             WHERE d.id = ?1",
            params![deployment_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;

    let Some((skill_id, target_id, agent_key, kind)) = existing else {
        return Ok(false);
    };

    conn.execute("DELETE FROM deployments WHERE id = ?1", params![deployment_id])?;
    if kind == TargetKind::GlobalAgent.as_str() {
        conn.execute(
            "DELETE FROM skill_targets WHERE skill_id = ?1 AND tool = ?2",
            params![skill_id, agent_key],
        )?;
    }
    bump_target_mutation_epoch_in_conn(conn, &target_id)?;
    Ok(true)
}

pub(crate) fn list_target_entries_in_conn(
    conn: &Connection,
    target_id: Option<&str>,
) -> rusqlite::Result<Vec<TargetEntryRecord>> {
    if let Some(target_id) = target_id {
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT {ENTRY_COLUMNS} FROM target_entries WHERE target_id = ?1 ORDER BY relative_path"
        ))?;
        let rows = stmt
            .query_map(params![target_id], map_entry_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        return Ok(rows);
    }

    let mut stmt = conn.prepare_cached(&format!(
        "SELECT {ENTRY_COLUMNS} FROM target_entries ORDER BY target_id, relative_path"
    ))?;
    let rows = stmt
        .query_map([], map_entry_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Scanner-side entry upsert: updates observed disk metadata atomically in SQL
/// while preserving any existing `user_disposition` (`external_owned`, `ignored`),
/// `first_seen_at`, and `third_party` ownership for externally owned entries.
///
/// Updates an existing row in place by `(id, target_id)` first so platform
/// case-only renames (e.g. `Manual` -> `manual` on Windows, `CODEX-W2-13`)
/// update `relative_path` without colliding on `PRIMARY KEY (id)`.
pub(crate) fn upsert_target_entry_observation_in_conn(
    conn: &Connection,
    entry: &TargetEntryRecord,
) -> rusqlite::Result<TargetEntryRecord> {
    let relative_path = normalize_relative_path(&entry.relative_path);
    let persisted_id = if entry.id.is_empty() {
        uuid::Uuid::new_v4().to_string()
    } else {
        entry.id.clone()
    };

    let existing_by_id: Option<String> = conn
        .query_row(
            "SELECT id FROM target_entries WHERE id = ?1 AND target_id = ?2",
            params![persisted_id, entry.target_id],
            |row| row.get(0),
        )
        .optional()?;

    if let Some(existing_id) = existing_by_id {
        // If another stale row somehow already occupies the new spelling, drop it
        // before updating our canonical row in place so `UNIQUE(target_id, relative_path)` holds.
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
                 ownership_class = CASE
                     WHEN user_disposition = 'external_owned' THEN ownership_class
                     ELSE ?5
                 END,
                 matched_skill_id = CASE
                     WHEN user_disposition = 'external_owned' THEN matched_skill_id
                     ELSE ?6
                 END,
                 owner_hint = CASE
                     WHEN user_disposition = 'external_owned' THEN COALESCE(?7, owner_hint)
                     ELSE ?7
                 END,
                 link_target = ?8,
                 last_seen_at = ?9
             WHERE id = ?10",
            params![
                relative_path,
                entry.found_path,
                entry.frontmatter_name,
                entry.fingerprint,
                entry.ownership_class.as_str(),
                entry.matched_skill_id,
                entry.owner_hint,
                entry.link_target,
                entry.last_seen_at,
                existing_id,
            ],
        )?;
        bump_target_mutation_epoch_in_conn(conn, &entry.target_id)?;
        return conn.query_row(
            &format!("SELECT {ENTRY_COLUMNS} FROM target_entries WHERE id = ?1"),
            params![existing_id],
            map_entry_row,
        );
    }

    conn.execute(
        "INSERT INTO target_entries (
            id, target_id, relative_path, found_path, frontmatter_name, fingerprint,
            ownership_class, matched_skill_id, user_disposition, owner_hint, link_target,
            first_seen_at, last_seen_at
         )
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
         ON CONFLICT(target_id, relative_path) DO UPDATE SET
            found_path = excluded.found_path,
            frontmatter_name = COALESCE(excluded.frontmatter_name, target_entries.frontmatter_name),
            fingerprint = excluded.fingerprint,
            ownership_class = CASE
                WHEN target_entries.user_disposition = 'external_owned'
                    THEN target_entries.ownership_class
                ELSE excluded.ownership_class
            END,
            matched_skill_id = CASE
                WHEN target_entries.user_disposition = 'external_owned'
                    THEN target_entries.matched_skill_id
                ELSE excluded.matched_skill_id
            END,
            owner_hint = CASE
                WHEN target_entries.user_disposition = 'external_owned'
                    THEN COALESCE(excluded.owner_hint, target_entries.owner_hint)
                ELSE excluded.owner_hint
            END,
            link_target = excluded.link_target,
            last_seen_at = excluded.last_seen_at",
        params![
            persisted_id,
            entry.target_id,
            relative_path,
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
    bump_target_mutation_epoch_in_conn(conn, &entry.target_id)?;

    conn.query_row(
        &format!(
            "SELECT {ENTRY_COLUMNS} FROM target_entries WHERE target_id = ?1 AND relative_path = ?2"
        ),
        params![entry.target_id, relative_path],
        map_entry_row,
    )
}

pub(crate) fn delete_target_entry_in_conn(
    conn: &Connection,
    entry_id: &str,
) -> rusqlite::Result<bool> {
    let target_id: Option<String> = conn
        .query_row(
            "SELECT target_id FROM target_entries WHERE id = ?1",
            params![entry_id],
            |row| row.get(0),
        )
        .optional()?;
    let changed = conn.execute("DELETE FROM target_entries WHERE id = ?1", params![entry_id])?;
    if changed > 0 {
        prune_explicit_entry_dispositions_in_conn(conn, &[entry_id.to_string()])?;
        prune_broken_link_identities_in_conn(conn, &[entry_id.to_string()])?;
        if let Some(tid) = target_id {
            bump_target_mutation_epoch_in_conn(conn, &tid)?;
        }
    }
    Ok(changed > 0)
}

pub(crate) fn delete_target_entry_by_path_in_conn(
    conn: &Connection,
    target_id: &str,
    relative_path: &str,
) -> rusqlite::Result<bool> {
    let normalized = normalize_relative_path(relative_path);
    let existing_id: Option<String> = conn
        .query_row(
            "SELECT id FROM target_entries WHERE target_id = ?1 AND relative_path = ?2",
            params![target_id, normalized],
            |row| row.get(0),
        )
        .optional()?;
    let changed = conn.execute(
        "DELETE FROM target_entries WHERE target_id = ?1 AND relative_path = ?2",
        params![target_id, normalized],
    )?;
    if changed > 0 {
        if let Some(id) = existing_id {
            prune_explicit_entry_dispositions_in_conn(conn, &[id.clone()])?;
            prune_broken_link_identities_in_conn(conn, &[id])?;
        }
        bump_target_mutation_epoch_in_conn(conn, target_id)?;
    }
    Ok(changed > 0)
}

pub(crate) fn delete_target_entry_by_path_platform_in_conn(
    conn: &Connection,
    target_id: &str,
    skills_dir: Option<&std::path::Path>,
    relative_path: &str,
    case_insensitive: bool,
) -> rusqlite::Result<usize> {
    let normalized = normalize_relative_path(relative_path);
    if !case_insensitive {
        let existing_id: Option<String> = conn
            .query_row(
                "SELECT id FROM target_entries WHERE target_id = ?1 AND relative_path = ?2",
                params![target_id, normalized],
                |row| row.get(0),
            )
            .optional()?;
        let changed = conn.execute(
            "DELETE FROM target_entries WHERE target_id = ?1 AND relative_path = ?2",
            params![target_id, normalized],
        )?;
        if changed > 0 {
            if let Some(id) = existing_id {
                prune_explicit_entry_dispositions_in_conn(conn, &[id.clone()])?;
                prune_broken_link_identities_in_conn(conn, &[id])?;
            }
            bump_target_mutation_epoch_in_conn(conn, target_id)?;
        }
        return Ok(changed);
    }
    let ids: Vec<String> = {
        let mut stmt = conn.prepare(
            "SELECT id, relative_path FROM target_entries WHERE target_id = ?1",
        )?;
        let rows = stmt.query_map(params![target_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .filter(|(_, rel)| exact_or_confirmed_physical_alias(skills_dir, rel, &normalized, true))
            .map(|(id, _)| id)
            .collect()
    };
    let mut removed = 0;
    for id in &ids {
        removed += conn.execute("DELETE FROM target_entries WHERE id = ?1", params![id])?;
    }
    if removed > 0 {
        prune_explicit_entry_dispositions_in_conn(conn, &ids)?;
        prune_broken_link_identities_in_conn(conn, &ids)?;
        bump_target_mutation_epoch_in_conn(conn, target_id)?;
    }
    Ok(removed)
}

pub(crate) fn protected_target_entry_disposition_in_conn(
    conn: &Connection,
    target_id: &str,
    skills_dir: Option<&std::path::Path>,
    relative_path: &str,
    case_insensitive: bool,
) -> rusqlite::Result<Option<UserDisposition>> {
    let normalized = normalize_relative_path(relative_path);
    let mut stmt = conn.prepare(
        "SELECT relative_path, user_disposition FROM target_entries WHERE target_id = ?1",
    )?;
    let rows = stmt
        .query_map(params![target_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    // Exact normalized path match takes precedence over folded sibling lookups.
    for (rel, disp_raw) in &rows {
        if normalize_relative_path(rel) == normalized {
            if let Ok(disp) = UserDisposition::parse(disp_raw) {
                if matches!(disp, UserDisposition::ExternalOwned | UserDisposition::Ignored) {
                    return Ok(Some(disp));
                }
            }
            return Ok(None);
        }
    }

    if !case_insensitive {
        return Ok(None);
    }

    for (rel, disp_raw) in &rows {
        if !exact_or_confirmed_physical_alias(skills_dir, rel, &normalized, true) {
            continue;
        }
        if let Ok(disp) = UserDisposition::parse(disp_raw) {
            if matches!(disp, UserDisposition::ExternalOwned | UserDisposition::Ignored) {
                return Ok(Some(disp));
            }
        }
    }
    Ok(None)
}

/// Reconcile `global_agent` rows in `deployment_targets`, `deployments`, and
/// `target_entries` when remapping `old_key` -> `new_key` inside an active
/// transaction. Mirrors `skill_targets` winner semantics: when both keys hold a
/// deployment for the same `skill_id`, `new_key` wins and `old_key`'s duplicate
/// is dropped; remaining `old_key` deployments migrate cleanly to `global:<new_key>`.
pub(crate) fn remap_global_agent_targets_in_conn(
    conn: &Connection,
    old_key: &str,
    new_key: &str,
) -> rusqlite::Result<()> {
    let old_canonical_id = global_target_id(old_key);
    let new_canonical_id = global_target_id(new_key);

    let old_targets: Vec<DeploymentTargetRecord> = {
        let mut stmt = conn.prepare(&format!(
            "SELECT {TARGET_COLUMNS}
             FROM deployment_targets
             WHERE kind = 'global_agent' AND (agent_key = ?1 OR id = ?2)
             ORDER BY CASE WHEN id = ?2 THEN 0 ELSE 1 END, id ASC"
        ))?;
        let rows = stmt
            .query_map(params![old_key, old_canonical_id], map_target_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };

    if old_targets.is_empty() {
        return Ok(());
    }

    let existing_new: Option<DeploymentTargetRecord> = conn
        .query_row(
            &format!(
                "SELECT {TARGET_COLUMNS}
                 FROM deployment_targets
                 WHERE kind = 'global_agent' AND (id = ?1 OR agent_key = ?2)
                 ORDER BY CASE WHEN id = ?1 THEN 0 ELSE 1 END, id ASC
                 LIMIT 1"
            ),
            params![new_canonical_id, new_key],
            map_target_row,
        )
        .optional()?;

    let now = chrono::Utc::now().timestamp_millis();
    let destination_target = if let Some(existing_new) = existing_new {
        existing_new
    } else {
        let mut created = old_targets[0].clone();
        created.id = new_canonical_id.clone();
        created.agent_key = new_key.to_string();
        created.updated_at = now;
        upsert_deployment_target_in_conn(conn, &created)?
    };

    for old_target in old_targets {
        if old_target.id == destination_target.id {
            continue;
        }

        // Drop duplicate deployments where `new_key` already has a deployment for the same skill.
        conn.execute(
            "DELETE FROM deployments
             WHERE target_id = ?1
               AND EXISTS (
                 SELECT 1 FROM deployments AS existing
                 WHERE existing.target_id = ?2 AND existing.skill_id = deployments.skill_id
               )",
            params![old_target.id, destination_target.id],
        )?;

        // Migrate remaining non-conflicting deployments onto the destination target.
        let remaining_deps = list_deployments_for_target_in_conn(conn, &old_target.id)?;
        for dep in remaining_deps {
            let new_rel = derive_relative_path(&destination_target.skills_dir, &dep.target_path);
            conn.execute(
                "UPDATE deployments
                 SET target_id = ?1, relative_path = ?2
                 WHERE id = ?3",
                params![destination_target.id, new_rel, dep.id],
            )?;
        }

        // Merge target_entries: keep existing destination entries on conflict.
        conn.execute(
            "DELETE FROM target_entries
             WHERE target_id = ?1
               AND EXISTS (
                 SELECT 1 FROM target_entries AS existing
                 WHERE existing.target_id = ?2 AND existing.relative_path = target_entries.relative_path
               )",
            params![old_target.id, destination_target.id],
        )?;
        conn.execute(
            "UPDATE target_entries SET target_id = ?1 WHERE target_id = ?2",
            params![destination_target.id, old_target.id],
        )?;

        conn.execute(
            "DELETE FROM deployment_targets WHERE id = ?1",
            params![old_target.id],
        )?;
    }

    Ok(())
}

pub(crate) fn list_deployment_targets_in_conn(
    conn: &Connection,
) -> rusqlite::Result<Vec<DeploymentTargetRecord>> {
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT {TARGET_COLUMNS} FROM deployment_targets ORDER BY kind, display_name, id"
    ))?;
    let rows = stmt
        .query_map([], map_target_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

impl SkillStore {
    pub fn list_deployment_targets(&self) -> Result<Vec<DeploymentTargetRecord>> {
        let conn = self.conn.lock().unwrap();
        Ok(list_deployment_targets_in_conn(&conn)?)
    }

    pub fn list_deployment_targets_by_kind(
        &self,
        kind: TargetKind,
    ) -> Result<Vec<DeploymentTargetRecord>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(&format!(
            "SELECT {TARGET_COLUMNS} FROM deployment_targets WHERE kind = ?1 ORDER BY display_name, id"
        ))?;
        let rows = stmt
            .query_map(params![kind.as_str()], map_target_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn list_deployment_targets_for_project(
        &self,
        project_id: &str,
    ) -> Result<Vec<DeploymentTargetRecord>> {
        let conn = self.conn.lock().unwrap();
        Ok(list_deployment_targets_for_project_in_conn(&conn, project_id)?)
    }

    pub fn get_deployment_target(&self, id: &str) -> Result<Option<DeploymentTargetRecord>> {
        let conn = self.conn.lock().unwrap();
        let row = conn
            .query_row(
                &format!("SELECT {TARGET_COLUMNS} FROM deployment_targets WHERE id = ?1"),
                params![id],
                map_target_row,
            )
            .optional()?;
        Ok(row)
    }

    pub fn get_deployment_target_by_skills_dir(
        &self,
        skills_dir: &str,
    ) -> Result<Option<DeploymentTargetRecord>> {
        let conn = self.conn.lock().unwrap();
        let normalized = normalize_platform_dir_key(skills_dir);
        let row = conn
            .query_row(
                &format!(
                    "SELECT {TARGET_COLUMNS} FROM deployment_targets
                     WHERE normalized_skills_dir = ?1
                     ORDER BY kind, agent_key, id
                     LIMIT 1"
                ),
                params![normalized],
                map_target_row,
            )
            .optional()?;
        Ok(row)
    }

    pub fn list_deployment_targets_by_skills_dir(
        &self,
        skills_dir: &str,
    ) -> Result<Vec<DeploymentTargetRecord>> {
        let conn = self.conn.lock().unwrap();
        let normalized = normalize_platform_dir_key(skills_dir);
        let mut stmt = conn.prepare(&format!(
            "SELECT {TARGET_COLUMNS} FROM deployment_targets
             WHERE normalized_skills_dir = ?1
             ORDER BY kind, agent_key, id"
        ))?;
        let rows = stmt
            .query_map(params![normalized], map_target_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Upsert a deployment target by its logical identity (`id` or
    /// `(kind, agent_key, instance_key, project_id)`), never hijacking another
    /// kind or project that happens to point at the same physical directory.
    pub fn upsert_deployment_target(
        &self,
        target: &DeploymentTargetRecord,
    ) -> Result<DeploymentTargetRecord> {
        self.in_write_transaction(|conn| upsert_deployment_target_in_conn(conn, target))
    }

    /// Upsert an auto-discovered target while preserving user-controlled toggles
    /// (`enabled`, `auto_link_identical`, `hidden`, `sync_mode_override`) if the
    /// target row already exists in SQLite.
    pub fn upsert_discovered_target_preserving_prefs(
        &self,
        target: &DeploymentTargetRecord,
    ) -> Result<DeploymentTargetRecord> {
        self.in_write_transaction(|conn| {
            upsert_discovered_target_preserving_prefs_in_conn(conn, target)
        })
    }

    pub fn delete_deployment_target(&self, id: &str) -> Result<bool> {
        self.in_write_transaction(|conn| delete_deployment_target_in_conn(conn, id))
    }

    pub fn set_target_auto_link_identical(&self, target_id: &str, enabled: bool) -> Result<bool> {
        let now = chrono::Utc::now().timestamp_millis();
        self.in_write_transaction(|conn| {
            let changed = conn.execute(
                "UPDATE deployment_targets SET auto_link_identical = ?1, updated_at = ?2 WHERE id = ?3",
                params![i32::from(enabled), now, target_id],
            )?;
            if changed > 0 {
                bump_target_mutation_epoch_in_conn(conn, target_id)?;
            }
            Ok(changed > 0)
        })
    }

    pub fn set_deployment_target_enabled(&self, target_id: &str, enabled: bool) -> Result<bool> {
        let now = chrono::Utc::now().timestamp_millis();
        self.in_write_transaction(|conn| {
            let changed = conn.execute(
                "UPDATE deployment_targets SET enabled = ?1, updated_at = ?2 WHERE id = ?3",
                params![i32::from(enabled), now, target_id],
            )?;
            if changed > 0 {
                bump_target_mutation_epoch_in_conn(conn, target_id)?;
            }
            Ok(changed > 0)
        })
    }

    /// Execute a read-only closure inside one consistent SQLite deferred transaction.
    pub(crate) fn in_read_transaction<T, F>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&rusqlite::Connection) -> rusqlite::Result<T>,
    {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
        let out = f(&tx)?;
        tx.commit()?;
        Ok(out)
    }

    /// Atomically snapshot `(DeploymentTargetRecord, target_mutation_epoch)` from
    /// one consistent SQLite read transaction (`R2-08`).
    pub(crate) fn get_deployment_target_with_epoch(
        &self,
        id: &str,
    ) -> Result<Option<(DeploymentTargetRecord, u64)>> {
        self.in_read_transaction(|tx| {
            let target = get_deployment_target_in_conn(tx, id)?;
            match target {
                Some(target) => {
                    let epoch = read_target_mutation_epoch_in_conn(tx, &target.id)?;
                    Ok(Some((target, epoch)))
                }
                None => Ok(None),
            }
        })
    }

    /// Atomically snapshot `target_id` (if registered), its `target_mutation_epoch`,
    /// every registered target with its `target_mutation_epoch`, and the global
    /// `ToolAdapter` settings in one consistent SQLite read transaction (`R2-09`).
    pub(crate) fn snapshot_deployment_targets_with_epochs(
        &self,
        target_id: &str,
    ) -> Result<DeploymentTargetsSnapshot> {
        self.in_read_transaction(|tx| {
            let mut stmt = tx.prepare(&format!(
                "SELECT {TARGET_COLUMNS} FROM deployment_targets ORDER BY kind, display_name, id"
            ))?;
            let targets = stmt
                .query_map([], map_target_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            drop(stmt);

            let mut all_with_epochs = Vec::with_capacity(targets.len());
            let mut primary = None;
            for target in targets {
                let epoch = read_target_mutation_epoch_in_conn(tx, &target.id)?;
                if target.id == target_id {
                    primary = Some((target.clone(), epoch));
                }
                all_with_epochs.push((target, epoch));
            }
            let primary_epoch = match &primary {
                Some((_, epoch)) => *epoch,
                None => read_target_mutation_epoch_in_conn(tx, target_id)?,
            };
            let tool_settings =
                crate::core::tool_adapters::GlobalToolSettingsSnapshot::read_in_conn(tx)?;
            Ok(DeploymentTargetsSnapshot {
                primary,
                primary_epoch,
                all_targets_with_epochs: all_with_epochs,
                tool_settings,
            })
        })
    }

    /// Fast SQLite-only count of pending Inbox review entries (zero disk/network I/O).
    pub fn count_pending_inbox_entries(&self) -> Result<usize> {
        let conn = self.conn.lock().unwrap();
        let count: i64 = conn.query_row(
            "SELECT COUNT(*)
             FROM target_entries
             WHERE user_disposition = 'inbox'
               AND ownership_class IN ('agent_authored', 'vendor_bundled_edited', 'library_diverged', 'broken_link')",
            [],
            |row| row.get(0),
        )?;
        Ok(count.max(0) as usize)
    }

    pub fn get_deployment(&self, id: &str) -> Result<Option<DeploymentRecord>> {
        let conn = self.conn.lock().unwrap();
        let row = conn
            .query_row(
                &format!("SELECT {DEPLOYMENT_COLUMNS} FROM deployments WHERE id = ?1"),
                params![id],
                map_deployment_row,
            )
            .optional()?;
        Ok(row)
    }

    pub fn list_deployments_for_skill(&self, skill_id: &str) -> Result<Vec<DeploymentRecord>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(&format!(
            "SELECT {DEPLOYMENT_COLUMNS} FROM deployments WHERE skill_id = ?1 ORDER BY target_id, relative_path"
        ))?;
        let rows = stmt
            .query_map(params![skill_id], map_deployment_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn list_deployments_for_target(&self, target_id: &str) -> Result<Vec<DeploymentRecord>> {
        let conn = self.conn.lock().unwrap();
        Ok(list_deployments_for_target_in_conn(&conn, target_id)?)
    }

    pub(crate) fn list_all_deployment_tree_oids(&self) -> Result<HashMap<String, Option<String>>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT id, deployed_tree_oid FROM deployments")?;
        let rows = stmt
            .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows.into_iter().collect())
    }

    /// Fetch every deployment across all skills joined with its target and project
    /// metadata in a single SQLite query (avoids N+1 queries in `get_managed_skills`).
    pub fn list_all_skill_deployment_projections(&self) -> Result<Vec<SkillDeploymentProjection>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(&format!(
            "{PROJECTION_SELECT} ORDER BY d.skill_id, t.kind, t.display_name, d.relative_path"
        ))?;
        let rows = stmt
            .query_map([], map_projection_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn list_skill_deployment_projections_for_skill(
        &self,
        skill_id: &str,
    ) -> Result<Vec<SkillDeploymentProjection>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(&format!(
            "{PROJECTION_SELECT} WHERE d.skill_id = ?1 ORDER BY t.kind, t.display_name, d.relative_path"
        ))?;
        let rows = stmt
            .query_map(params![skill_id], map_projection_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Upsert a deployment record. When the target is a `global_agent`, also keeps
    /// the legacy `skill_targets` projection synchronized inside the same transaction.
    pub fn upsert_deployment(&self, deployment: &DeploymentRecord) -> Result<DeploymentRecord> {
        let saved = self.in_write_transaction(|conn| {
            upsert_deployment_with_legacy_sync_in_conn(conn, deployment, true)
        })?;
        Ok(saved)
    }

    /// Persist a legacy global `skill_targets` row together with its unified
    /// `deployments` row and optional `deployed_tree_oid` in one atomic SQLite
    /// transaction, returning the saved `DeploymentRecord` (`AGY-W2-8`, `CODEX-W2-5`).
    ///
    /// Preserves `SkillStore::insert_target`'s `RAISE(FAIL)` trigger contract:
    /// when `write_legacy` is the very first write in a top-level `BEGIN IMMEDIATE`
    /// transaction and fails, committing preserves trigger-only side effects without
    /// writing `skill_targets` or `deployments`, while any failure in unified sync
    /// rolls back both tables.
    pub(crate) fn insert_target_and_sync_deployment(
        &self,
        target: &SkillTargetRecord,
        deployed_tree_oid: Option<&str>,
        overwrite_tree_oid: bool,
    ) -> Result<DeploymentRecord> {
        let mut conn = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("the database connection is poisoned"))?;

        let read_previous_path = |conn: &Connection| -> rusqlite::Result<Option<String>> {
            conn.query_row(
                "SELECT target_path FROM skill_targets WHERE skill_id = ?1 AND tool = ?2",
                params![target.skill_id, target.tool],
                |row| row.get(0),
            )
            .optional()
        };

        let legacy_mode = if target.mode == "junction" {
            "symlink"
        } else {
            target.mode.as_str()
        };

        let write_legacy = |conn: &Connection| -> rusqlite::Result<()> {
            conn.execute(
                "INSERT OR REPLACE INTO skill_targets (
                    id, skill_id, tool, target_path, mode, status, synced_at, last_error, source_hash
                 )
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    target.id,
                    target.skill_id,
                    target.tool,
                    target.target_path,
                    legacy_mode,
                    target.status,
                    target.synced_at,
                    target.last_error,
                    target.source_hash,
                ],
            )?;
            Ok(())
        };

        let sync_unified =
            |conn: &Connection, previous_path: Option<&str>| -> rusqlite::Result<DeploymentRecord> {
                let specs = load_global_tool_specs(conn).map_err(|err| {
                    rusqlite::Error::ToSqlConversionFailure(Box::new(std::io::Error::other(
                        err.to_string(),
                    )))
                })?;
                let now = chrono::Utc::now().timestamp_millis();
                sync_global_target_deployment_with_oid(
                    conn,
                    target,
                    previous_path,
                    &specs,
                    now,
                    deployed_tree_oid,
                    overwrite_tree_oid,
                )
                .map_err(|err| {
                    rusqlite::Error::ToSqlConversionFailure(Box::new(std::io::Error::other(
                        err.to_string(),
                    )))
                })
            };

        if !conn.is_autocommit() {
            let savepoint = conn.savepoint_with_name("sm_target_dep")?;
            let previous_path = read_previous_path(&savepoint)?;
            write_legacy(&savepoint)?;
            let saved = sync_unified(&savepoint, previous_path.as_deref())?;
            savepoint.commit()?;
            return Ok(saved);
        }

        conn.execute_batch("BEGIN IMMEDIATE;")?;
        let previous_path = match read_previous_path(&conn) {
            Ok(prev) => prev,
            Err(err) => {
                if !conn.is_autocommit() {
                    let _ = conn.execute_batch("ROLLBACK;");
                }
                return Err(err.into());
            }
        };

        if let Err(err) = write_legacy(&conn) {
            if !conn.is_autocommit() {
                let _ = conn.execute_batch("COMMIT;");
            }
            return Err(err.into());
        }

        let saved = match sync_unified(&conn, previous_path.as_deref()) {
            Ok(saved) => saved,
            Err(err) => {
                if !conn.is_autocommit() {
                    let _ = conn.execute_batch("ROLLBACK;");
                }
                return Err(err.into());
            }
        };

        conn.execute_batch("COMMIT;")?;
        Ok(saved)
    }

    /// Clear `deployed_tree_oid` on a deployment row (used to reconcile DB when
    /// `baseline::pin_deployment_tree` fails after insert).
    pub(crate) fn clear_deployment_tree_oid(&self, deployment_id: &str) -> Result<()> {
        self.in_write_transaction(|conn| {
            conn.execute(
                "UPDATE deployments SET deployed_tree_oid = NULL WHERE id = ?1",
                params![deployment_id],
            )?;
            Ok(())
        })
    }

    /// Compare-and-swap transactional update of an existing `deployments` row
    /// plus its legacy `skill_targets` projection (and optional platform-case-aware
    /// `target_entries` cleanup) inside one `BEGIN IMMEDIATE` transaction
    /// (`CODEX-W2-17`, `CODEX-W2-20`, `CODEX-W2-23`).
    ///
    /// Fails if the deployment row was concurrently forgotten/deleted, if its
    /// mode changed away from `expected_mode`, or if `forbid_protected_entry_disposition`
    /// is set and a matching `target_entries` row is marked `external_owned` or `ignored`.
    pub(crate) fn update_existing_deployment_atomic(
        &self,
        deployment: &DeploymentRecord,
        expected_mode: Option<&str>,
        delete_matching_target_entry: bool,
        forbid_protected_entry_disposition: bool,
    ) -> Result<DeploymentRecord> {
        self.in_write_transaction(|conn| {
            let existing: Option<(String, String)> = conn
                .query_row(
                    "SELECT d.mode, t.skills_dir
                     FROM deployments d
                     INNER JOIN deployment_targets t ON t.id = d.target_id
                     WHERE d.id = ?1",
                    params![deployment.id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;

            let Some((current_mode, skills_dir)) = existing else {
                return Err(rusqlite::Error::ToSqlConversionFailure(Box::new(
                    std::io::Error::other(format!(
                        "deployment {} no longer exists (it may have been forgotten concurrently)",
                        deployment.id
                    )),
                )));
            };

            if let Some(expected) = expected_mode {
                if current_mode != expected {
                    return Err(rusqlite::Error::ToSqlConversionFailure(Box::new(
                        std::io::Error::other(format!(
                            "deployment {} mode changed concurrently from {expected:?} to {current_mode:?}",
                            deployment.id
                        )),
                    )));
                }
            }

            let skills_root = std::path::Path::new(&skills_dir);
            let case_insensitive = dir_uses_case_insensitive_fs(&skills_dir);
            if forbid_protected_entry_disposition {
                if let Some(disp) = protected_target_entry_disposition_in_conn(
                    conn,
                    &deployment.target_id,
                    Some(skills_root),
                    &deployment.relative_path,
                    case_insensitive,
                )? {
                    return Err(rusqlite::Error::ToSqlConversionFailure(Box::new(
                        std::io::Error::other(format!(
                            "refusing conversion for {}: target entry is marked {:?}",
                            deployment.relative_path, disp
                        )),
                    )));
                }
            }

            let saved = upsert_deployment_with_legacy_sync_in_conn(conn, deployment, true)?;
            if delete_matching_target_entry {
                delete_target_entry_by_path_platform_in_conn(
                    conn,
                    &saved.target_id,
                    Some(skills_root),
                    &saved.relative_path,
                    case_insensitive,
                )?;
            }
            Ok(saved)
        })
    }

    /// Atomically promote an `Inbox` `target_entries` row into a linked
    /// `deployments` row (+ legacy `skill_targets` projection) and delete the
    /// inbox entry in one `BEGIN IMMEDIATE` transaction (`CODEX-W2-17`, `R2-07`).
    ///
    /// Re-verifies target, relative path (volume-case-aware), `Inbox` disposition,
    /// `LibraryMatch` ownership class, `matched_skill_id`, and `fingerprint`
    /// inside the transaction so any concurrent reclassification aborts the
    /// promotion and lets the caller roll back disk.
    pub(crate) fn commit_linked_inbox_entry_atomic(
        &self,
        expected_entry: &TargetEntryRecord,
        deployment: &DeploymentRecord,
    ) -> Result<DeploymentRecord> {
        let entry_id = expected_entry.id.as_str();
        self.in_write_transaction(|conn| {
            let live_entry: Option<TargetEntryRecord> = conn
                .query_row(
                    &format!("SELECT {ENTRY_COLUMNS} FROM target_entries WHERE id = ?1"),
                    params![entry_id],
                    map_entry_row,
                )
                .optional()?;

            let Some(live_entry) = live_entry else {
                return Err(rusqlite::Error::ToSqlConversionFailure(Box::new(
                    std::io::Error::other(format!(
                        "target entry {entry_id} no longer exists"
                    )),
                )));
            };

            let skills_dir: Option<String> = conn
                .query_row(
                    "SELECT skills_dir FROM deployment_targets WHERE id = ?1",
                    params![deployment.target_id],
                    |row| row.get(0),
                )
                .optional()?;
            let skills_root = skills_dir.as_deref().map(std::path::Path::new);
            let case_insensitive = skills_dir
                .as_deref()
                .is_some_and(dir_uses_case_insensitive_fs);

            if live_entry.target_id != expected_entry.target_id
                || live_entry.target_id != deployment.target_id
            {
                return Err(rusqlite::Error::ToSqlConversionFailure(Box::new(
                    std::io::Error::other(format!(
                        "target entry {entry_id} target changed concurrently"
                    )),
                )));
            }
            if !same_target_relative_path(
                skills_root,
                &live_entry.relative_path,
                &expected_entry.relative_path,
                case_insensitive,
            ) {
                return Err(rusqlite::Error::ToSqlConversionFailure(Box::new(
                    std::io::Error::other(format!(
                        "target entry {entry_id} path changed concurrently from {:?} to {:?}",
                        expected_entry.relative_path, live_entry.relative_path
                    )),
                )));
            }
            if live_entry.user_disposition != UserDisposition::Inbox {
                return Err(rusqlite::Error::ToSqlConversionFailure(Box::new(
                    std::io::Error::other(format!(
                        "target entry {entry_id} disposition changed concurrently to {:?}",
                        live_entry.user_disposition.as_str()
                    )),
                )));
            }
            if live_entry.ownership_class != OwnershipClass::LibraryMatch {
                return Err(rusqlite::Error::ToSqlConversionFailure(Box::new(
                    std::io::Error::other(format!(
                        "target entry {entry_id} ownership changed concurrently to {:?}",
                        live_entry.ownership_class.as_str()
                    )),
                )));
            }
            if live_entry.matched_skill_id.as_deref() != Some(deployment.skill_id.as_str()) {
                return Err(rusqlite::Error::ToSqlConversionFailure(Box::new(
                    std::io::Error::other(format!(
                        "target entry {entry_id} matched_skill_id changed concurrently from {:?} to {:?}",
                        Some(deployment.skill_id.as_str()),
                        live_entry.matched_skill_id
                    )),
                )));
            }
            if live_entry.fingerprint != expected_entry.fingerprint {
                return Err(rusqlite::Error::ToSqlConversionFailure(Box::new(
                    std::io::Error::other(format!(
                        "target entry {entry_id} fingerprint changed concurrently"
                    )),
                )));
            }

            let saved = upsert_deployment_with_legacy_sync_in_conn(conn, deployment, true)?;
            delete_target_entry_in_conn(conn, entry_id)?;
            delete_target_entry_by_path_platform_in_conn(
                conn,
                &saved.target_id,
                skills_root,
                &saved.relative_path,
                case_insensitive,
            )?;
            Ok(saved)
        })
    }

    /// Atomically commit an adopted skill (`skills` row if new, `deployments` +
    /// legacy `skill_targets`, and `target_entries` deletion) inside one
    /// `BEGIN IMMEDIATE` transaction (`AGY-W2-1`, `CODEX-W2-1`, `CODEX-W2-17`).
    pub(crate) fn commit_adopted_deployment_atomic(
        &self,
        skill: Option<&crate::core::skill_store::SkillRecord>,
        deployment: &DeploymentRecord,
        entry_id: &str,
        require_adoptable_disposition: bool,
    ) -> Result<DeploymentRecord> {
        self.in_write_transaction(|conn| {
            let entry_disp: Option<String> = conn
                .query_row(
                    "SELECT user_disposition FROM target_entries WHERE id = ?1",
                    params![entry_id],
                    |row| row.get(0),
                )
                .optional()?;
            let Some(disp_raw) = entry_disp else {
                return Err(rusqlite::Error::ToSqlConversionFailure(Box::new(
                    std::io::Error::other(format!(
                        "target entry {entry_id} no longer exists"
                    )),
                )));
            };
            if require_adoptable_disposition && matches!(disp_raw.as_str(), "external_owned" | "ignored") {
                return Err(rusqlite::Error::ToSqlConversionFailure(Box::new(
                    std::io::Error::other(format!(
                        "target entry {entry_id} is marked {disp_raw:?} and cannot be adopted"
                    )),
                )));
            }

            if let Some(skill) = skill {
                conn.execute(
                    "INSERT INTO skills (
                        id, name, description, source_type, source_ref, source_ref_resolved, source_subpath,
                        source_branch, source_revision, remote_revision, central_path, content_hash, enabled,
                        created_at, updated_at, status, update_status, last_checked_at, last_check_error
                     )
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19)
                     ON CONFLICT(id) DO UPDATE SET
                        name = excluded.name,
                        description = excluded.description,
                        source_type = excluded.source_type,
                        source_ref = excluded.source_ref,
                        source_ref_resolved = excluded.source_ref_resolved,
                        source_subpath = excluded.source_subpath,
                        source_branch = excluded.source_branch,
                        source_revision = excluded.source_revision,
                        remote_revision = excluded.remote_revision,
                        central_path = excluded.central_path,
                        content_hash = excluded.content_hash,
                        enabled = excluded.enabled,
                        updated_at = excluded.updated_at,
                        status = excluded.status,
                        update_status = excluded.update_status,
                        last_checked_at = excluded.last_checked_at,
                        last_check_error = excluded.last_check_error",
                    params![
                        skill.id,
                        skill.name,
                        skill.description,
                        skill.source_type,
                        skill.source_ref,
                        skill.source_ref_resolved,
                        skill.source_subpath,
                        skill.source_branch,
                        skill.source_revision,
                        skill.remote_revision,
                        skill.central_path,
                        skill.content_hash,
                        i32::from(skill.enabled),
                        skill.created_at,
                        skill.updated_at,
                        skill.status,
                        skill.update_status,
                        skill.last_checked_at,
                        skill.last_check_error,
                    ],
                )?;
            }

            let skills_dir: Option<String> = conn
                .query_row(
                    "SELECT skills_dir FROM deployment_targets WHERE id = ?1",
                    params![deployment.target_id],
                    |row| row.get(0),
                )
                .optional()?;
            let skills_root = skills_dir.as_deref().map(std::path::Path::new);
            let case_insensitive = skills_dir
                .as_deref()
                .is_some_and(dir_uses_case_insensitive_fs);

            let saved = upsert_deployment_with_legacy_sync_in_conn(conn, deployment, true)?;
            delete_target_entry_in_conn(conn, entry_id)?;
            delete_target_entry_by_path_platform_in_conn(
                conn,
                &saved.target_id,
                skills_root,
                &saved.relative_path,
                case_insensitive,
            )?;
            Ok(saved)
        })
    }

    pub fn delete_deployment(&self, deployment_id: &str) -> Result<bool> {
        self.in_write_transaction(|conn| delete_deployment_in_conn(conn, deployment_id))
    }

    /// B-8 seam: forget a deployment purely in SQLite without touching any file,
    /// symlink, or junction on disk.
    ///
    /// Deletes the `deployments` row (and any synchronized `skill_targets` row for
    /// that `global_agent` tool). When `mark_external_owned` is true, records the entry
    /// in `target_entries` with `ownership_class = 'third_party'` and
    /// `user_disposition = 'external_owned'` so future scans and startup auto-adoption
    /// do not reclaim it.
    pub fn forget_deployment_db_only(
        &self,
        deployment_id: &str,
        mark_external_owned: bool,
    ) -> Result<Option<DeploymentRecord>> {
        self.in_write_transaction(|conn| {
            let existing: Option<(DeploymentRecord, String, String)> = conn
                .query_row(
                    "SELECT d.id, d.skill_id, d.target_id, d.relative_path, d.target_path,
                            d.mode, d.enabled, d.status, d.synced_at, d.last_error,
                            d.source_hash, d.deployed_tree_oid, t.kind, t.agent_key
                     FROM deployments d
                     INNER JOIN deployment_targets t ON t.id = d.target_id
                     WHERE d.id = ?1",
                    params![deployment_id],
                    |row| {
                        let dep = map_deployment_row(row)?;
                        let kind: String = row.get(12)?;
                        let agent_key: String = row.get(13)?;
                        Ok((dep, kind, agent_key))
                    },
                )
                .optional()?;

            let Some((deployment, kind, agent_key)) = existing else {
                return Ok(None);
            };

            conn.execute("DELETE FROM deployments WHERE id = ?1", params![deployment.id])?;
            if kind == TargetKind::GlobalAgent.as_str() {
                conn.execute(
                    "DELETE FROM skill_targets WHERE skill_id = ?1 AND tool = ?2",
                    params![deployment.skill_id, agent_key],
                )?;
            }

            if mark_external_owned {
                let now = chrono::Utc::now().timestamp_millis();
                let entry_id = uuid::Uuid::new_v4().to_string();
                conn.execute(
                    "INSERT INTO target_entries (
                        id, target_id, relative_path, found_path, frontmatter_name, fingerprint,
                        ownership_class, matched_skill_id, user_disposition, first_seen_at, last_seen_at
                     )
                     VALUES (?1, ?2, ?3, ?4, NULL, ?5, ?6, ?7, ?8, ?9, ?9)
                     ON CONFLICT(target_id, relative_path) DO UPDATE SET
                        found_path = excluded.found_path,
                        ownership_class = excluded.ownership_class,
                        matched_skill_id = excluded.matched_skill_id,
                        user_disposition = excluded.user_disposition,
                        last_seen_at = excluded.last_seen_at",
                    params![
                        entry_id,
                        deployment.target_id,
                        deployment.relative_path,
                        deployment.target_path,
                        deployment.source_hash,
                        OwnershipClass::ThirdParty.as_str(),
                        deployment.skill_id,
                        UserDisposition::ExternalOwned.as_str(),
                        now,
                    ],
                )?;
                let saved_entry_id: Option<String> = conn
                    .query_row(
                        "SELECT id FROM target_entries WHERE target_id = ?1 AND relative_path = ?2",
                        params![deployment.target_id, deployment.relative_path],
                        |row| row.get(0),
                    )
                    .optional()?;
                if let Some(id) = saved_entry_id {
                    record_explicit_entry_disposition_in_conn(
                        conn,
                        &id,
                        UserDisposition::ExternalOwned,
                    )?;
                }
            }

            bump_target_mutation_epoch_in_conn(conn, &deployment.target_id)?;
            Ok(Some(deployment))
        })
    }

    /// Scanner observation upsert: updates disk metadata without overwriting
    /// existing `user_disposition` or `first_seen_at`.
    pub fn upsert_target_entry_observation(
        &self,
        entry: &TargetEntryRecord,
    ) -> Result<TargetEntryRecord> {
        self.in_write_transaction(|conn| upsert_target_entry_observation_in_conn(conn, entry))
    }

    /// Deliberate user disposition update for a tracked `target_entries` row.
    pub fn set_target_entry_disposition(
        &self,
        target_id: &str,
        relative_path: &str,
        disposition: UserDisposition,
    ) -> Result<bool> {
        self.in_write_transaction(|conn| {
            let normalized = normalize_relative_path(relative_path);
            let now = chrono::Utc::now().timestamp_millis();
            let changed = conn.execute(
                "UPDATE target_entries
                 SET user_disposition = ?1,
                     ownership_class = CASE
                         WHEN ?1 = 'external_owned' THEN 'third_party'
                         ELSE ownership_class
                     END,
                     last_seen_at = ?2
                 WHERE target_id = ?3 AND relative_path = ?4",
                params![disposition.as_str(), now, target_id, normalized],
            )?;
            if changed > 0 {
                let entry_id: Option<String> = conn
                    .query_row(
                        "SELECT id FROM target_entries WHERE target_id = ?1 AND relative_path = ?2",
                        params![target_id, normalized],
                        |row| row.get(0),
                    )
                    .optional()?;
                if let Some(id) = entry_id {
                    record_explicit_entry_disposition_in_conn(conn, &id, disposition)?;
                    if disposition == UserDisposition::ExternalOwned {
                        prune_broken_link_identities_in_conn(conn, &[id])?;
                    }
                }
                bump_target_mutation_epoch_in_conn(conn, target_id)?;
            }
            Ok(changed > 0)
        })
    }

    /// Returns true if the given global agent's skill path has been explicitly
    /// marked `external_owned` or `ignored` in `target_entries` (either on
    /// `global:<agent_key>` or any global target sharing that normalized path).
    pub fn has_protected_disposition_for_global_path(
        &self,
        agent_key: &str,
        relative_path: &str,
        found_path: &str,
    ) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let target_id = global_target_id(agent_key);
        let norm_rel = normalize_relative_path(relative_path);
        let norm_found = normalize_platform_dir_key(found_path);

        let by_target_rel: Option<String> = conn
            .query_row(
                "SELECT user_disposition FROM target_entries
                 WHERE target_id = ?1 AND relative_path = ?2",
                params![target_id, norm_rel],
                |row| row.get(0),
            )
            .optional()?;
        if matches!(
            by_target_rel.as_deref(),
            Some("external_owned") | Some("ignored")
        ) {
            return Ok(true);
        }

        let mut stmt = conn.prepare(
            "SELECT e.found_path
             FROM target_entries e
             INNER JOIN deployment_targets t ON t.id = e.target_id
             WHERE t.kind = 'global_agent'
               AND t.agent_key = ?1
               AND e.user_disposition IN ('external_owned', 'ignored')",
        )?;
        let rows = stmt
            .query_map(params![agent_key], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows
            .iter()
            .any(|path| !norm_found.is_empty() && normalize_platform_dir_key(path) == norm_found))
    }

    /// Explicit entry upsert (writes `user_disposition` directly; scanners should
    /// call [`Self::upsert_target_entry_observation`] instead).
    pub fn upsert_target_entry(&self, entry: &TargetEntryRecord) -> Result<TargetEntryRecord> {
        self.in_write_transaction(|conn| {
            let relative_path = normalize_relative_path(&entry.relative_path);
            let existing: Option<(String, i64)> = conn
                .query_row(
                    "SELECT id, first_seen_at FROM target_entries WHERE target_id = ?1 AND relative_path = ?2",
                    params![entry.target_id, relative_path],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;

            if let Some((existing_id, first_seen_at)) = existing {
                conn.execute(
                    "UPDATE target_entries
                     SET found_path = ?1, frontmatter_name = ?2, fingerprint = ?3,
                         ownership_class = ?4, matched_skill_id = ?5, user_disposition = ?6,
                         owner_hint = ?7, link_target = ?8, last_seen_at = ?9
                     WHERE id = ?10",
                    params![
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
                let mut saved = entry.clone();
                saved.id = existing_id;
                saved.relative_path = relative_path;
                saved.first_seen_at = first_seen_at;
                bump_target_mutation_epoch_in_conn(conn, &saved.target_id)?;
                return Ok(saved);
            }

            let persisted_id = if entry.id.is_empty() {
                uuid::Uuid::new_v4().to_string()
            } else {
                entry.id.clone()
            };
            conn.execute(
                "INSERT INTO target_entries (
                    id, target_id, relative_path, found_path, frontmatter_name, fingerprint,
                    ownership_class, matched_skill_id, user_disposition, owner_hint, link_target,
                    first_seen_at, last_seen_at
                 )
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                params![
                    persisted_id,
                    entry.target_id,
                    relative_path,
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
            bump_target_mutation_epoch_in_conn(conn, &entry.target_id)?;
            let mut saved = entry.clone();
            saved.id = persisted_id;
            saved.relative_path = relative_path;
            Ok(saved)
        })
    }

    pub fn get_target_entry(&self, entry_id: &str) -> Result<Option<TargetEntryRecord>> {
        let conn = self.conn.lock().unwrap();
        let row = conn
            .query_row(
                &format!("SELECT {ENTRY_COLUMNS} FROM target_entries WHERE id = ?1"),
                params![entry_id],
                map_entry_row,
            )
            .optional()?;
        Ok(row)
    }

    pub fn set_target_entry_disposition_by_id(
        &self,
        entry_id: &str,
        disposition: UserDisposition,
    ) -> Result<Option<TargetEntryRecord>> {
        self.in_write_transaction(|conn| {
            let now = chrono::Utc::now().timestamp_millis();
            let changed = conn.execute(
                "UPDATE target_entries
                 SET user_disposition = ?1,
                     ownership_class = CASE
                         WHEN ?1 = 'external_owned' THEN 'third_party'
                         ELSE ownership_class
                     END,
                     last_seen_at = ?2
                 WHERE id = ?3",
                params![disposition.as_str(), now, entry_id],
            )?;
            if changed == 0 {
                return Ok(None);
            }
            let updated = conn
                .query_row(
                    &format!("SELECT {ENTRY_COLUMNS} FROM target_entries WHERE id = ?1"),
                    params![entry_id],
                    map_entry_row,
                )
                .optional()?;
            if let Some(ref entry) = updated {
                record_explicit_entry_disposition_in_conn(conn, &entry.id, disposition)?;
                if entry.ownership_class != OwnershipClass::BrokenLink {
                    prune_broken_link_identities_in_conn(conn, &[entry.id.clone()])?;
                }
                bump_target_mutation_epoch_in_conn(conn, &entry.target_id)?;
            }
            Ok(updated)
        })
    }

    pub(crate) fn list_explicit_entry_dispositions(&self) -> Result<BTreeMap<String, String>> {
        let conn = self.conn.lock().unwrap();
        Ok(read_explicit_entry_dispositions_in_conn(&conn)?)
    }

    pub(crate) fn get_broken_link_identity(
        &self,
        entry_id: &str,
    ) -> Result<Option<StoredBrokenLinkIdentity>> {
        let conn = self.conn.lock().unwrap();
        Ok(read_broken_link_identities_in_conn(&conn)?.remove(entry_id))
    }

    pub(crate) fn list_incomplete_scan_targets(&self) -> Result<BTreeSet<String>> {
        let conn = self.conn.lock().unwrap();
        Ok(read_incomplete_scan_targets_in_conn(&conn)?)
    }

    pub(crate) fn set_target_scan_incomplete(
        &self,
        target_id: &str,
        incomplete: bool,
    ) -> Result<()> {
        self.in_write_transaction(|conn| {
            set_target_scan_incomplete_in_conn(conn, target_id, incomplete)
        })
    }

    pub fn list_target_entries(&self, target_id: Option<&str>) -> Result<Vec<TargetEntryRecord>> {
        let conn = self.conn.lock().unwrap();
        Ok(list_target_entries_in_conn(&conn, target_id)?)
    }

    pub fn delete_target_entry(&self, entry_id: &str) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        Ok(delete_target_entry_in_conn(&conn, entry_id)?)
    }

    pub fn delete_target_entry_by_path(
        &self,
        target_id: &str,
        relative_path: &str,
    ) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        Ok(delete_target_entry_by_path_in_conn(
            &conn,
            target_id,
            relative_path,
        )?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::central_repo::Scratch;
    use crate::core::skill_store::{ProjectRecord, SkillRecord};
    use std::fs;

    fn sample_skill(id: &str, central_path: &str) -> SkillRecord {
        SkillRecord {
            id: id.to_string(),
            name: id.to_string(),
            description: None,
            source_type: "local".to_string(),
            source_ref: None,
            source_ref_resolved: None,
            source_subpath: None,
            source_branch: None,
            source_revision: None,
            remote_revision: None,
            central_path: central_path.to_string(),
            content_hash: Some(format!("hash-{id}")),
            enabled: true,
            created_at: 100,
            updated_at: 100,
            status: "ok".to_string(),
            update_status: "local_only".to_string(),
            last_checked_at: None,
            last_check_error: None,
        }
    }

    #[test]
    fn derive_global_skills_dir_preserves_nested_hermes_category_paths() {
        let nested = r"C:\Users\jmdzi\AppData\Local\hermes\skills\mlops\evaluation\axolotl";
        let root = derive_global_skills_dir("hermes", None, &[nested]);
        assert_eq!(root, r"C:\Users\jmdzi\AppData\Local\hermes\skills");
        assert_eq!(derive_relative_path(&root, nested), "mlops/evaluation/axolotl");

        let posix_nested = "/home/openclaw/.hermes/skills/creative/visual-artifact-pilots";
        let posix_root = derive_global_skills_dir("hermes", None, &[posix_nested]);
        assert_eq!(posix_root, "/home/openclaw/.hermes/skills");
        assert_eq!(
            derive_relative_path(&posix_root, posix_nested),
            "creative/visual-artifact-pilots"
        );
    }

    #[test]
    fn target_crud_auto_link_toggle_and_project_cascade_delete() {
        let scratch = Scratch::new();
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();

        let project = ProjectRecord {
            id: "proj-1".to_string(),
            name: "lingotorte".to_string(),
            path: scratch.path().join("lingotorte").to_string_lossy().to_string(),
            workspace_type: "project".to_string(),
            linked_agent_key: None,
            linked_agent_name: None,
            disabled_path: None,
            sort_order: 0,
            created_at: 10,
            updated_at: 10,
        };
        store.insert_project(&project).unwrap();
        store
            .insert_skill(&sample_skill(
                "s-1",
                &scratch.path().join("center/s-1").to_string_lossy(),
            ))
            .unwrap();

        let skills_dir = scratch
            .path()
            .join("lingotorte/.agents/skills")
            .to_string_lossy()
            .to_string();
        let target = DeploymentTargetRecord {
            id: project_dir_target_id(&project.id, ".agents/skills"),
            kind: TargetKind::ProjectDir,
            agent_key: "antigravity".to_string(),
            instance_key: Some(".agents/skills".to_string()),
            project_id: Some(project.id.clone()),
            display_name: "lingotorte (.agents/skills)".to_string(),
            skills_dir: skills_dir.clone(),
            disabled_dir: Some(format!("{skills_dir}-disabled")),
            recursive_scan: true,
            sync_mode_override: None,
            auto_link_identical: false,
            discovery_source: "project".to_string(),
            enabled: true,
            hidden: false,
            created_at: 10,
            updated_at: 10,
        };
        let saved_target = store.upsert_deployment_target(&target).unwrap();
        assert!(!saved_target.auto_link_identical);

        assert!(store.set_target_auto_link_identical(&saved_target.id, true).unwrap());
        let reloaded = store.get_deployment_target(&saved_target.id).unwrap().unwrap();
        assert!(reloaded.auto_link_identical);

        let dep = DeploymentRecord {
            id: "dep-1".to_string(),
            skill_id: "s-1".to_string(),
            target_id: saved_target.id.clone(),
            relative_path: "ux-skill".to_string(),
            target_path: format!("{skills_dir}/ux-skill"),
            mode: "symlink".to_string(),
            enabled: true,
            status: "ok".to_string(),
            synced_at: Some(20),
            last_error: None,
            source_hash: Some("hash-s-1".to_string()),
            deployed_tree_oid: None,
        };
        store.upsert_deployment(&dep).unwrap();
        assert_eq!(store.list_deployments_for_skill("s-1").unwrap().len(), 1);
        assert_eq!(store.list_deployments_for_target(&saved_target.id).unwrap().len(), 1);

        let entry = TargetEntryRecord {
            id: "entry-1".to_string(),
            target_id: saved_target.id.clone(),
            relative_path: "local-only".to_string(),
            found_path: format!("{skills_dir}/local-only"),
            frontmatter_name: Some("local-only".to_string()),
            fingerprint: Some("fp".to_string()),
            ownership_class: OwnershipClass::AgentAuthored,
            matched_skill_id: None,
            user_disposition: UserDisposition::Inbox,
            owner_hint: None,
            link_target: None,
            first_seen_at: 15,
            last_seen_at: 15,
        };
        store.upsert_target_entry(&entry).unwrap();
        assert_eq!(store.list_target_entries(Some(&saved_target.id)).unwrap().len(), 1);

        // Removing the project cascades to deployment_targets, deployments, and target_entries.
        store.delete_project(&project.id).unwrap();
        assert!(store.get_deployment_target(&saved_target.id).unwrap().is_none());
        assert!(store.list_deployments_for_skill("s-1").unwrap().is_empty());
        assert!(store.list_target_entries(Some(&saved_target.id)).unwrap().is_empty());
    }

    #[test]
    fn forget_deployment_db_only_preserves_disk_and_marks_external_owned() {
        let scratch = Scratch::new();
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();

        let central_dir = scratch.path().join("center/orca-skill");
        let agent_skills = scratch.path().join("claude/skills");
        let deployed_dir = agent_skills.join("orca-skill");
        fs::create_dir_all(&central_dir).unwrap();
        fs::write(central_dir.join("SKILL.md"), "---\nname: orca-skill\n---\n").unwrap();
        fs::create_dir_all(&deployed_dir).unwrap();
        fs::write(deployed_dir.join("SKILL.md"), "---\nname: orca-skill\n---\n# external\n")
            .unwrap();

        store
            .insert_skill(&sample_skill("s-orca", &central_dir.to_string_lossy()))
            .unwrap();
        store
            .insert_target(&SkillTargetRecord {
                id: "t-orca".to_string(),
                skill_id: "s-orca".to_string(),
                tool: "claude_code".to_string(),
                target_path: deployed_dir.to_string_lossy().to_string(),
                mode: "symlink".to_string(),
                status: "ok".to_string(),
                synced_at: Some(100),
                last_error: None,
                source_hash: Some("hash-s-orca".to_string()),
            })
            .unwrap();

        let deps = store.list_deployments_for_skill("s-orca").unwrap();
        assert_eq!(deps.len(), 1);
        let dep_id = deps[0].id.clone();

        let forgotten = store
            .forget_deployment_db_only(&dep_id, true)
            .unwrap()
            .expect("deployment should have been forgotten");
        assert_eq!(forgotten.id, dep_id);

        // Both deployments and legacy skill_targets are cleared in SQLite.
        assert!(store.list_deployments_for_skill("s-orca").unwrap().is_empty());
        assert!(store.get_targets_for_skill("s-orca").unwrap().is_empty());

        // Disk content is completely untouched.
        assert!(deployed_dir.join("SKILL.md").is_file());
        assert!(
            fs::read_to_string(deployed_dir.join("SKILL.md"))
                .unwrap()
                .contains("# external")
        );

        // External ownership is recorded in target_entries.
        let entries = store.list_target_entries(Some(&forgotten.target_id)).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].relative_path, "orca-skill");
        assert_eq!(entries[0].ownership_class, OwnershipClass::ThirdParty);
        assert_eq!(entries[0].user_disposition, UserDisposition::ExternalOwned);
        assert_eq!(entries[0].matched_skill_id.as_deref(), Some("s-orca"));
    }

    #[test]
    fn skill_store_insert_and_delete_target_stay_synced_with_deployments() {
        let scratch = Scratch::new();
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();

        let hermes_root = scratch.path().join("AppData/Local/hermes/skills");
        let nested_path = hermes_root.join("mlops/evaluation/axolotl");
        store
            .set_setting(
                "custom_tool_paths",
                &serde_json::json!({ "hermes": hermes_root.to_string_lossy() }).to_string(),
            )
            .unwrap();
        store
            .insert_skill(&sample_skill(
                "s-axolotl",
                &scratch.path().join("center/axolotl").to_string_lossy(),
            ))
            .unwrap();

        store
            .insert_target(&SkillTargetRecord {
                id: "t-axolotl".to_string(),
                skill_id: "s-axolotl".to_string(),
                tool: "hermes".to_string(),
                target_path: nested_path.to_string_lossy().to_string(),
                mode: "symlink".to_string(),
                status: "ok".to_string(),
                synced_at: Some(500),
                last_error: None,
                source_hash: Some("hash-s-axolotl".to_string()),
            })
            .unwrap();

        let targets = store.list_deployment_targets_by_kind(TargetKind::GlobalAgent).unwrap();
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].id, "global:hermes");
        assert_eq!(targets[0].skills_dir, hermes_root.to_string_lossy());
        assert!(targets[0].recursive_scan);
        assert!(!targets[0].auto_link_identical);

        let deps = store.list_deployments_for_skill("s-axolotl").unwrap();
        assert_eq!(deps.len(), 1);
        assert_eq!(deps[0].relative_path, "mlops/evaluation/axolotl");
        assert_eq!(deps[0].target_id, "global:hermes");

        store.delete_target("s-axolotl", "hermes").unwrap();
        assert!(store.list_deployments_for_skill("s-axolotl").unwrap().is_empty());
        assert!(store.get_targets_for_skill("s-axolotl").unwrap().is_empty());
    }

    #[test]
    fn r1_agy2_codex10_shared_dir_across_global_project_linked_never_hijacks_or_cascades() {
        let scratch = Scratch::new();
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();

        let shared_dir = scratch.path().join("home/.claude/skills");
        let skill_dir = shared_dir.join("demo");
        fs::create_dir_all(&skill_dir).unwrap();
        fs::write(skill_dir.join("SKILL.md"), "---\nname: demo\n---\n").unwrap();

        store
            .insert_skill(&sample_skill(
                "s-demo",
                &scratch.path().join("center/demo").to_string_lossy(),
            ))
            .unwrap();
        store
            .insert_target(&SkillTargetRecord {
                id: "t-global".to_string(),
                skill_id: "s-demo".to_string(),
                tool: "claude_code".to_string(),
                target_path: skill_dir.to_string_lossy().to_string(),
                mode: "symlink".to_string(),
                status: "ok".to_string(),
                synced_at: Some(100),
                last_error: None,
                source_hash: Some("hash-s-demo".to_string()),
            })
            .unwrap();

        let proj = ProjectRecord {
            id: "p-home".to_string(),
            name: "home".to_string(),
            path: scratch.path().join("home").to_string_lossy().to_string(),
            workspace_type: "project".to_string(),
            linked_agent_key: None,
            linked_agent_name: None,
            disabled_path: None,
            sort_order: 0,
            created_at: 10,
            updated_at: 10,
        };
        let linked = ProjectRecord {
            id: "p-linked".to_string(),
            name: "Linked Claude".to_string(),
            path: shared_dir.to_string_lossy().to_string(),
            workspace_type: "linked".to_string(),
            linked_agent_key: Some("claude_code".to_string()),
            linked_agent_name: Some("Linked Claude".to_string()),
            disabled_path: None,
            sort_order: 1,
            created_at: 11,
            updated_at: 11,
        };
        store.insert_project(&proj).unwrap();
        store.insert_project(&linked).unwrap();

        let proj_target = DeploymentTargetRecord {
            id: project_dir_target_id(&proj.id, ".claude/skills"),
            kind: TargetKind::ProjectDir,
            agent_key: "claude_code".to_string(),
            instance_key: Some(".claude/skills".to_string()),
            project_id: Some(proj.id.clone()),
            display_name: "home (.claude/skills)".to_string(),
            skills_dir: shared_dir.to_string_lossy().to_string(),
            disabled_dir: None,
            recursive_scan: true,
            sync_mode_override: None,
            auto_link_identical: false,
            discovery_source: "project".to_string(),
            enabled: true,
            hidden: false,
            created_at: 20,
            updated_at: 20,
        };
        let linked_target = DeploymentTargetRecord {
            id: linked_workspace_target_id(&linked.id),
            kind: TargetKind::LinkedWorkspace,
            agent_key: "claude_code".to_string(),
            instance_key: None,
            project_id: Some(linked.id.clone()),
            display_name: "Linked Claude".to_string(),
            skills_dir: shared_dir.to_string_lossy().to_string(),
            disabled_dir: None,
            recursive_scan: true,
            sync_mode_override: None,
            auto_link_identical: false,
            discovery_source: "linked".to_string(),
            enabled: true,
            hidden: false,
            created_at: 21,
            updated_at: 21,
        };
        let saved_proj = store.upsert_deployment_target(&proj_target).unwrap();
        let saved_linked = store.upsert_deployment_target(&linked_target).unwrap();
        assert_eq!(saved_proj.id, proj_target.id);
        assert_eq!(saved_linked.id, linked_target.id);

        // All 3 logical targets coexist under the same normalized physical root.
        let by_dir = store
            .list_deployment_targets_by_skills_dir(&shared_dir.to_string_lossy())
            .unwrap();
        assert_eq!(by_dir.len(), 3);

        // Cross-kind overwrite on the same ID is refused.
        let mut hijack = saved_proj.clone();
        hijack.id = global_target_id("claude_code");
        assert!(store.upsert_deployment_target(&hijack).is_err());

        // Deleting both project and linked workspace never touches global:claude_code.
        store.delete_project(&proj.id).unwrap();
        store.delete_project(&linked.id).unwrap();
        let global_target = store
            .get_deployment_target("global:claude_code")
            .unwrap()
            .expect("global target must survive project & linked deletion");
        assert_eq!(global_target.kind, TargetKind::GlobalAgent);
        assert!(global_target.project_id.is_none());
        assert_eq!(store.list_deployments_for_skill("s-demo").unwrap().len(), 1);
        assert_eq!(store.get_targets_for_skill("s-demo").unwrap().len(), 1);

        // Deleting the global target removes both unified and legacy rows atomically.
        assert!(store.delete_deployment_target("global:claude_code").unwrap());
        assert!(store.list_deployments_for_skill("s-demo").unwrap().is_empty());
        assert!(store.get_targets_for_skill("s-demo").unwrap().is_empty());
    }

    #[test]
    fn r1_agy8_codex15_platform_dir_normalization_windows_and_wsl_unc() {
        // Native Windows drive paths: case-insensitive, `/` and `\` equivalent, trailing slash trimmed.
        let k1 = normalize_platform_dir_key(r"C:\Users\Me\.agents\skills\");
        let k2 = normalize_platform_dir_key("c:/users/me/.agents/skills");
        let k3 = normalize_platform_dir_key(r"\\?\C:\USERS\ME\.agents\skills/");
        assert_eq!(k1, "c:/users/me/.agents/skills");
        assert_eq!(k1, k2);
        assert_eq!(k1, k3);
        assert_eq!(normalize_platform_dir_key(r"C:\"), "c:/");
        assert_eq!(normalize_platform_dir_key("c:/"), "c:/");

        // Forward-slash Windows drive paths match ancestor suffix case-insensitively (AGY-8.1).
        let fwd_nested = "C:/Users/Me/Hermes/Skills/mlops/evaluation/axolotl";
        let root = derive_global_skills_dir("hermes", None, &[fwd_nested]);
        assert_eq!(root, "C:/Users/Me/Hermes/Skills");
        assert_eq!(derive_relative_path(&root, fwd_nested), "mlops/evaluation/axolotl");
        assert_eq!(
            longest_common_parent_dir(&[
                "C:/Users/Me/Custom/a",
                "c:/users/me/custom/sub/b",
            ])
            .as_deref(),
            Some("C:/Users/Me/Custom")
        );

        // WSL UNC paths fold server + distro share case-insensitively while preserving
        // exact case for the Linux subpath beneath the distro share (CODEX-15).
        let wsl_upper = normalize_platform_dir_key(r"\\WSL.LOCALHOST\OpenClaw\home\Alice\Skills");
        let wsl_mixed = normalize_platform_dir_key("//wsl.localhost/openclaw/home/Alice/Skills/");
        let wsl_diff_case = normalize_platform_dir_key(r"\\wsl.localhost\openclaw\home\alice\Skills");
        assert_eq!(wsl_upper, "//wsl.localhost/openclaw/home/Alice/Skills");
        assert_eq!(wsl_upper, wsl_mixed);
        assert_ne!(wsl_upper, wsl_diff_case);

        let wsl_legacy_a = normalize_platform_dir_key(r"\\WSL$\Ubuntu\home\Dev");
        let wsl_legacy_b = normalize_platform_dir_key("//wsl$/ubuntu/home/Dev/");
        let wsl_legacy_c = normalize_platform_dir_key(r"\\wsl$\ubuntu\home\dev");
        assert_eq!(wsl_legacy_a, wsl_legacy_b);
        assert_ne!(wsl_legacy_a, wsl_legacy_c);

        // Native SMB UNC shares fold server, share, and segments case-insensitively.
        assert_eq!(
            normalize_platform_dir_key(r"\\FileServer\TeamShare\Skills\"),
            normalize_platform_dir_key("//fileserver/teamshare/skills")
        );

        // DB lookups match across Windows case & separator spellings without duplicates.
        let scratch = Scratch::new();
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();
        store
            .insert_skill(&sample_skill(
                "s1",
                &scratch.path().join("center/s1").to_string_lossy(),
            ))
            .unwrap();
        store
            .insert_target(&SkillTargetRecord {
                id: "t-cline".to_string(),
                skill_id: "s1".to_string(),
                tool: "cline".to_string(),
                target_path: r"C:\Users\Me\.agents\skills\s1".to_string(),
                mode: "symlink".to_string(),
                status: "ok".to_string(),
                synced_at: Some(10),
                last_error: None,
                source_hash: None,
            })
            .unwrap();
        store
            .insert_target(&SkillTargetRecord {
                id: "t-warp".to_string(),
                skill_id: "s1".to_string(),
                tool: "warp".to_string(),
                target_path: "c:/users/me/.agents/skills/s1".to_string(),
                mode: "symlink".to_string(),
                status: "ok".to_string(),
                synced_at: Some(10),
                last_error: None,
                source_hash: None,
            })
            .unwrap();

        let shared = store
            .list_deployment_targets_by_skills_dir(r"C:\USERS\ME\.agents\skills\")
            .unwrap();
        let ids: Vec<&str> = shared.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, vec!["global:cline", "global:warp"]);
    }

    #[test]
    fn r1_codex14_moving_one_shared_global_reader_leaves_sibling_untouched() {
        let scratch = Scratch::new();
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();

        let shared_root = scratch.path().join("home/.agents/skills");
        let moved_cline_root = scratch.path().join("custom/cline/skills");
        store
            .insert_skill(&sample_skill(
                "s1",
                &scratch.path().join("center/s1").to_string_lossy(),
            ))
            .unwrap();
        for (id, tool) in [("t-cline", "cline"), ("t-warp", "warp")] {
            store
                .insert_target(&SkillTargetRecord {
                    id: id.to_string(),
                    skill_id: "s1".to_string(),
                    tool: tool.to_string(),
                    target_path: shared_root.join("s1").to_string_lossy().to_string(),
                    mode: "symlink".to_string(),
                    status: "ok".to_string(),
                    synced_at: Some(10),
                    last_error: None,
                    source_hash: None,
                })
                .unwrap();
        }

        // Move only `cline` in Settings and re-sync its target.
        store
            .set_setting(
                "custom_tool_paths",
                &serde_json::json!({ "cline": moved_cline_root.to_string_lossy() }).to_string(),
            )
            .unwrap();
        store
            .insert_target(&SkillTargetRecord {
                id: "t-cline-moved".to_string(),
                skill_id: "s1".to_string(),
                tool: "cline".to_string(),
                target_path: moved_cline_root.join("s1").to_string_lossy().to_string(),
                mode: "symlink".to_string(),
                status: "ok".to_string(),
                synced_at: Some(20),
                last_error: None,
                source_hash: None,
            })
            .unwrap();

        let cline_target = store.get_deployment_target("global:cline").unwrap().unwrap();
        let warp_target = store.get_deployment_target("global:warp").unwrap().unwrap();
        assert_eq!(
            normalize_platform_dir_key(&cline_target.skills_dir),
            normalize_platform_dir_key(&moved_cline_root.to_string_lossy())
        );
        assert_eq!(
            normalize_platform_dir_key(&warp_target.skills_dir),
            normalize_platform_dir_key(&shared_root.to_string_lossy())
        );

        let warp_deps = store.list_deployments_for_target("global:warp").unwrap();
        assert_eq!(warp_deps.len(), 1);
        assert_eq!(
            normalize_platform_dir_key(&warp_deps[0].target_path),
            normalize_platform_dir_key(&shared_root.join("s1").to_string_lossy())
        );
    }

    #[test]
    fn r1_agy6_codex16_remap_tool_key_merges_winners_renames_id_and_is_savepoint_safe() {
        let scratch = Scratch::new();
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();

        store
            .insert_skill(&sample_skill(
                "s1",
                &scratch.path().join("center/s1").to_string_lossy(),
            ))
            .unwrap();
        store
            .insert_skill(&sample_skill(
                "s2",
                &scratch.path().join("center/s2").to_string_lossy(),
            ))
            .unwrap();

        let old_root = scratch.path().join("old_tool/skills");
        let new_root = scratch.path().join("new_tool/skills");

        // Both `old_tool` and `new_tool` deploy `s1` (at different roots); only `old_tool` deploys `s2`.
        store
            .insert_target(&SkillTargetRecord {
                id: "t-old-s1".to_string(),
                skill_id: "s1".to_string(),
                tool: "old_tool".to_string(),
                target_path: old_root.join("s1").to_string_lossy().to_string(),
                mode: "symlink".to_string(),
                status: "ok".to_string(),
                synced_at: Some(10),
                last_error: None,
                source_hash: Some("old-hash".to_string()),
            })
            .unwrap();
        store
            .insert_target(&SkillTargetRecord {
                id: "t-old-s2".to_string(),
                skill_id: "s2".to_string(),
                tool: "old_tool".to_string(),
                target_path: old_root.join("s2").to_string_lossy().to_string(),
                mode: "copy".to_string(),
                status: "ok".to_string(),
                synced_at: Some(11),
                last_error: None,
                source_hash: Some("s2-hash".to_string()),
            })
            .unwrap();
        store
            .insert_target(&SkillTargetRecord {
                id: "t-new-s1".to_string(),
                skill_id: "s1".to_string(),
                tool: "new_tool".to_string(),
                target_path: new_root.join("s1").to_string_lossy().to_string(),
                mode: "symlink".to_string(),
                status: "ok".to_string(),
                synced_at: Some(20),
                last_error: None,
                source_hash: Some("new-hash".to_string()),
            })
            .unwrap();
        // Sibling sharing `old_root` must survive untouched.
        store
            .insert_target(&SkillTargetRecord {
                id: "t-sib-s1".to_string(),
                skill_id: "s1".to_string(),
                tool: "sibling_tool".to_string(),
                target_path: old_root.join("s1").to_string_lossy().to_string(),
                mode: "symlink".to_string(),
                status: "ok".to_string(),
                synced_at: Some(12),
                last_error: None,
                source_hash: None,
            })
            .unwrap();

        // Savepoint-safety check: rollback inside an outer transaction undoes the remap.
        {
            let conn = store.conn.lock().unwrap();
            conn.execute_batch("BEGIN IMMEDIATE;").unwrap();
            drop(conn);
            store
                .remap_tool_key_references("old_tool", "new_tool")
                .unwrap();
            let conn = store.conn.lock().unwrap();
            conn.execute_batch("ROLLBACK;").unwrap();
        }
        assert!(store.get_deployment_target("global:old_tool").unwrap().is_some());

        // Real committed remap.
        store
            .remap_tool_key_references("old_tool", "new_tool")
            .unwrap();
        assert!(store.get_deployment_target("global:old_tool").unwrap().is_none());
        assert!(store.get_deployment_target("global:new_tool").unwrap().is_some());
        assert!(store.get_deployment_target("global:sibling_tool").unwrap().is_some());

        // For s1, `new_tool` won in BOTH legacy skill_targets and unified deployments.
        let s1_legacy: Vec<_> = store
            .get_targets_for_skill("s1")
            .unwrap()
            .into_iter()
            .filter(|t| t.tool == "new_tool")
            .collect();
        let s1_unified: Vec<_> = store
            .list_deployments_for_skill("s1")
            .unwrap()
            .into_iter()
            .filter(|d| d.target_id == "global:new_tool")
            .collect();
        assert_eq!(s1_legacy.len(), 1);
        assert_eq!(s1_unified.len(), 1);
        assert_eq!(s1_unified[0].target_path, new_root.join("s1").to_string_lossy());

        // For s2, the non-conflicting deployment moved cleanly to `global:new_tool`.
        let s2_unified = store.list_deployments_for_skill("s2").unwrap();
        assert_eq!(s2_unified.len(), 1);
        assert_eq!(s2_unified[0].target_id, "global:new_tool");

        // Remapping to a brand-new key renames `global:<old>` -> `global:<new>` cleanly.
        store
            .remap_tool_key_references("sibling_tool", "renamed_sibling")
            .unwrap();
        assert!(store
            .get_deployment_target("global:sibling_tool")
            .unwrap()
            .is_none());
        let renamed = store
            .get_deployment_target("global:renamed_sibling")
            .unwrap()
            .expect("renamed target should carry canonical global:<new_key> id");
        assert_eq!(renamed.agent_key, "renamed_sibling");
        assert_eq!(
            store
                .list_deployments_for_target("global:renamed_sibling")
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn r1_codex11_observation_upsert_preserves_disposition_and_first_seen_at() {
        let scratch = Scratch::new();
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();

        let target = DeploymentTargetRecord {
            id: global_target_id("claude_code"),
            kind: TargetKind::GlobalAgent,
            agent_key: "claude_code".to_string(),
            instance_key: None,
            project_id: None,
            display_name: "Claude Code".to_string(),
            skills_dir: scratch.path().join("claude/skills").to_string_lossy().to_string(),
            disabled_dir: None,
            recursive_scan: false,
            sync_mode_override: None,
            auto_link_identical: false,
            discovery_source: "builtin".to_string(),
            enabled: true,
            hidden: false,
            created_at: 10,
            updated_at: 10,
        };
        store.upsert_deployment_target(&target).unwrap();

        let initial = TargetEntryRecord {
            id: "entry-ext".to_string(),
            target_id: target.id.clone(),
            relative_path: "custom-skill".to_string(),
            found_path: scratch
                .path()
                .join("claude/skills/custom-skill")
                .to_string_lossy()
                .to_string(),
            frontmatter_name: Some("custom-skill".to_string()),
            fingerprint: Some("fp-1".to_string()),
            ownership_class: OwnershipClass::AgentAuthored,
            matched_skill_id: None,
            user_disposition: UserDisposition::Inbox,
            owner_hint: None,
            link_target: None,
            first_seen_at: 100,
            last_seen_at: 100,
        };
        store.upsert_target_entry_observation(&initial).unwrap();
        assert!(store
            .set_target_entry_disposition(
                &target.id,
                "custom-skill",
                UserDisposition::ExternalOwned
            )
            .unwrap());

        // Subsequent scanner observation must preserve ExternalOwned, ThirdParty, and first_seen_at.
        let rescan = TargetEntryRecord {
            id: "different-id".to_string(),
            target_id: target.id.clone(),
            relative_path: "custom-skill".to_string(),
            found_path: initial.found_path.clone(),
            frontmatter_name: Some("custom-skill".to_string()),
            fingerprint: Some("fp-2".to_string()),
            ownership_class: OwnershipClass::AgentAuthored,
            matched_skill_id: None,
            user_disposition: UserDisposition::Inbox,
            owner_hint: None,
            link_target: None,
            first_seen_at: 999,
            last_seen_at: 500,
        };
        let saved = store.upsert_target_entry_observation(&rescan).unwrap();
        assert_eq!(saved.user_disposition, UserDisposition::ExternalOwned);
        assert_eq!(saved.ownership_class, OwnershipClass::ThirdParty);
        assert_eq!(saved.first_seen_at, 100);
        assert_eq!(saved.last_seen_at, 500);
        assert_eq!(saved.fingerprint.as_deref(), Some("fp-2"));
    }

    #[test]
    fn insert_target_savepoint_rolls_back_both_tables_while_autocommit_preserves_raise_fail() {
        let scratch = Scratch::new();
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();
        store
            .insert_skill(&sample_skill(
                "s-tx",
                &scratch.path().join("center/s-tx").to_string_lossy(),
            ))
            .unwrap();

        let rec = SkillTargetRecord {
            id: "t-tx".to_string(),
            skill_id: "s-tx".to_string(),
            tool: "claude_code".to_string(),
            target_path: scratch
                .path()
                .join("claude/skills/s-tx")
                .to_string_lossy()
                .to_string(),
            mode: "symlink".to_string(),
            status: "ok".to_string(),
            synced_at: Some(10),
            last_error: None,
            source_hash: None,
        };

        // 1. Inside an outer transaction, insert_target uses a savepoint so rollback undoes both views.
        {
            let conn = store.conn.lock().unwrap();
            conn.execute_batch("BEGIN IMMEDIATE;").unwrap();
        }
        store.insert_target(&rec).unwrap();
        {
            let conn = store.conn.lock().unwrap();
            conn.execute_batch("ROLLBACK;").unwrap();
        }
        assert!(store.get_targets_for_skill("s-tx").unwrap().is_empty());
        assert!(store.list_deployments_for_skill("s-tx").unwrap().is_empty());

        // 2. In autocommit mode, a BEFORE INSERT ... RAISE(FAIL) trigger counter persists across failure.
        {
            let conn = store.conn.lock().unwrap();
            conn.execute_batch(
                "CREATE TABLE fail_once (fired INTEGER);
                 CREATE TRIGGER refuse_once BEFORE INSERT ON skill_targets
                 WHEN NEW.skill_id = 's-tx' AND NOT EXISTS (SELECT 1 FROM fail_once)
                 BEGIN
                     INSERT INTO fail_once VALUES (1);
                     SELECT RAISE(FAIL, 'refused once');
                 END;",
            )
            .unwrap();
        }
        assert!(store.insert_target(&rec).is_err());
        assert!(store.get_targets_for_skill("s-tx").unwrap().is_empty());
        assert!(store.list_deployments_for_skill("s-tx").unwrap().is_empty());
        // Second attempt sees the persisted trigger counter and succeeds in both views.
        store.insert_target(&rec).unwrap();
        assert_eq!(store.get_targets_for_skill("s-tx").unwrap().len(), 1);
        assert_eq!(store.list_deployments_for_skill("s-tx").unwrap().len(), 1);
    }

    #[test]
    fn r2_m6_case_only_path_rewrite_keeps_single_deployment_row() {
        let scratch = Scratch::new();
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();
        store
            .insert_skill(&sample_skill("s-case", r"C:\center\foo"))
            .unwrap();

        let first = SkillTargetRecord {
            id: "t-case-1".to_string(),
            skill_id: "s-case".to_string(),
            tool: "claude_code".to_string(),
            target_path: r"C:\Users\me\.claude\skills\Foo".to_string(),
            mode: "symlink".to_string(),
            status: "ok".to_string(),
            synced_at: Some(10),
            last_error: None,
            source_hash: None,
        };
        store.insert_target(&first).unwrap();

        let before = store.list_deployments_for_skill("s-case").unwrap();
        assert_eq!(before.len(), 1);
        let original_id = before[0].id.clone();
        assert_eq!(before[0].relative_path, "Foo");

        // Case-only leaf rewrite on native Windows path must update the existing row
        // in place, keeping one deployment row with the original ID.
        let second = SkillTargetRecord {
            id: "t-case-1".to_string(),
            skill_id: "s-case".to_string(),
            tool: "claude_code".to_string(),
            target_path: r"C:\Users\me\.claude\skills\foo".to_string(),
            mode: "symlink".to_string(),
            status: "ok".to_string(),
            synced_at: Some(20),
            last_error: None,
            source_hash: None,
        };
        store.insert_target(&second).unwrap();

        let after = store.list_deployments_for_skill("s-case").unwrap();
        assert_eq!(
            after.len(),
            1,
            "case-only leaf rewrite must not duplicate deployment rows"
        );
        assert_eq!(after[0].id, original_id);
        assert_eq!(after[0].relative_path, "foo");
        assert_eq!(after[0].target_path, r"C:\Users\me\.claude\skills\foo");

        // WSL UNC Linux subpaths remain case-sensitive: `Foo` and `foo` are distinct entries.
        let wsl_target = DeploymentTargetRecord {
            id: "linked:wsl-case".to_string(),
            kind: TargetKind::LinkedWorkspace,
            agent_key: "wsl-linux".to_string(),
            instance_key: None,
            project_id: None,
            display_name: "WSL".to_string(),
            skills_dir: r"\\wsl.localhost\Ubuntu\home\me\.claude\skills".to_string(),
            disabled_dir: None,
            recursive_scan: false,
            sync_mode_override: None,
            auto_link_identical: false,
            discovery_source: "linked".to_string(),
            enabled: true,
            hidden: false,
            created_at: 1,
            updated_at: 1,
        };
        store.upsert_deployment_target(&wsl_target).unwrap();
        store
            .upsert_deployment(&DeploymentRecord {
                id: "wsl-dep-1".to_string(),
                skill_id: "s-case".to_string(),
                target_id: wsl_target.id.clone(),
                relative_path: "Foo".to_string(),
                target_path: r"\\wsl.localhost\Ubuntu\home\me\.claude\skills\Foo".to_string(),
                mode: "copy".to_string(),
                enabled: true,
                status: "ok".to_string(),
                synced_at: Some(10),
                last_error: None,
                source_hash: None,
                deployed_tree_oid: None,
            })
            .unwrap();
        store
            .upsert_deployment(&DeploymentRecord {
                id: "wsl-dep-2".to_string(),
                skill_id: "s-case".to_string(),
                target_id: wsl_target.id.clone(),
                relative_path: "foo".to_string(),
                target_path: r"\\wsl.localhost\Ubuntu\home\me\.claude\skills\foo".to_string(),
                mode: "copy".to_string(),
                enabled: true,
                status: "ok".to_string(),
                synced_at: Some(20),
                last_error: None,
                source_hash: None,
                deployed_tree_oid: None,
            })
            .unwrap();
        assert_eq!(
            store
                .list_deployments_for_target(&wsl_target.id)
                .unwrap()
                .len(),
            2,
            "WSL UNC Linux subpaths must remain case-sensitive"
        );
    }

    #[test]
    fn r2_m11_insert_target_publishes_single_durable_wal_commit_and_preserves_raise_fail() {
        let scratch = Scratch::new();
        let db_path = scratch.path().join("wal-commit.db");
        let store = SkillStore::new(&db_path).unwrap();
        store
            .insert_skill(&sample_skill(
                "s-wal",
                &scratch.path().join("center/s-wal").to_string_lossy(),
            ))
            .unwrap();

        // Ensure WAL mode is active and truncate the WAL file to 0 bytes before the insert.
        {
            let conn = store.conn.lock().unwrap();
            let mode: String = conn
                .pragma_query_value(None, "journal_mode", |row| row.get(0))
                .unwrap();
            assert_eq!(mode.to_ascii_lowercase(), "wal");
            let _: (i64, i64, i64) = conn
                .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })
                .unwrap();
        }

        let wal_path = std::path::PathBuf::from(format!("{}-wal", db_path.display()));
        let rec = SkillTargetRecord {
            id: "t-wal".to_string(),
            skill_id: "s-wal".to_string(),
            tool: "claude_code".to_string(),
            target_path: scratch
                .path()
                .join("claude/skills/s-wal")
                .to_string_lossy()
                .to_string(),
            mode: "symlink".to_string(),
            status: "ok".to_string(),
            synced_at: Some(100),
            last_error: None,
            source_hash: None,
        };
        store.insert_target(&rec).unwrap();

        // Parse the SQLite WAL file and count commit frames (frame header bytes 4..8 != 0).
        let wal_bytes = std::fs::read(&wal_path).expect("WAL file must exist after insert_target");
        assert!(wal_bytes.len() > 32, "WAL must contain header + frames");
        let page_size = u32::from_be_bytes(wal_bytes[8..12].try_into().unwrap()) as usize;
        let frame_size = 24 + page_size;
        let mut offset = 32;
        let mut commit_frames = 0usize;
        while offset + frame_size <= wal_bytes.len() {
            let db_size_after_commit =
                u32::from_be_bytes(wal_bytes[offset + 4..offset + 8].try_into().unwrap());
            if db_size_after_commit > 0 {
                commit_frames += 1;
            }
            offset += frame_size;
        }
        assert_eq!(
            commit_frames, 1,
            "single insert_target must publish both skill_targets and deployments in ONE durable WAL commit"
        );

        // Verify a second reader connection observes both views atomically.
        let reader = rusqlite::Connection::open(&db_path).unwrap();
        let legacy_count: i64 = reader
            .query_row(
                "SELECT COUNT(*) FROM skill_targets WHERE skill_id = 's-wal'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let unified_count: i64 = reader
            .query_row(
                "SELECT COUNT(*) FROM deployments WHERE skill_id = 's-wal'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(legacy_count, 1);
        assert_eq!(unified_count, 1);

        // Also confirm BEFORE INSERT ... RAISE(FAIL) side effects still survive failure.
        store
            .insert_skill(&sample_skill(
                "s-wal-rf",
                &scratch.path().join("center/s-wal-rf").to_string_lossy(),
            ))
            .unwrap();
        {
            let conn = store.conn.lock().unwrap();
            conn.execute_batch(
                "CREATE TABLE rf_log (n INTEGER);
                 CREATE TRIGGER rf_once BEFORE INSERT ON skill_targets
                 WHEN NEW.skill_id = 's-wal-rf' AND NOT EXISTS (SELECT 1 FROM rf_log)
                 BEGIN
                     INSERT INTO rf_log VALUES (1);
                     SELECT RAISE(FAIL, 'refuse first');
                 END;",
            )
            .unwrap();
        }
        let rf_rec = SkillTargetRecord {
            id: "t-wal-rf".to_string(),
            skill_id: "s-wal-rf".to_string(),
            tool: "claude_code".to_string(),
            target_path: scratch
                .path()
                .join("claude/skills/s-wal-rf")
                .to_string_lossy()
                .to_string(),
            mode: "symlink".to_string(),
            status: "ok".to_string(),
            synced_at: Some(200),
            last_error: None,
            source_hash: None,
        };
        assert!(store.insert_target(&rf_rec).is_err());
        assert!(store.get_targets_for_skill("s-wal-rf").unwrap().is_empty());
        assert!(store.list_deployments_for_skill("s-wal-rf").unwrap().is_empty());
        store.insert_target(&rf_rec).unwrap();
        assert_eq!(store.get_targets_for_skill("s-wal-rf").unwrap().len(), 1);
        assert_eq!(store.list_deployments_for_skill("s-wal-rf").unwrap().len(), 1);
    }

    #[test]
    fn r2_signoff_m5_multi_volume_reinsert_and_single_target_delete_preserve_other_volume_rows() {
        fn build_migrated_multi_volume_db(db_path: &std::path::PathBuf) -> SkillStore {
            let seed = SkillStore::new(db_path).unwrap();
            drop(seed);
            {
                let conn = rusqlite::Connection::open(db_path).unwrap();
                conn.execute_batch(
                    "PRAGMA foreign_keys=OFF;
                     DROP TABLE target_entries;
                     DROP TABLE deployments;
                     DROP TABLE deployment_targets;
                     PRAGMA user_version = 9;
                     PRAGMA foreign_keys=ON;

                     INSERT INTO skills (id, name, source_type, central_path, enabled, created_at, updated_at, status)
                     VALUES
                         ('s-one', 'one', 'local', 'C:\\center\\one', 1, 10, 10, 'ok'),
                         ('s-two', 'two', 'local', 'C:\\center\\two', 1, 10, 10, 'ok');

                     INSERT INTO skill_targets (id, skill_id, tool, target_path, mode, status, synced_at)
                     VALUES
                         ('t-1', 's-one', 'claude_code', 'C:/old/skills/one', 'symlink', 'ok', 100),
                         ('t-2', 's-two', 'claude_code', 'D:/new/skills/two', 'symlink', 'ok', 200);",
                )
                .unwrap();
            }
            SkillStore::new(db_path).unwrap()
        }

        let scratch = Scratch::new();

        // 1. Re-inserting unchanged D-drive record via `insert_target` must NOT rewrite
        //    `global:claude_code`'s C-drive root or corrupt `s-one`'s physical reconstruction.
        let store_reinsert =
            build_migrated_multi_volume_db(&scratch.path().join("m5-reinsert.db"));
        store_reinsert
            .insert_target(&SkillTargetRecord {
                id: "t-2".to_string(),
                skill_id: "s-two".to_string(),
                tool: "claude_code".to_string(),
                target_path: "D:/new/skills/two".to_string(),
                mode: "symlink".to_string(),
                status: "ok".to_string(),
                synced_at: Some(300),
                last_error: None,
                source_hash: None,
            })
            .unwrap();

        let projections = store_reinsert.list_all_skill_deployment_projections().unwrap();
        assert_eq!(projections.len(), 2);
        for proj in &projections {
            let reconstructed = format!(
                "{}/{}",
                proj.target_skills_dir.trim_end_matches(['/', '\\']),
                proj.relative_path.trim_start_matches(['/', '\\'])
            );
            assert!(
                same_platform_path(&reconstructed, &proj.target_path),
                "reconstructed {reconstructed} != recorded {} for {}",
                proj.target_path,
                proj.skill_id
            );
        }
        let primary = store_reinsert
            .get_deployment_target("global:claude_code")
            .unwrap()
            .unwrap();
        assert!(same_platform_path(&primary.skills_dir, "C:/old/skills"));

        // 2. Deleting ONLY `global:claude_code` must keep `s-two` intact in BOTH
        //    unified `deployments` and legacy `skill_targets`.
        let store_delete = build_migrated_multi_volume_db(&scratch.path().join("m5-delete.db"));
        assert!(store_delete
            .delete_deployment_target("global:claude_code")
            .unwrap());

        let remaining_unified = store_delete.list_all_skill_deployment_projections().unwrap();
        let remaining_legacy = store_delete.get_all_targets().unwrap();
        assert_eq!(remaining_unified.len(), 1);
        assert_eq!(remaining_unified[0].skill_id, "s-two");
        assert!(same_platform_path(
            &remaining_unified[0].target_path,
            "D:/new/skills/two"
        ));
        assert_eq!(
            remaining_legacy.len(),
            1,
            "deleting primary global target must preserve other-volume legacy skill_targets row"
        );
        assert_eq!(remaining_legacy[0].skill_id, "s-two");
        assert!(same_platform_path(
            &remaining_legacy[0].target_path,
            "D:/new/skills/two"
        ));
    }

    #[test]
    fn r2_signoff_m5_deleting_enclosing_secondary_target_preserves_surviving_primary_legacy_row() {
        let scratch = Scratch::new();
        let db_path = scratch.path().join("m5-enclosing-delete.db");
        let seed = SkillStore::new(&db_path).unwrap();
        drop(seed);
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch(
                r#"
                PRAGMA foreign_keys=OFF;
                DROP TABLE target_entries;
                DROP TABLE deployments;
                DROP TABLE deployment_targets;
                PRAGMA user_version = 9;
                PRAGMA foreign_keys=ON;

                INSERT INTO settings (key, value)
                VALUES ('custom_tool_paths', '{"claude_code":"C:/agents/skills"}');

                INSERT INTO skills (id, name, source_type, central_path, enabled, created_at, updated_at, status)
                VALUES
                    ('s-one', 'one', 'local', 'C:\center\one', 1, 10, 10, 'ok'),
                    ('s-two', 'two', 'local', 'C:\center\two', 1, 10, 10, 'ok');

                INSERT INTO skill_targets (id, skill_id, tool, target_path, mode, status, synced_at)
                VALUES
                    ('t-1', 's-one', 'claude_code', 'C:/agents/skills/one', 'symlink', 'ok', 100),
                    ('t-2', 's-two', 'claude_code', 'C:/agents/two', 'symlink', 'ok', 200);
                "#,
            )
            .unwrap();
        }

        // Migration binds `s-one` to primary (`C:/agents/skills`) and `s-two` to an
        // enclosing secondary target (`global:claude_code:legacy:*` rooted at `C:/agents`).
        let store = SkillStore::new(&db_path).unwrap();
        let targets = store
            .list_deployment_targets_by_kind(TargetKind::GlobalAgent)
            .unwrap();
        let secondary = targets
            .iter()
            .find(|t| t.agent_key == "claude_code" && t.id.starts_with("global:claude_code:legacy:"))
            .expect("enclosing secondary target must exist");
        assert!(same_platform_path(&secondary.skills_dir, "C:/agents"));

        // Deleting only the enclosing secondary target must remove `s-two` from both
        // representations while preserving `s-one` in BOTH unified and legacy tables.
        assert!(store.delete_deployment_target(&secondary.id).unwrap());

        assert!(
            store.list_deployments_for_skill("s-two").unwrap().is_empty(),
            "deleted secondary skill must have 0 unified deployments"
        );
        assert!(
            store.get_targets_for_skill("s-two").unwrap().is_empty(),
            "deleted secondary skill must have 0 legacy skill_targets rows"
        );
        assert_eq!(
            store.list_deployments_for_skill("s-one").unwrap().len(),
            1,
            "surviving primary skill must retain 1 unified deployment"
        );
        let surviving_legacy = store.get_targets_for_skill("s-one").unwrap();
        assert_eq!(
            surviving_legacy.len(),
            1,
            "deleting enclosing secondary target must preserve surviving primary legacy row"
        );
        assert!(same_platform_path(
            &surviving_legacy[0].target_path,
            "C:/agents/skills/one"
        ));
    }

    #[test]
    fn shared_user_agents_target_is_idempotent_and_preserves_user_prefs() {
        let scratch = Scratch::new();
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();

        let created = ensure_shared_user_agents_target(&store).unwrap();
        assert_eq!(created.id, SHARED_USER_AGENTS_TARGET_ID);
        assert_eq!(created.kind, TargetKind::SharedDir);
        assert_eq!(created.agent_key, SHARED_USER_AGENTS_KEY);
        assert_eq!(created.display_name, SHARED_USER_AGENTS_DISPLAY_NAME);
        assert_eq!(created.discovery_source, "builtin_shared");
        assert!(created.enabled);
        assert_eq!(created.sync_mode_override, None);
        let expected_dir = scratch.path().join("home").join(".agents").join("skills");
        assert!(same_platform_path(
            &created.skills_dir,
            &expected_dir.to_string_lossy()
        ));

        // Flip user preferences (`enabled = false`, `sync_mode_override = Some("copy")`)
        // and confirm a subsequent ensure call preserves them.
        let mut customized = created.clone();
        customized.enabled = false;
        customized.sync_mode_override = Some("copy".to_string());
        store.upsert_deployment_target(&customized).unwrap();

        let ensured_again = ensure_shared_user_agents_target(&store).unwrap();
        assert_eq!(ensured_again.id, SHARED_USER_AGENTS_TARGET_ID);
        assert!(!ensured_again.enabled);
        assert_eq!(ensured_again.sync_mode_override.as_deref(), Some("copy"));
    }

    #[test]
    fn broken_link_and_owner_metadata_round_trip_through_target_entries() {
        let scratch = Scratch::new();
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();
        let target = ensure_shared_user_agents_target(&store).unwrap();

        let broken = TargetEntryRecord {
            id: "entry-broken".to_string(),
            target_id: target.id.clone(),
            relative_path: "dangling-skill".to_string(),
            found_path: format!("{}/dangling-skill", target.skills_dir),
            frontmatter_name: None,
            fingerprint: None,
            ownership_class: OwnershipClass::BrokenLink,
            matched_skill_id: None,
            user_disposition: UserDisposition::Inbox,
            owner_hint: Some("broken_link".to_string()),
            link_target: Some(r"C:\missing\dangling-skill".to_string()),
            first_seen_at: 100,
            last_seen_at: 100,
        };
        let saved = store.upsert_target_entry_observation(&broken).unwrap();
        assert_eq!(saved.ownership_class, OwnershipClass::BrokenLink);
        assert_eq!(saved.owner_hint.as_deref(), Some("broken_link"));
        assert_eq!(
            saved.link_target.as_deref(),
            Some(r"C:\missing\dangling-skill")
        );
        assert_eq!(store.count_pending_inbox_entries().unwrap(), 1);

        // External-owned entry preserves existing owner_hint when a rescan passes None,
        // while updating live link_target.
        let orca = TargetEntryRecord {
            id: "entry-orca".to_string(),
            target_id: target.id.clone(),
            relative_path: "orca-cli".to_string(),
            found_path: format!("{}/orca-cli", target.skills_dir),
            frontmatter_name: Some("orca-cli".to_string()),
            fingerprint: Some("fp-orca".to_string()),
            ownership_class: OwnershipClass::ThirdParty,
            matched_skill_id: None,
            user_disposition: UserDisposition::ExternalOwned,
            owner_hint: Some("orca".to_string()),
            link_target: Some(r"C:\Users\me\.agents\skills\orca-cli".to_string()),
            first_seen_at: 200,
            last_seen_at: 200,
        };
        store.upsert_target_entry_observation(&orca).unwrap();
        let rescan = TargetEntryRecord {
            owner_hint: None,
            link_target: Some(r"C:\Program Files\Orca\resources\orca-cli".to_string()),
            last_seen_at: 300,
            ..orca
        };
        let updated = store.upsert_target_entry_observation(&rescan).unwrap();
        assert_eq!(updated.user_disposition, UserDisposition::ExternalOwned);
        assert_eq!(updated.owner_hint.as_deref(), Some("orca"));
        assert_eq!(
            updated.link_target.as_deref(),
            Some(r"C:\Program Files\Orca\resources\orca-cli")
        );
    }
}
