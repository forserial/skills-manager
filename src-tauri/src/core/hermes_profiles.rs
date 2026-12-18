//! Hermes Agent named-profile auto-discovery, explicit instance / WSL
//! registration, `.bundled_manifest` & `.hub/lock.json` classification, and
//! `.curator_ledger.jsonl` provenance enrichment (Stage 2 Track 3 · sm-w5y.5).
//!
//! All filesystem probes here are strictly read-only, never read secret files
//! (`.env`, auth configs, API keys), and never touch `\\wsl.localhost\...` or
//! `\\wsl$\...` paths unless the distribution is already verified running via
//! `wsl.exe -l --running`.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};

use crate::core::central_repo;
#[cfg(all(windows, not(test)))]
use crate::core::process;
use crate::core::skill_store::SkillStore;
use crate::core::target_registry::{
    agent_instance_target_id, global_target_id, is_wsl_unc_path, normalize_relative_path,
    strip_lexical_prefix, wsl_distro_from_unc_path, DeploymentTargetRecord, TargetKind,
};
use crate::core::tool_adapters;

/// Maximum bytes read from `profile.yaml`, `.bundled_manifest`, `.curator_suppressed`,
/// or `.hub/lock.json` so corrupt/adversarial files never exhaust memory.
pub(crate) const MAX_METADATA_FILE_BYTES: u64 = 2 * 1024 * 1024;

/// Maximum tail window scanned from `.curator_ledger.jsonl` (append-only log).
const MAX_LEDGER_TAIL_BYTES: u64 = 2 * 1024 * 1024;

/// Directory names excluded by Hermes `_is_runtime_cache` in `tools/skills_sync.py`.
const HERMES_RUNTIME_CACHE_DIRS: &[&str] = &[
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    "node_modules",
    ".venv",
    "venv",
];

/// Non-secret metadata parsed for a discovered Hermes named profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HermesProfileMeta {
    pub name: String,
    pub display_name: String,
    pub hidden: bool,
    pub no_bundled_skills: bool,
    pub profile_dir: PathBuf,
    pub skills_dir: PathBuf,
}

/// Best-effort provenance hint parsed from Hermes `.curator_ledger.jsonl`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProvenanceHintDto {
    pub source: String,
    pub last_action: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recorded_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub absorbed_into: Option<String>,
}

/// Result of checking whether a target's skills root can be scanned without
/// waking any stopped WSL distribution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetRootAccessibility {
    Accessible,
    WslDistroStopped(String),
    Inaccessible,
}

// ── RFC 1321 MD5 (pure Rust, matches Python hashlib.md5 byte-for-byte) ──

/// Incremental RFC 1321 MD5 hasher used exclusively for verifying Hermes
/// `.bundled_manifest` origin hashes (`tools/skills_sync.py:dir_hash`).
#[derive(Clone)]
struct Md5Hasher {
    state: [u32; 4],
    buffer: [u8; 64],
    buffer_len: usize,
    total_bits: u64,
}

impl Md5Hasher {
    fn new() -> Self {
        Self {
            state: [0x6745_2301, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476],
            buffer: [0u8; 64],
            buffer_len: 0,
            total_bits: 0,
        }
    }

    fn update(&mut self, mut input: &[u8]) {
        self.total_bits = self.total_bits.wrapping_add((input.len() as u64) << 3);

        if self.buffer_len > 0 {
            let need = 64 - self.buffer_len;
            let take = need.min(input.len());
            self.buffer[self.buffer_len..self.buffer_len + take].copy_from_slice(&input[..take]);
            self.buffer_len += take;
            input = &input[take..];

            if self.buffer_len == 64 {
                let block = self.buffer;
                self.compress(&block);
                self.buffer_len = 0;
            }
        }

        while input.len() >= 64 {
            let block: [u8; 64] = input[..64].try_into().expect("slice length checked");
            self.compress(&block);
            input = &input[64..];
        }

        if !input.is_empty() {
            self.buffer[..input.len()].copy_from_slice(input);
            self.buffer_len = input.len();
        }
    }

    fn finalize_hex(mut self) -> String {
        let total_bits = self.total_bits;
        self.buffer[self.buffer_len] = 0x80;
        self.buffer_len += 1;

        if self.buffer_len > 56 {
            self.buffer[self.buffer_len..64].fill(0);
            let block = self.buffer;
            self.compress(&block);
            self.buffer_len = 0;
        }

        self.buffer[self.buffer_len..56].fill(0);
        self.buffer[56..64].copy_from_slice(&total_bits.to_le_bytes());
        let block = self.buffer;
        self.compress(&block);

        let mut digest = [0u8; 16];
        for (idx, word) in self.state.iter().enumerate() {
            digest[idx * 4..(idx + 1) * 4].copy_from_slice(&word.to_le_bytes());
        }
        hex::encode(digest)
    }

    fn compress(&mut self, block: &[u8; 64]) {
        const SHIFTS: [u32; 64] = [
            7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22,
            5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20,
            4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23,
            6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
        ];
        const K: [u32; 64] = [
            0xd76a_a478, 0xe8c7_b756, 0x2420_70db, 0xc1bd_ceee,
            0xf57c_0faf, 0x4787_c62a, 0xa830_4613, 0xfd46_9501,
            0x6980_98d8, 0x8b44_f7af, 0xffff_5bb1, 0x895c_d7be,
            0x6b90_1122, 0xfd98_7193, 0xa679_438e, 0x49b4_0821,
            0xf61e_2562, 0xc040_b340, 0x265e_5a51, 0xe9b6_c7aa,
            0xd62f_105d, 0x0244_1453, 0xd8a1_e681, 0xe7d3_fbc8,
            0x21e1_cde6, 0xc337_07d6, 0xf4d5_0d87, 0x455a_14ed,
            0xa9e3_e905, 0xfcef_a3f8, 0x676f_02d9, 0x8d2a_4c8a,
            0xfffa_3942, 0x8771_f681, 0x6d9d_6122, 0xfde5_380c,
            0xa4be_ea44, 0x4bde_cfa9, 0xf6bb_4b60, 0xbebf_bc70,
            0x289b_7ec6, 0xeaa1_27fa, 0xd4ef_3085, 0x0488_1d05,
            0xd9d4_d039, 0xe6db_99e5, 0x1fa2_7cf8, 0xc4ac_5665,
            0xf429_2244, 0x432a_ff97, 0xab94_23a7, 0xfc93_a039,
            0x655b_59c3, 0x8f0c_cc92, 0xffef_f47d, 0x8584_5dd1,
            0x6fa8_7e4f, 0xfe2c_e6e0, 0xa301_4314, 0x4e08_11a1,
            0xf753_7e82, 0xbd3a_f235, 0x2ad7_d2bb, 0xeb86_d391,
        ];

        let mut m = [0u32; 16];
        for (idx, chunk) in block.chunks_exact(4).enumerate() {
            m[idx] = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        }

        let [mut a, mut b, mut c, mut d] = self.state;
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | ((!b) & d), i),
                16..=31 => ((d & b) | ((!d) & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | (!d)), (7 * i) % 16),
            };
            let temp = d;
            d = c;
            c = b;
            let sum = a.wrapping_add(f).wrapping_add(K[i]).wrapping_add(m[g]);
            b = b.wrapping_add(sum.rotate_left(SHIFTS[i]));
            a = temp;
        }

        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
    }
}

#[cfg(test)]
pub(crate) fn md5_hex(data: &[u8]) -> String {
    let mut hasher = Md5Hasher::new();
    hasher.update(data);
    hasher.finalize_hex()
}

// ── WSL non-wake guard ──

#[cfg(test)]
static TEST_RUNNING_WSL_DISTROS: std::sync::OnceLock<std::sync::Mutex<Option<Vec<String>>>> =
    std::sync::OnceLock::new();

/// Test hook overriding the list of running WSL distributions so unit tests
/// never spawn `wsl.exe` or touch real WSL shares.
#[cfg(test)]
pub(crate) fn set_test_running_wsl_distros(distros: Option<Vec<String>>) {
    let mut guard = TEST_RUNNING_WSL_DISTROS
        .get_or_init(|| std::sync::Mutex::new(None))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    *guard = distros;
}

/// Decode `wsl.exe -l --running -q` output (handles both Windows default
/// UTF-16LE with/without BOM and UTF-8 when `WSL_UTF8=1`).
pub fn parse_wsl_running_output(raw: &[u8]) -> Vec<String> {
    let decoded = if raw.starts_with(&[0xFF, 0xFE])
        || (raw.len() >= 2 && raw.len() % 2 == 0 && raw.iter().skip(1).step_by(2).any(|&b| b == 0))
    {
        let start = if raw.starts_with(&[0xFF, 0xFE]) { 2 } else { 0 };
        let units: Vec<u16> = raw[start..]
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(raw).into_owned()
    };

    decoded
        .trim_start_matches('\u{feff}')
        .lines()
        .map(|line| line.trim().trim_matches('\0'))
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect()
}

/// List currently running WSL distributions without starting any stopped distro.
pub fn running_wsl_distros() -> Vec<String> {
    #[cfg(test)]
    {
        let guard = TEST_RUNNING_WSL_DISTROS
            .get_or_init(|| std::sync::Mutex::new(None))
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        return guard.clone().unwrap_or_default();
    }

    #[cfg(all(windows, not(test)))]
    {
        let output = process::hidden_command("wsl.exe")
            .env("WSL_UTF8", "1")
            .args(["-l", "--running", "-q"])
            .output();
        match output {
            Ok(out) if out.status.success() => parse_wsl_running_output(&out.stdout),
            _ => Vec::new(),
        }
    }

    #[cfg(all(not(windows), not(test)))]
    {
        Vec::new()
    }
}

/// True when `distro` is currently running in WSL (case-insensitive).
pub fn is_wsl_distro_running(distro: &str) -> bool {
    running_wsl_distros()
        .iter()
        .any(|running| running.eq_ignore_ascii_case(distro))
}

/// Lexical non-waking check: returns `Some(distro)` when `path` is a WSL UNC
/// path whose distribution is NOT currently running. Performs zero filesystem
/// syscalls against `path`.
pub fn is_stopped_wsl_path(path: &str) -> Option<String> {
    let distro = wsl_distro_from_unc_path(path)?;
    (!is_wsl_distro_running(&distro)).then_some(distro)
}

/// Lexical non-waking guard: fails before any filesystem syscall when `path`
/// targets a stopped WSL distribution.
pub fn ensure_wsl_path_running(path: &str) -> Result<()> {
    if let Some(distro) = is_stopped_wsl_path(path) {
        bail!(
            "WSL distribution {distro:?} is currently stopped; refusing to touch {} so the distro is not woken",
            path
        );
    }
    Ok(())
}

/// Check whether `skills_dir` can be read right now without waking a dormant WSL
/// distribution. Always inspects WSL UNC prefixes lexically before any OS call.
pub fn check_target_root_accessibility(skills_dir: &str) -> TargetRootAccessibility {
    if let Some(distro) = wsl_distro_from_unc_path(skills_dir) {
        if !is_wsl_distro_running(&distro) {
            return TargetRootAccessibility::WslDistroStopped(distro);
        }
    }
    if std::fs::read_dir(skills_dir).is_ok() {
        TargetRootAccessibility::Accessible
    } else {
        TargetRootAccessibility::Inaccessible
    }
}

// ── Hermes home root & named profile auto-discovery ──

fn safe_home_dir() -> Option<PathBuf> {
    central_repo::home_base_dir()
        .parent()
        .map(Path::to_path_buf)
}

/// Resolve the active Hermes default `skills` directory, honoring Settings
/// overrides, existing `global:hermes` registrations, and test home overrides
/// so unit tests never touch `%LOCALAPPDATA%\hermes`.
pub fn resolve_hermes_skills_dir(store: &SkillStore) -> Option<PathBuf> {
    let custom_paths = tool_adapters::custom_tool_paths(store);
    if let Some(configured) = custom_paths
        .get("hermes")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    {
        return Some(PathBuf::from(configured));
    }

    if let Ok(Some(global_target)) = store.get_deployment_target(&global_target_id("hermes")) {
        let dir = global_target.skills_dir.trim();
        if !dir.is_empty() && !dir.starts_with("global://") {
            return Some(PathBuf::from(dir));
        }
    }

    let home = safe_home_dir()?;
    let windows_local = home
        .join("AppData")
        .join("Local")
        .join("hermes")
        .join("skills");
    if windows_local.is_dir() {
        return Some(windows_local);
    }

    #[cfg(all(windows, not(test)))]
    if let Some(local_data) = dirs::data_local_dir() {
        let candidate = local_data.join("hermes").join("skills");
        if candidate.is_dir() {
            return Some(candidate);
        }
    }

    let dot_hermes = home.join(".hermes").join("skills");
    if dot_hermes.is_dir() {
        return Some(dot_hermes);
    }

    None
}

/// Derive the Hermes home root (`<skills_dir>/..`). Returns `None` for WSL UNC
/// roots whose distribution is stopped so discovery never wakes a dormant distro.
pub fn resolve_hermes_home_root(store: &SkillStore) -> Option<PathBuf> {
    let skills_dir = resolve_hermes_skills_dir(store)?;
    let raw = skills_dir.to_string_lossy();
    if let Some(distro) = wsl_distro_from_unc_path(&raw) {
        if !is_wsl_distro_running(&distro) {
            return None;
        }
    }
    skills_dir.parent().map(Path::to_path_buf)
}

/// Strictly read a regular file up to `max_bytes`. Returns `Ok(None)` only when
/// `path` does not exist; fails closed on symlinks, FIFOs/special files,
/// directories, I/O errors, or files exceeding `max_bytes`.
pub(crate) fn read_regular_file_strict_capped(path: &Path, max_bytes: u64) -> Result<Option<Vec<u8>>> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(err).with_context(|| format!("failed to inspect {}", path.display()));
        }
    };
    if !meta.file_type().is_file() {
        bail!("{} is not a regular file", path.display());
    }
    let file = File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
    let mut buf = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)
        .with_context(|| format!("failed to read {}", path.display()))?;
    if (buf.len() as u64) > max_bytes {
        bail!(
            "{} exceeds maximum allowed size ({max_bytes} bytes)",
            path.display()
        );
    }
    Ok(Some(buf))
}

fn read_regular_file_capped(path: &Path, max_bytes: u64) -> Option<Vec<u8>> {
    read_regular_file_strict_capped(path, max_bytes).ok().flatten()
}

/// Parse ONLY non-secret display fields from `<profile_dir>/profile.yaml`.
/// Never reads `.env`, auth configs, or API keys.
fn parse_profile_yaml(profile_dir: &Path) -> (Option<String>, bool) {
    let yaml_path = profile_dir.join("profile.yaml");
    let Some(bytes) = read_regular_file_capped(&yaml_path, MAX_METADATA_FILE_BYTES) else {
        return (None, false);
    };
    let text = String::from_utf8_lossy(&bytes);
    let Ok(doc) = serde_yaml::from_str::<serde_yaml::Value>(text.as_ref()) else {
        return (None, false);
    };

    let display_name = doc
        .get("display_name")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let hidden = doc
        .get("ui_meta")
        .and_then(|ui| ui.get("hermes-bots"))
        .and_then(|bots| bots.get("hidden"))
        .and_then(|flag| flag.as_bool())
        .unwrap_or(false);

    (display_name, hidden)
}

/// Discover Hermes named profiles under `<hermes_root>/profiles` without writing
/// anything to disk or SQLite.
pub fn discover_hermes_profiles_in_root(hermes_root: &Path) -> Result<Vec<HermesProfileMeta>> {
    let profiles_root = hermes_root.join("profiles");
    let Ok(root_meta) = std::fs::symlink_metadata(&profiles_root) else {
        return Ok(Vec::new());
    };
    if root_meta.file_type().is_symlink() || !root_meta.file_type().is_dir() {
        return Ok(Vec::new());
    }

    let canon_profiles_root = dunce::canonicalize(&profiles_root)
        .with_context(|| format!("failed to canonicalize {}", profiles_root.display()))?;

    let mut discovered = Vec::new();
    let entries = std::fs::read_dir(&profiles_root)
        .with_context(|| format!("failed to read {}", profiles_root.display()))?;

    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.is_empty() || name.starts_with('.') {
            continue;
        }

        let profile_dir = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&profile_dir) else {
            continue;
        };

        if meta.file_type().is_symlink() {
            let Ok(canon_profile) = dunce::canonicalize(&profile_dir) else {
                continue;
            };
            if !canon_profile.starts_with(&canon_profiles_root)
                || canon_profile == canon_profiles_root
                || !canon_profile.is_dir()
            {
                continue;
            }
        } else if !meta.file_type().is_dir() {
            continue;
        }

        let skills_dir = profile_dir.join("skills");
        let Ok(skills_meta) = std::fs::symlink_metadata(&skills_dir) else {
            continue;
        };
        if skills_meta.file_type().is_symlink() {
            let Ok(canon_skills) = dunce::canonicalize(&skills_dir) else {
                continue;
            };
            if !canon_skills.starts_with(&canon_profiles_root) || !canon_skills.is_dir() {
                continue;
            }
        } else if !skills_meta.file_type().is_dir() {
            continue;
        }

        let (parsed_display_name, hidden) = parse_profile_yaml(&profile_dir);
        let display_label = parsed_display_name.unwrap_or_else(|| name.clone());
        let display_name = format!("Hermes ({display_label})");
        let no_bundled_skills = profile_dir
            .join(".no-bundled-skills")
            .symlink_metadata()
            .is_ok();

        discovered.push(HermesProfileMeta {
            name,
            display_name,
            hidden,
            no_bundled_skills,
            profile_dir,
            skills_dir,
        });
    }

    discovered.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(discovered)
}

/// Discover Hermes named profiles under `hermes_root` and upsert each one into
/// `deployment_targets` (preserving user toggles `enabled`, `auto_link_identical`,
/// `hidden`, and `sync_mode_override` if the target already exists).
pub fn discover_and_register_hermes_profiles_at(
    store: &SkillStore,
    hermes_root: &Path,
) -> Result<Vec<DeploymentTargetRecord>> {
    let profiles = discover_hermes_profiles_in_root(hermes_root)?;
    let now = chrono::Utc::now().timestamp_millis();
    let mut registered = Vec::with_capacity(profiles.len());

    for profile in profiles {
        let instance_key = format!("profile:{}", profile.name);
        let record = DeploymentTargetRecord {
            id: agent_instance_target_id("hermes", &instance_key),
            kind: TargetKind::AgentInstance,
            agent_key: "hermes".to_string(),
            instance_key: Some(instance_key),
            project_id: None,
            display_name: profile.display_name,
            skills_dir: profile.skills_dir.to_string_lossy().to_string(),
            disabled_dir: None,
            recursive_scan: true,
            sync_mode_override: Some("copy".to_string()),
            auto_link_identical: false,
            discovery_source: "hermes_profile".to_string(),
            enabled: true,
            hidden: profile.hidden,
            created_at: now,
            updated_at: now,
        };
        let saved = store.upsert_discovered_target_preserving_prefs(&record)?;
        registered.push(saved);
    }

    Ok(registered)
}

/// Auto-discover Hermes named profiles from the resolved Hermes home root and
/// register them in `deployment_targets`.
pub fn discover_and_register_hermes_profiles(
    store: &SkillStore,
) -> Result<Vec<DeploymentTargetRecord>> {
    let Some(hermes_root) = resolve_hermes_home_root(store) else {
        return Ok(Vec::new());
    };
    discover_and_register_hermes_profiles_at(store, &hermes_root)
}

/// Build preview records for Hermes named profiles without writing to SQLite
/// (`CODEX-W2-24`).
pub fn preview_hermes_profiles(store: &SkillStore) -> Result<Vec<DeploymentTargetRecord>> {
    let Some(hermes_root) = resolve_hermes_home_root(store) else {
        return Ok(Vec::new());
    };
    let profiles = discover_hermes_profiles_in_root(&hermes_root)?;
    let now = chrono::Utc::now().timestamp_millis();
    Ok(profiles
        .into_iter()
        .map(|profile| {
            let instance_key = format!("profile:{}", profile.name);
            DeploymentTargetRecord {
                id: agent_instance_target_id("hermes", &instance_key),
                kind: TargetKind::AgentInstance,
                agent_key: "hermes".to_string(),
                instance_key: Some(instance_key),
                project_id: None,
                display_name: profile.display_name,
                skills_dir: profile.skills_dir.to_string_lossy().to_string(),
                disabled_dir: None,
                recursive_scan: true,
                sync_mode_override: Some("copy".to_string()),
                auto_link_identical: false,
                discovery_source: "hermes_profile".to_string(),
                enabled: true,
                hidden: profile.hidden,
                created_at: now,
                updated_at: now,
            }
        })
        .collect())
}

/// Normalize a user-supplied instance `skills_dir` at registration time
/// (`CODEX-W2-15`).
///
/// - Preserves absolute WSL UNC paths (`\\wsl.localhost\...`, `\\wsl$\...`)
///   purely lexically without touching the filesystem or waking stopped distros.
/// - Rejects drive-relative Windows paths (`C:foo`) explicitly.
/// - Resolves local relative paths (and `.` / `..` segments) against the
///   current working directory and canonicalizes the path (or its deepest
///   existing ancestor) via `dunce` so the registered target never drifts when
///   future invocations run from another working directory.
pub fn normalize_instance_skills_dir(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        bail!("Invalid skills_dir for agent instance target");
    }

    if is_wsl_unc_path(trimmed) {
        return Ok(trimmed.to_string());
    }

    let bytes = trimmed.as_bytes();
    if bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && !matches!(bytes.get(2), Some(b'\\') | Some(b'/'))
    {
        bail!(
            "Drive-relative path '{trimmed}' is not supported for agent instance targets; pass a full path"
        );
    }

    let path = Path::new(trimmed);
    let abs = if path.is_relative() {
        std::env::current_dir()
            .context("Failed to resolve current working directory for relative target path")?
            .join(path)
    } else {
        path.to_path_buf()
    };

    let lexical = normalize_lexical_abs(&abs);
    if let Ok(canon) = dunce::canonicalize(&lexical) {
        return Ok(canon.to_string_lossy().to_string());
    }

    // Path does not exist yet: canonicalize the deepest existing ancestor so
    // symlinks / short 8.3 names / casing are stabilized without creating dirs.
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cursor = lexical.as_path();
    while let Some(name) = cursor.file_name() {
        tail.push(name.to_os_string());
        let Some(parent) = cursor.parent() else {
            break;
        };
        cursor = parent;
        if cursor.exists() {
            if let Ok(mut base) = dunce::canonicalize(cursor) {
                for segment in tail.into_iter().rev() {
                    base.push(segment);
                }
                return Ok(base.to_string_lossy().to_string());
            }
            break;
        }
    }

    Ok(lexical.to_string_lossy().to_string())
}

fn normalize_lexical_abs(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    let mut normal_depth = 0usize;
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if normal_depth > 0 {
                    out.pop();
                    normal_depth -= 1;
                }
            }
            Component::Normal(seg) => {
                out.push(seg);
                normal_depth += 1;
            }
        }
    }
    out
}

/// Validate inputs and construct the `DeploymentTargetRecord` for an explicit
/// agent instance target without writing to SQLite (shared by registration and
/// `--dry-run` preview — `CODEX-W2-15`, `CODEX-W2-24`).
pub fn build_agent_instance_target_record(
    agent_key: &str,
    instance_key: &str,
    display_name: &str,
    skills_dir: &str,
    recursive_scan: bool,
    sync_mode_override: Option<String>,
) -> Result<DeploymentTargetRecord> {
    let agent_key = agent_key.trim();
    let instance_key = instance_key.trim();
    let display_name = display_name.trim();
    let normalized_skills_dir = normalize_instance_skills_dir(skills_dir)?;

    if agent_key.is_empty() || agent_key.chars().any(char::is_control) {
        bail!("Invalid agent_key for agent instance target");
    }
    if instance_key.is_empty() || instance_key.chars().any(char::is_control) {
        bail!("Invalid instance_key for agent instance target");
    }

    let is_wsl = is_wsl_unc_path(&normalized_skills_dir);
    let effective_sync_mode = if is_wsl {
        Some("copy".to_string())
    } else if let Some(mode) = sync_mode_override {
        match mode.as_str() {
            "copy" | "symlink" => Some(mode),
            other => bail!("Invalid sync_mode_override: '{other}' (expected 'copy' or 'symlink')"),
        }
    } else if agent_key == "hermes" {
        Some("copy".to_string())
    } else {
        None
    };

    let now = chrono::Utc::now().timestamp_millis();
    let label = if display_name.is_empty() {
        format!("{agent_key} ({instance_key})")
    } else {
        display_name.to_string()
    };

    Ok(DeploymentTargetRecord {
        id: agent_instance_target_id(agent_key, instance_key),
        kind: TargetKind::AgentInstance,
        agent_key: agent_key.to_string(),
        instance_key: Some(instance_key.to_string()),
        project_id: None,
        display_name: label,
        skills_dir: normalized_skills_dir,
        disabled_dir: None,
        recursive_scan: recursive_scan || agent_key == "hermes",
        sync_mode_override: effective_sync_mode,
        auto_link_identical: false,
        discovery_source: if is_wsl { "wsl_manual" } else { "manual" }.to_string(),
        enabled: true,
        hidden: false,
        created_at: now,
        updated_at: now,
    })
}

/// Explicitly register a user-specified agent instance target (such as a running
/// WSL Hermes skills path `\\wsl.localhost\openclaw\home\openclaw\.hermes\skills`
/// or a custom local Hermes instance).
///
/// Forces `sync_mode_override = Some("copy")` automatically for WSL UNC paths
/// and never probes UNC paths on disk during registration so dormant distros are
/// never woken.
pub fn register_agent_instance_target(
    store: &SkillStore,
    agent_key: &str,
    instance_key: &str,
    display_name: &str,
    skills_dir: &str,
    recursive_scan: bool,
    sync_mode_override: Option<String>,
) -> Result<DeploymentTargetRecord> {
    let record = build_agent_instance_target_record(
        agent_key,
        instance_key,
        display_name,
        skills_dir,
        recursive_scan,
        sync_mode_override,
    )?;
    store.upsert_deployment_target(&record)
}

// ── Hermes .bundled_manifest & .curator_suppressed ──

/// Parsed `<skills_dir>/.bundled_manifest` entries.
#[derive(Debug, Clone, Default)]
pub struct BundledManifest {
    /// Maps bundled skill name -> optional origin MD5 hash (`None` for v1
    /// plain-name entries or empty hashes, which fail conservative to edited).
    pub entries: HashMap<String, Option<String>>,
}

impl BundledManifest {
    /// Parse `.bundled_manifest` content (stripping optional UTF-8 BOM per
    /// Hermes `tools/skills_sync.py:120`).
    pub fn parse(content: &str) -> Self {
        let mut entries = HashMap::new();
        for raw_line in content.trim_start_matches('\u{feff}').lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some((name, hash)) = line.split_once(':') {
                let name = name.trim();
                let hash = hash.trim();
                if !name.is_empty() {
                    let origin_hash = (!hash.is_empty()).then(|| hash.to_string());
                    entries.insert(name.to_string(), origin_hash);
                }
            } else {
                // v1 plain-name entry without hash -> treated as unverified origin.
                entries.insert(line.to_string(), None);
            }
        }
        Self { entries }
    }

    /// Read `<skills_dir>/.bundled_manifest` if present as a regular file.
    pub fn load(skills_dir: &Path) -> Self {
        let manifest_path = skills_dir.join(".bundled_manifest");
        let Some(bytes) = read_regular_file_capped(&manifest_path, MAX_METADATA_FILE_BYTES) else {
            return Self::default();
        };
        Self::parse(&String::from_utf8_lossy(&bytes))
    }

    /// Look up a bundled entry by frontmatter `name:` first, then leaf dir name.
    pub fn lookup(&self, frontmatter_name: Option<&str>, leaf_name: &str) -> Option<Option<&str>> {
        if let Some(name) = frontmatter_name {
            if let Some(hash) = self.entries.get(name) {
                return Some(hash.as_deref());
            }
        }
        self.entries.get(leaf_name).map(|hash| hash.as_deref())
    }
}

/// Read `<skills_dir>/.curator_suppressed` (informational set of pruned names).
pub fn read_curator_suppressed(skills_dir: &Path) -> HashSet<String> {
    let path = skills_dir.join(".curator_suppressed");
    let Some(bytes) = read_regular_file_capped(&path, MAX_METADATA_FILE_BYTES) else {
        return HashSet::new();
    };
    String::from_utf8_lossy(&bytes)
        .trim_start_matches('\u{feff}')
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_string)
        .collect()
}

struct WalkedSkillFile {
    components: Vec<String>,
    lower_components: Vec<String>,
    bytes: Vec<u8>,
    is_runtime_cache: bool,
}

fn is_hermes_runtime_cache(components: &[String]) -> bool {
    if components.is_empty() {
        return false;
    }
    let dir_parts = &components[..components.len() - 1];
    if dir_parts
        .iter()
        .any(|part| HERMES_RUNTIME_CACHE_DIRS.contains(&part.as_str()))
    {
        return true;
    }
    let file_name = components[components.len() - 1].as_str();
    file_name.ends_with(".pyc") || file_name.ends_with(".pyo")
}

/// Safely walk regular files under `skill_dir` without following symlinks or
/// opening special files (FIFOs/sockets).
fn collect_regular_files_for_hermes_hash(
    dir: &Path,
    prefix: &mut Vec<String>,
    out: &mut Vec<WalkedSkillFile>,
) -> Result<()> {
    let entries = std::fs::read_dir(dir)
        .with_context(|| format!("failed to read {}", dir.display()))?;
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(_) => continue,
        };
        let ft = meta.file_type();
        // Never follow symlinks or open FIFOs/sockets/devices.
        if ft.is_symlink() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if ft.is_dir() {
            prefix.push(name);
            collect_regular_files_for_hermes_hash(&path, prefix, out)?;
            prefix.pop();
        } else if ft.is_file() {
            let mut components = prefix.clone();
            components.push(name);
            let lower_components = components.iter().map(|c| c.to_lowercase()).collect();
            let is_runtime_cache = is_hermes_runtime_cache(&components);
            let bytes = std::fs::read(&path)
                .with_context(|| format!("failed to read {}", path.display()))?;
            out.push(WalkedSkillFile {
                components,
                lower_components,
                bytes,
                is_runtime_cache,
            });
        }
    }
    Ok(())
}

fn hash_walked_files(
    files: &[WalkedSkillFile],
    indices: &[usize],
    sep: &str,
) -> String {
    let mut hasher = Md5Hasher::new();
    for &idx in indices {
        let file = &files[idx];
        let rel = file.components.join(sep);
        hasher.update(rel.as_bytes());
        hasher.update(&file.bytes);
    }
    hasher.finalize_hex()
}

/// Compute Hermes's `dir_hash(directory, include_runtime_cache)` MD5 with the
/// requested path separator (`"/"` or `"\\"`).
pub fn hermes_dir_hash(
    skill_dir: &Path,
    sep: &str,
    include_runtime_cache: bool,
) -> Result<String> {
    let mut files = Vec::new();
    collect_regular_files_for_hermes_hash(skill_dir, &mut Vec::new(), &mut files)?;
    let mut indices: Vec<usize> = (0..files.len())
        .filter(|&i| include_runtime_cache || !files[i].is_runtime_cache)
        .collect();
    if sep == "\\" {
        // Python's `PureWindowsPath` compares case-folded path parts.
        indices.sort_by(|&a, &b| files[a].lower_components.cmp(&files[b].lower_components));
    } else {
        indices.sort_by(|&a, &b| files[a].components.cmp(&files[b].components));
    }
    Ok(hash_walked_files(&files, &indices, sep))
}

fn matches_any_variant(files: &[WalkedSkillFile], include_runtime_cache: bool, expected: &str) -> bool {
    let base_indices: Vec<usize> = (0..files.len())
        .filter(|&i| include_runtime_cache || !files[i].is_runtime_cache)
        .collect();

    let mut posix_order = base_indices.clone();
    posix_order.sort_by(|&a, &b| files[a].components.cmp(&files[b].components));

    if hash_walked_files(files, &posix_order, "/").eq_ignore_ascii_case(expected) {
        return true;
    }
    if hash_walked_files(files, &posix_order, "\\").eq_ignore_ascii_case(expected) {
        return true;
    }

    // Python on Windows sorts `Path` objects via case-folded `PureWindowsPath._cparts`,
    // which puts lowercase `assets/` or `references/` before uppercase `SKILL.md`.
    let mut win_order = base_indices;
    win_order.sort_by(|&a, &b| files[a].lower_components.cmp(&files[b].lower_components));
    if win_order != posix_order {
        if hash_walked_files(files, &win_order, "\\").eq_ignore_ascii_case(expected) {
            return true;
        }
        if hash_walked_files(files, &win_order, "/").eq_ignore_ascii_case(expected) {
            return true;
        }
    }

    false
}

/// Exact verifier matching Hermes `tools/skills_sync.py:190-216`:
/// - Rejects invalid/non-32-hex hashes conservatively (`false` -> `vendor_bundled_edited`).
/// - Accepts both POSIX `/` and Windows `\` separators (and both POSIX and
///   Windows `PureWindowsPath` sort orders).
/// - Checks runtime-cache-excluded hash first, then legacy unfiltered hash
///   (`include_runtime_cache=True`).
pub fn hermes_matches_origin_hash(skill_dir: &Path, origin_hash: &str) -> bool {
    if origin_hash.len() != 32 || !origin_hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return false;
    }

    let mut files = Vec::new();
    if collect_regular_files_for_hermes_hash(skill_dir, &mut Vec::new(), &mut files).is_err() {
        return false;
    }

    if matches_any_variant(&files, false, origin_hash) {
        return true;
    }

    let has_runtime_cache = files.iter().any(|f| f.is_runtime_cache);
    if has_runtime_cache && matches_any_variant(&files, true, origin_hash) {
        return true;
    }

    false
}

// ── Hermes .hub/lock.json reader ──

/// Index of skills installed via Hermes Hub (`<skills_dir>/.hub/lock.json`).
#[derive(Debug, Clone, Default)]
pub struct HubLockIndex {
    pub installed_keys: HashSet<String>,
    pub install_paths: HashSet<String>,
    case_insensitive: bool,
}

fn validated_in_tree_relative_path(raw: &str, skills_dir: &Path) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    // Allow either a clean relative path or an absolute path strictly inside `skills_dir`.
    if let Some(rel) = strip_lexical_prefix(trimmed, &skills_dir.to_string_lossy()) {
        let normalized = normalize_relative_path(&rel);
        return (!normalized.is_empty()).then_some(normalized);
    }

    let path = Path::new(trimmed);
    if path.is_absolute() {
        return None;
    }
    let normalized = trimmed.replace('\\', "/");
    if normalized.starts_with('/') {
        return None;
    }
    // Reject drive prefixes or traversal segments.
    if normalized.as_bytes().len() >= 2
        && normalized.as_bytes()[0].is_ascii_alphabetic()
        && normalized.as_bytes()[1] == b':'
    {
        return None;
    }
    for comp in Path::new(&normalized).components() {
        match comp {
            Component::Normal(_) | Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }

    let clean = normalize_relative_path(&normalized);
    (!clean.is_empty()).then_some(clean)
}

impl HubLockIndex {
    /// Parse `.hub/lock.json` content (stripping optional UTF-8 BOM and
    /// tracking platform path case sensitivity for `skills_dir`).
    pub fn parse(content: &str, skills_dir: &Path) -> Self {
        let case_insensitive =
            crate::core::target_registry::dir_uses_case_insensitive_fs(
                &skills_dir.to_string_lossy(),
            );
        let trimmed_bom = content.trim_start_matches('\u{feff}');
        let Ok(doc) = serde_json::from_str::<serde_json::Value>(trimmed_bom) else {
            return Self {
                case_insensitive,
                ..Self::default()
            };
        };
        let Some(installed) = doc.get("installed").and_then(|v| v.as_object()) else {
            return Self {
                case_insensitive,
                ..Self::default()
            };
        };

        let mut installed_keys = HashSet::new();
        let mut install_paths = HashSet::new();

        for (key, value) in installed {
            let trimmed = key.trim();
            if !trimmed.is_empty() {
                installed_keys.insert(trimmed.to_string());
                if let Some(leaf) = trimmed.rsplit('/').next().filter(|s| !s.is_empty()) {
                    installed_keys.insert(leaf.to_string());
                }
            }
            if let Some(install_path) = value.get("install_path").and_then(|v| v.as_str()) {
                if let Some(rel) = validated_in_tree_relative_path(install_path, skills_dir) {
                    install_paths.insert(rel);
                }
            }
        }

        Self {
            installed_keys,
            install_paths,
            case_insensitive,
        }
    }

    /// Read `<skills_dir>/.hub/lock.json` if present as a regular file.
    pub fn load(skills_dir: &Path) -> Self {
        let path = skills_dir.join(".hub").join("lock.json");
        let Some(bytes) = read_regular_file_capped(&path, MAX_METADATA_FILE_BYTES) else {
            return Self {
                case_insensitive:
                    crate::core::target_registry::dir_uses_case_insensitive_fs(
                        &skills_dir.to_string_lossy(),
                    ),
                ..Self::default()
            };
        };
        Self::parse(&String::from_utf8_lossy(&bytes), skills_dir)
    }

    fn set_contains(&self, set: &HashSet<String>, candidate: &str) -> bool {
        if set.contains(candidate) {
            return true;
        }
        if self.case_insensitive {
            let folded = crate::core::target_registry::fold_relative_path_for_fs(candidate, true);
            return set.iter().any(|entry| {
                crate::core::target_registry::fold_relative_path_for_fs(entry, true) == folded
            });
        }
        false
    }

    pub fn is_hub_installed(
        &self,
        relative_path: &str,
        frontmatter_name: Option<&str>,
        leaf_name: &str,
    ) -> bool {
        let normalized_rel = normalize_relative_path(relative_path);
        if self.set_contains(&self.install_paths, &normalized_rel) {
            return true;
        }
        if self.set_contains(&self.installed_keys, leaf_name) {
            return true;
        }
        frontmatter_name.is_some_and(|name| self.set_contains(&self.installed_keys, name))
    }
}

// ── Hermes .curator_ledger.jsonl best-effort provenance reader ──

/// Parse latest curator ledger entry per skill name from JSONL text, silently
/// skipping malformed lines.
pub fn parse_curator_ledger(content: &str) -> HashMap<String, ProvenanceHintDto> {
    let mut latest = HashMap::new();

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(obj) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };

        let skill_name = obj
            .get("skill")
            .or_else(|| obj.get("skill_name"))
            .or_else(|| obj.get("name"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let Some(skill_name) = skill_name else {
            continue;
        };

        let action = obj
            .get("action")
            .or_else(|| obj.get("event"))
            .or_else(|| obj.get("op"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("unknown")
            .to_string();

        let recorded_at = obj
            .get("ts")
            .or_else(|| obj.get("timestamp"))
            .or_else(|| obj.get("recorded_at"))
            .or_else(|| obj.get("created_at"))
            .and_then(|v| match v {
                serde_json::Value::String(s) => {
                    let trimmed = s.trim();
                    (!trimmed.is_empty()).then(|| trimmed.to_string())
                }
                serde_json::Value::Number(n) => Some(n.to_string()),
                _ => None,
            });

        let absorbed_into = obj
            .get("absorbed_into")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        latest.insert(
            skill_name.to_string(),
            ProvenanceHintDto {
                source: "curator_ledger".to_string(),
                last_action: action,
                recorded_at,
                absorbed_into,
            },
        );
    }

    latest
}

/// Best-effort bounded tail read of `<skills_dir>/.curator_ledger.jsonl`.
pub fn read_curator_ledger(skills_dir: &Path) -> HashMap<String, ProvenanceHintDto> {
    let path = skills_dir.join(".curator_ledger.jsonl");
    read_curator_ledger_with_limit(&path, MAX_LEDGER_TAIL_BYTES)
}

pub(crate) fn read_curator_ledger_with_limit(
    path: &Path,
    max_tail_bytes: u64,
) -> HashMap<String, ProvenanceHintDto> {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return HashMap::new();
    };
    if !meta.file_type().is_file() {
        return HashMap::new();
    }
    let Ok(mut file) = File::open(path) else {
        return HashMap::new();
    };

    let len = meta.len();
    let skip_first_partial_line = if len > max_tail_bytes {
        let offset = len - max_tail_bytes;
        // Inspect the byte immediately preceding `offset` so a tail window that
        // lands exactly on a newline boundary keeps its first complete record.
        if file.seek(SeekFrom::Start(offset - 1)).is_err() {
            return HashMap::new();
        }
        let mut prev_byte = [0u8; 1];
        if file.read_exact(&mut prev_byte).is_err() {
            return HashMap::new();
        }
        prev_byte[0] != b'\n'
    } else {
        false
    };

    let mut bytes = Vec::new();
    if file.take(max_tail_bytes).read_to_end(&mut bytes).is_err() {
        return HashMap::new();
    }

    let text = String::from_utf8_lossy(&bytes);
    let slice = if skip_first_partial_line {
        text.split_once('\n').map(|(_, rest)| rest).unwrap_or("")
    } else {
        text.as_ref()
    };

    parse_curator_ledger(slice)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::central_repo::Scratch;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn rfc1321_md5_test_vectors() {
        assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(md5_hex(b"a"), "0cc175b9c0f1b6a831c399e269772661");
        assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(
            md5_hex(b"message digest"),
            "f96b697d7cb7938d525a2f31aaf161d0"
        );
        assert_eq!(
            md5_hex(b"abcdefghijklmnopqrstuvwxyz"),
            "c3fcd3d76192e4007dfb496cca67e13b"
        );
        assert_eq!(
            md5_hex(b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789"),
            "d174ab98d277d9f5a5611c2c9f419d9f"
        );
        assert_eq!(
            md5_hex(
                b"12345678901234567890123456789012345678901234567890123456789012345678901234567890"
            ),
            "57edf4a22be3c955ac49da2e2107b67a"
        );
    }

    #[test]
    fn bundled_manifest_matches_both_separators_runtime_cache_and_legacy_fallback() {
        let tmp = tempdir().unwrap();
        let skill_dir = tmp.path().join("codebase-inspection");
        fs::create_dir_all(skill_dir.join("references")).unwrap();
        fs::create_dir_all(skill_dir.join("__pycache__")).unwrap();
        fs::write(skill_dir.join("SKILL.md"), "---\nname: codebase-inspection\n---\n# Body\n")
            .unwrap();
        fs::write(skill_dir.join("references").join("guide.md"), "guide text\n").unwrap();
        fs::write(skill_dir.join("__pycache__").join("helper.cpython-312.pyc"), b"\x00pyc")
            .unwrap();

        // Compute expected hashes for POSIX `/`, Windows `\` (case-folded order), and legacy unfiltered.
        let posix_filtered = hermes_dir_hash(&skill_dir, "/", false).unwrap();
        let win_filtered = hermes_dir_hash(&skill_dir, "\\", false).unwrap();
        let posix_unfiltered = hermes_dir_hash(&skill_dir, "/", true).unwrap();
        let win_unfiltered = hermes_dir_hash(&skill_dir, "\\", true).unwrap();

        assert_ne!(posix_filtered, win_filtered);
        assert_ne!(posix_filtered, posix_unfiltered);
        assert!(hermes_matches_origin_hash(&skill_dir, &posix_filtered));
        assert!(hermes_matches_origin_hash(&skill_dir, &win_filtered));
        assert!(hermes_matches_origin_hash(&skill_dir, &posix_unfiltered));
        assert!(hermes_matches_origin_hash(&skill_dir, &win_unfiltered));

        // Invalid / non-32-hex / v1 empty hash must fail closed to false.
        assert!(!hermes_matches_origin_hash(&skill_dir, ""));
        assert!(!hermes_matches_origin_hash(&skill_dir, "not-an-md5"));
        assert!(!hermes_matches_origin_hash(&skill_dir, &"g".repeat(32)));

        // A 1-byte edit to SKILL.md must flip matching to false (VendorBundledEdited).
        fs::write(skill_dir.join("SKILL.md"), "---\nname: codebase-inspection\n---\n# Body!\n")
            .unwrap();
        assert!(!hermes_matches_origin_hash(&skill_dir, &posix_filtered));
        assert!(!hermes_matches_origin_hash(&skill_dir, &win_filtered));
        assert!(!hermes_matches_origin_hash(&skill_dir, &posix_unfiltered));
        assert!(!hermes_matches_origin_hash(&skill_dir, &win_unfiltered));
    }

    #[test]
    fn bundled_manifest_parses_bom_v2_and_v1_lines() {
        let raw = "\u{feff}stock-a:d41d8cd98f00b204e9800998ecf8427e\nlegacy-v1\n  # comment\nempty-hash:\n";
        let manifest = BundledManifest::parse(raw);
        assert_eq!(
            manifest.lookup(Some("stock-a"), "stock-a"),
            Some(Some("d41d8cd98f00b204e9800998ecf8427e"))
        );
        assert_eq!(manifest.lookup(None, "legacy-v1"), Some(None));
        assert_eq!(manifest.lookup(None, "empty-hash"), Some(None));
        assert_eq!(manifest.lookup(None, "unknown"), None);
    }

    #[test]
    fn hub_lock_index_parses_installed_keys_and_rejects_escaping_paths() {
        let tmp = tempdir().unwrap();
        let skills_dir = tmp.path().join("skills");
        let raw = r#"{
            "installed": {
                "owner/repo/hub-alpha": { "install_path": "community/hub-alpha" },
                "hub-escape": { "install_path": "../../outside/evil" },
                "hub-abs": { "install_path": "/etc/passwd" }
            }
        }"#;
        let idx = HubLockIndex::parse(raw, &skills_dir);
        assert!(idx.is_hub_installed("community/hub-alpha", None, "other"));
        assert!(idx.is_hub_installed("anywhere", Some("hub-alpha"), "dir"));
        assert!(!idx.install_paths.iter().any(|p| p.contains("evil")));
        assert!(!idx.install_paths.iter().any(|p| p.contains("passwd")));
    }

    #[test]
    fn curator_ledger_keeps_latest_entry_and_ignores_malformed_lines() {
        let raw = r#"
not valid json
{"skill": "sanitized-diagnostics-extraction", "action": "create", "ts": "2026-12-14T05:31:37Z"}
{"skill": "sanitized-diagnostics-extraction", "action": "patch", "ts": "2026-12-15T10:00:00Z"}
{"skill_name": "old-skill", "action": "absorb", "timestamp": 1700000000, "absorbed_into": "new-skill"}
"#;
        let map = parse_curator_ledger(raw);
        assert_eq!(map.len(), 2);
        let first = map.get("sanitized-diagnostics-extraction").unwrap();
        assert_eq!(first.last_action, "patch");
        assert_eq!(first.recorded_at.as_deref(), Some("2026-12-15T10:00:00Z"));
        assert_eq!(first.absorbed_into, None);

        let second = map.get("old-skill").unwrap();
        assert_eq!(second.last_action, "absorb");
        assert_eq!(second.recorded_at.as_deref(), Some("1700000000"));
        assert_eq!(second.absorbed_into.as_deref(), Some("new-skill"));
    }

    #[test]
    fn parse_wsl_running_output_handles_utf16le_and_utf8() {
        let utf8 = b"openclaw\r\nfreehand\r\n";
        assert_eq!(
            parse_wsl_running_output(utf8),
            vec!["openclaw".to_string(), "freehand".to_string()]
        );

        // Windows wsl.exe default UTF-16LE with BOM
        let mut utf16 = vec![0xFFu8, 0xFE];
        for ch in "openclaw\r\nfreehand\r\n".encode_utf16() {
            utf16.extend_from_slice(&ch.to_le_bytes());
        }
        assert_eq!(
            parse_wsl_running_output(&utf16),
            vec!["openclaw".to_string(), "freehand".to_string()]
        );
    }

    #[test]
    fn discover_hermes_profiles_parses_yaml_skips_dot_dirs_and_preserves_user_prefs() {
        let scratch = Scratch::new();
        let db_path = scratch.path().join("test.db");
        let store = SkillStore::new(&db_path).unwrap();

        let hermes_root = scratch.path().join("home").join("AppData").join("Local").join("hermes");
        fs::create_dir_all(hermes_root.join("skills")).unwrap();

        // Visible profile with display_name
        let cadence = hermes_root.join("profiles").join("cadence");
        fs::create_dir_all(cadence.join("skills")).unwrap();
        fs::write(
            cadence.join("profile.yaml"),
            "display_name: Cadence\n",
        )
        .unwrap();

        // Hidden test profile with ui_meta.hermes-bots.hidden: true & .no-bundled-skills
        let pilot = hermes_root.join("profiles").join("local-worker");
        fs::create_dir_all(pilot.join("skills")).unwrap();
        fs::write(
            pilot.join("profile.yaml"),
            "display_name: Local Worker\nui_meta:\n  hermes-bots:\n    hidden: true\n",
        )
        .unwrap();
        fs::write(pilot.join(".no-bundled-skills"), "").unwrap();

        // Dot-prefixed directory (.deleted) must be skipped
        fs::create_dir_all(hermes_root.join("profiles").join(".deleted").join("skills")).unwrap();
        // Profile without skills/ must be skipped
        fs::create_dir_all(hermes_root.join("profiles").join("empty-profile")).unwrap();
        // Escaping symlink outside profiles/ must be skipped
        let outside_profile = scratch.path().join("outside-profile");
        fs::create_dir_all(outside_profile.join("skills")).unwrap();
        let escaping_link = hermes_root.join("profiles").join("escaping");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside_profile, &escaping_link).unwrap();
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_dir(&outside_profile, &escaping_link).is_err() {
                junction::create(&outside_profile, &escaping_link).unwrap();
            }
        }

        let discovered = discover_and_register_hermes_profiles(&store).unwrap();
        assert_eq!(discovered.len(), 2);

        let cadence_row = store
            .get_deployment_target("instance:hermes:profile:cadence")
            .unwrap()
            .expect("cadence registered");
        assert_eq!(cadence_row.kind, TargetKind::AgentInstance);
        assert_eq!(cadence_row.agent_key, "hermes");
        assert_eq!(cadence_row.instance_key.as_deref(), Some("profile:cadence"));
        assert_eq!(cadence_row.display_name, "Hermes (Cadence)");
        assert_eq!(cadence_row.sync_mode_override.as_deref(), Some("copy"));
        assert!(cadence_row.recursive_scan);
        assert!(!cadence_row.hidden);
        assert!(!cadence_row.auto_link_identical);
        assert!(cadence_row.enabled);

        let pilot_row = store
            .get_deployment_target("instance:hermes:profile:local-worker")
            .unwrap()
            .expect("local-worker registered");
        assert!(pilot_row.hidden);
        assert_eq!(pilot_row.display_name, "Hermes (Local Worker)");

        // User toggles auto_link_identical = true and disables cadence; rescan MUST preserve them!
        store
            .set_target_auto_link_identical(&cadence_row.id, true)
            .unwrap();
        let mut modified = store.get_deployment_target(&cadence_row.id).unwrap().unwrap();
        modified.enabled = false;
        modified.hidden = true;
        store.upsert_deployment_target(&modified).unwrap();

        let rediscovered = discover_and_register_hermes_profiles(&store).unwrap();
        assert_eq!(rediscovered.len(), 2);
        let cadence_after = store
            .get_deployment_target(&cadence_row.id)
            .unwrap()
            .unwrap();
        assert!(cadence_after.auto_link_identical, "auto_link_identical must survive rescan");
        assert!(!cadence_after.enabled, "enabled toggle must survive rescan");
        assert!(cadence_after.hidden, "hidden toggle must survive rescan");
    }

    #[test]
    fn register_wsl_target_forces_copy_and_respects_stopped_distro_guard() {
        let scratch = Scratch::new();
        let db_path = scratch.path().join("wsl.db");
        let store = SkillStore::new(&db_path).unwrap();

        set_test_running_wsl_distros(Some(vec!["openclaw".to_string()]));

        let wsl_stopped = r"\\wsl.localhost\hermes-scratch\home\user\.hermes\skills";
        let target = register_agent_instance_target(
            &store,
            "hermes",
            "wsl:hermes-scratch",
            "Hermes (WSL hermes-scratch)",
            wsl_stopped,
            true,
            Some("symlink".to_string()),
        )
        .unwrap();

        assert_eq!(target.id, "instance:hermes:wsl:hermes-scratch");
        assert_eq!(
            target.sync_mode_override.as_deref(),
            Some("copy"),
            "WSL UNC targets must force copy mode"
        );
        assert_eq!(
            check_target_root_accessibility(&target.skills_dir),
            TargetRootAccessibility::WslDistroStopped("hermes-scratch".to_string())
        );

        set_test_running_wsl_distros(None);
    }

    #[test]
    fn hub_lock_index_strips_utf8_bom_and_respects_platform_case() {
        let win_skills_dir = Path::new(r"C:\Users\alice\.hermes\skills");
        let bom_raw = "\u{feff}{\"installed\":{\"owner/repo/Hub-Alpha\":{\"install_path\":\"Community/Hub-Alpha\"}}}";
        let win_idx = HubLockIndex::parse(bom_raw, win_skills_dir);
        assert!(
            win_idx.is_hub_installed("community/hub-alpha", None, "other"),
            "Windows skills_dir must match BOM-prefixed Hub install_path case-insensitively"
        );
        assert!(
            win_idx.is_hub_installed("anywhere", Some("hub-alpha"), "dir"),
            "Windows skills_dir must match Hub key case-insensitively"
        );

        let posix_skills_dir = Path::new("/home/alice/.hermes/skills");
        {
            let _cs_guard =
                crate::core::target_registry::set_test_case_insensitive_override(|_| Some(false));
            let posix_cs_idx = HubLockIndex::parse(bom_raw, posix_skills_dir);
            assert!(posix_cs_idx.is_hub_installed("Community/Hub-Alpha", None, "other"));
            assert!(
                !posix_cs_idx.is_hub_installed("community/hub-alpha", None, "other"),
                "case-sensitive POSIX skills_dir must keep case-sensitive matching"
            );
        }
        {
            let _ci_guard =
                crate::core::target_registry::set_test_case_insensitive_override(|_| Some(true));
            let posix_ci_idx = HubLockIndex::parse(bom_raw, posix_skills_dir);
            assert!(
                posix_ci_idx.is_hub_installed("community/hub-alpha", None, "other"),
                "case-insensitive POSIX skills_dir (e.g. macOS APFS) must match case-insensitively"
            );
            assert!(
                posix_ci_idx.is_hub_installed("anywhere", Some("hub-alpha"), "dir"),
                "case-insensitive POSIX skills_dir must match Hub key case-insensitively"
            );
        }
    }

    #[test]
    fn curator_ledger_recognizes_created_at_and_exact_tail_line_boundary() {
        let tmp = tempdir().unwrap();
        let ledger = tmp.path().join(".curator_ledger.jsonl");

        // Line 1 ends with `\n`, Line 2 starts right at the tail-window offset!
        let line1 = "{\"skill\":\"older\",\"action\":\"create\",\"created_at\":\"2026-12-01T00:00:00Z\"}\n";
        let line2 = "{\"skill\":\"exact-boundary\",\"action\":\"create\",\"created_at\":\"2026-12-16T12:34:56Z\"}\n";
        let line3 = "{\"skill\":\"latest\",\"action\":\"patch\",\"ts\":\"2026-12-17T01:02:03Z\"}\n";
        fs::write(&ledger, format!("{line1}{line2}{line3}")).unwrap();

        // Exact boundary: tail window size equals `line2.len() + line3.len()`.
        // Preceding byte (`offset - 1`) IS `b'\n'`, so `exact-boundary` MUST be kept!
        let exact_tail = (line2.len() + line3.len()) as u64;
        let map_exact = read_curator_ledger_with_limit(&ledger, exact_tail);
        assert!(map_exact.get("older").is_none());
        let boundary = map_exact
            .get("exact-boundary")
            .expect("complete first line at exact newline boundary must not be dropped");
        assert_eq!(boundary.last_action, "create");
        assert_eq!(
            boundary.recorded_at.as_deref(),
            Some("2026-12-16T12:34:56Z"),
            "created_at timestamp must be parsed"
        );
        assert!(map_exact.contains_key("latest"));

        // Non-boundary: 5 bytes shorter cuts inside `line2`, so partial `line2` is skipped
        // while `line3` is still parsed cleanly.
        let mid_line_tail = exact_tail - 5;
        let map_mid = read_curator_ledger_with_limit(&ledger, mid_line_tail);
        assert!(!map_mid.contains_key("exact-boundary"));
        assert!(map_mid.contains_key("latest"));
    }
}
