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
use std::time::Duration;

use crate::core::central_repo;
#[cfg(any(windows, test))]
use crate::core::process;
use crate::core::skill_identity::{self, NonWakingPathStatus};
use crate::core::skill_store::SkillStore;
use crate::core::sync_engine::EntryKind;
use crate::core::target_registry::{
    agent_instance_target_id, effective_home_dir, global_target_id, is_wsl_unc_path,
    normalize_relative_path, strip_lexical_prefix, wsl_distro_from_unc_path,
    DeploymentTargetRecord, TargetKind,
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
    WslProbeTimedOut { distro: String, timeout: Duration },
    WslProbeUnavailable { distro: String, detail: String },
    Inaccessible,
}

impl TargetRootAccessibility {
    /// True when access was refused by the non-waking WSL guard (either the
    /// distro is confirmed stopped or the status probe timed out / failed).
    pub fn is_wsl_blocked(&self) -> bool {
        matches!(
            self,
            Self::WslDistroStopped(_)
                | Self::WslProbeTimedOut { .. }
                | Self::WslProbeUnavailable { .. }
        )
    }

    fn from_wsl_block(block: WslPathAccessBlock) -> Self {
        match block {
            WslPathAccessBlock::DistroStopped(distro) => Self::WslDistroStopped(distro),
            WslPathAccessBlock::ProbeTimedOut { distro, timeout } => {
                Self::WslProbeTimedOut { distro, timeout }
            }
            WslPathAccessBlock::ProbeUnavailable { distro, detail } => {
                Self::WslProbeUnavailable { distro, detail }
            }
        }
    }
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

/// Wall-clock deadline for `wsl.exe -l --running -q`. Prevents a sluggish
/// WslService / HNS call from stalling CLI commands or desktop refreshes for
/// minutes (`sm-a9x`).
pub const WSL_RUNNING_PROBE_TIMEOUT: Duration = Duration::from_millis(2_500);

/// Outcome of querying currently running WSL distributions via `wsl.exe`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WslRunningProbeResult {
    /// `wsl.exe -l --running -q` succeeded within the timeout budget with
    /// complete, valid output and returned the exact list of currently running
    /// distributions (possibly empty).
    Confirmed(Vec<String>),
    /// `wsl.exe` exceeded the wall-clock timeout and was terminated.
    TimedOut(Duration),
    /// `wsl.exe` could not be started, exited non-zero, produced truncated /
    /// incomplete / malformed output, or failed to wait.
    Unavailable(String),
}

/// Fail-closed reason why a WSL UNC path must not be touched right now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WslPathAccessBlock {
    DistroStopped(String),
    ProbeTimedOut { distro: String, timeout: Duration },
    ProbeUnavailable { distro: String, detail: String },
}

impl WslPathAccessBlock {
    pub fn distro(&self) -> &str {
        match self {
            Self::DistroStopped(distro)
            | Self::ProbeTimedOut { distro, .. }
            | Self::ProbeUnavailable { distro, .. } => distro,
        }
    }

    pub fn short_reason(&self) -> String {
        match self {
            Self::DistroStopped(distro) => format!("wsl_distro_stopped:{distro}"),
            Self::ProbeTimedOut { distro, .. } => format!("wsl_probe_timed_out:{distro}"),
            Self::ProbeUnavailable { distro, .. } => format!("wsl_probe_unavailable:{distro}"),
        }
    }
}

/// Shared lazy probe cache scoped to a single logical command or refresh pass
/// (`CODEX-SMA9X-3`).
///
/// The first WSL check in a pass executes at most one bounded probe (coalescing
/// parallel worker threads under a leaf mutex) and reuses that outcome for the
/// entire pass regardless of wall-clock duration. When the pass ends, the
/// result is dropped so a later distinct operation never reuses a prior
/// operation's positive `Confirmed` result after a distro stops.
#[derive(Clone)]
pub struct WslProbePass {
    slot: std::sync::Arc<std::sync::Mutex<Option<WslRunningProbeResult>>>,
    runner: Option<std::sync::Arc<dyn Fn() -> WslRunningProbeResult + Send + Sync>>,
    #[cfg(test)]
    fallback_override: Option<WslRunningProbeResult>,
}

impl WslProbePass {
    fn new_for_current_thread() -> Self {
        Self {
            slot: std::sync::Arc::new(std::sync::Mutex::new(None)),
            runner: WSL_PROBE_RUNNER_OVERRIDE.with(|slot| slot.borrow().clone()),
            #[cfg(test)]
            fallback_override: TEST_RUNNING_WSL_PROBE.with(|slot| slot.borrow().clone()),
        }
    }

    fn resolve(&self) -> WslRunningProbeResult {
        let mut guard = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cached) = guard.as_ref() {
            return cached.clone();
        }
        let result = self.run_uncached();
        *guard = Some(result.clone());
        result
    }

    fn run_uncached(&self) -> WslRunningProbeResult {
        if let Some(ref runner) = self.runner {
            return runner();
        }
        #[cfg(test)]
        {
            if let Some(ref result) = self.fallback_override {
                return result.clone();
            }
            if let Some(result) = TEST_RUNNING_WSL_PROBE.with(|slot| slot.borrow().clone()) {
                return result;
            }
            return WslRunningProbeResult::Confirmed(Vec::new());
        }

        #[cfg(not(test))]
        run_production_wsl_running_probe()
    }
}

thread_local! {
    static ACTIVE_WSL_PROBE_PASS: std::cell::RefCell<Option<WslProbePass>> =
        const { std::cell::RefCell::new(None) };
    static WSL_PROBE_RUNNER_OVERRIDE: std::cell::RefCell<
        Option<std::sync::Arc<dyn Fn() -> WslRunningProbeResult + Send + Sync>>,
    > = const { std::cell::RefCell::new(None) };
}

struct ActiveWslProbePassGuard {
    previous: Option<WslProbePass>,
}

impl Drop for ActiveWslProbePassGuard {
    fn drop(&mut self) {
        let prev = self.previous.take();
        ACTIVE_WSL_PROBE_PASS.with(|slot| {
            *slot.borrow_mut() = prev;
        });
    }
}

/// Run `f` inside a pass-scoped WSL probe memoization boundary.
///
/// Nested calls reuse the enclosing pass so a compound operation (such as
/// `health_report`, `skills status`, `packs remove-dormant`, `effective-load`,
/// or `skills update`) spawns `wsl.exe` at most once across all nested checks,
/// while separate top-level operations always start fresh (`CODEX-SMA9X-3`).
pub fn with_wsl_probe_pass<T>(f: impl FnOnce() -> T) -> T {
    let already_active = ACTIVE_WSL_PROBE_PASS.with(|slot| slot.borrow().is_some());
    if already_active {
        return f();
    }
    let pass = WslProbePass::new_for_current_thread();
    with_shared_wsl_probe_pass(pass, f)
}

/// Capture the current thread's active [`WslProbePass`], if any, so scoped
/// worker threads inside the same command can share its coalesced probe slot.
pub fn current_wsl_probe_pass() -> Option<WslProbePass> {
    ACTIVE_WSL_PROBE_PASS.with(|slot| slot.borrow().clone())
}

/// Bind `pass` onto the current thread for the duration of `f`, restoring any
/// previous pass on exit or panic.
pub fn with_shared_wsl_probe_pass<T>(pass: WslProbePass, f: impl FnOnce() -> T) -> T {
    let previous = ACTIVE_WSL_PROBE_PASS.with(|slot| slot.borrow_mut().replace(pass));
    let _guard = ActiveWslProbePassGuard { previous };
    f()
}

/// RAII guard restoring the current thread's injectable WSL probe runner on drop.
#[doc(hidden)]
pub struct WslProbeRunnerOverrideGuard {
    previous: Option<std::sync::Arc<dyn Fn() -> WslRunningProbeResult + Send + Sync>>,
}

impl Drop for WslProbeRunnerOverrideGuard {
    fn drop(&mut self) {
        let prev = self.previous.take();
        WSL_PROBE_RUNNER_OVERRIDE.with(|slot| {
            *slot.borrow_mut() = prev;
        });
    }
}

/// Install a thread-local injectable probe runner exercised through the real
/// [`WslProbePass`] memoization and pass-boundary lifecycle (`CODEX-SMA9X-3`).
/// Exposed hidden for binary integration tests (such as `skills-manager-cli`).
#[doc(hidden)]
pub fn scoped_wsl_probe_runner_override(
    runner: std::sync::Arc<dyn Fn() -> WslRunningProbeResult + Send + Sync>,
) -> WslProbeRunnerOverrideGuard {
    let previous = WSL_PROBE_RUNNER_OVERRIDE.with(|slot| slot.borrow_mut().replace(runner));
    WslProbeRunnerOverrideGuard { previous }
}

#[cfg(test)]
thread_local! {
    static TEST_RUNNING_WSL_PROBE: std::cell::RefCell<Option<WslRunningProbeResult>> =
        const { std::cell::RefCell::new(None) };
}

/// RAII guard restoring the current thread's WSL probe override on drop
/// (`AGY-SMA9X-1`, `CODEX-SMA9X-7`).
#[cfg(test)]
pub(crate) struct TestWslProbeGuard {
    previous: Option<WslRunningProbeResult>,
}

#[cfg(test)]
impl Drop for TestWslProbeGuard {
    fn drop(&mut self) {
        let prev = self.previous.take();
        TEST_RUNNING_WSL_PROBE.with(|slot| {
            *slot.borrow_mut() = prev;
        });
    }
}

/// Install a thread-local WSL probe override and restore the previous value on
/// drop. Safe under parallel multi-threaded `cargo test` (`P4`).
#[cfg(test)]
pub(crate) fn scoped_test_running_wsl_probe(
    result: Option<WslRunningProbeResult>,
) -> TestWslProbeGuard {
    let previous = TEST_RUNNING_WSL_PROBE.with(|slot| {
        let mut cell = slot.borrow_mut();
        std::mem::replace(&mut *cell, result)
    });
    TestWslProbeGuard { previous }
}

/// Install a thread-local injectable probe runner for `app_lib` unit tests.
#[cfg(test)]
pub(crate) fn scoped_test_wsl_probe_runner(
    runner: std::sync::Arc<dyn Fn() -> WslRunningProbeResult + Send + Sync>,
) -> WslProbeRunnerOverrideGuard {
    scoped_wsl_probe_runner_override(runner)
}

/// Thread-local test hook overriding the list of running WSL distributions so
/// unit tests never spawn `wsl.exe`, never touch real WSL shares, and never
/// race across parallel `cargo test` threads (`AGY-SMA9X-1`, `CODEX-SMA9X-7`).
#[cfg(test)]
pub(crate) fn set_test_running_wsl_distros(distros: Option<Vec<String>>) {
    set_test_running_wsl_probe_result(distros.map(WslRunningProbeResult::Confirmed));
}

/// Thread-local test hook overriding the full tri-state WSL probe outcome.
#[cfg(test)]
pub(crate) fn set_test_running_wsl_probe_result(result: Option<WslRunningProbeResult>) {
    TEST_RUNNING_WSL_PROBE.with(|slot| {
        *slot.borrow_mut() = result;
    });
}

fn is_likely_bomless_utf16le(raw: &[u8]) -> bool {
    if raw.len() < 2 || raw.len() % 2 != 0 || raw.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return false;
    }
    let pairs = raw.len() / 2;
    let mut odd_zeros = 0usize;
    let mut has_nonzero_even = false;
    for pair in raw.chunks_exact(2) {
        if pair[0] != 0 {
            has_nonzero_even = true;
        }
        if pair[1] == 0 {
            odd_zeros += 1;
        }
    }
    has_nonzero_even && odd_zeros * 2 >= pairs
}

/// Lossily decode UTF-16LE or UTF-8 `wsl.exe` diagnostic text (such as stderr),
/// stripping BOMs and NUL bytes so error messages never leak `\0` (`AGY-SMA9X-3`).
#[cfg(any(windows, test))]
pub(crate) fn decode_wsl_text_lossy(raw: &[u8]) -> String {
    let decoded = if raw.starts_with(&[0xFF, 0xFE]) || is_likely_bomless_utf16le(raw) {
        let start = if raw.starts_with(&[0xFF, 0xFE]) { 2 } else { 0 };
        let units: Vec<u16> = raw[start..]
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        String::from_utf16_lossy(&units)
    } else {
        let start = if raw.starts_with(&[0xEF, 0xBB, 0xBF]) {
            3
        } else {
            0
        };
        String::from_utf8_lossy(&raw[start..]).into_owned()
    };

    decoded
        .trim_start_matches('\u{feff}')
        .replace('\0', "")
        .trim()
        .to_string()
}

/// Strictly decode `wsl.exe -l --running -q` stdout (handles Windows UTF-16LE
/// with/without BOM and UTF-8 with/without BOM). Rejects odd-length UTF-16LE,
/// invalid UTF-8/UTF-16 sequences, and unexpected interior NULs (`AGY-SMA9X-4`,
/// `CODEX-SMA9X-5`).
pub(crate) fn parse_wsl_running_output_strict(raw: &[u8]) -> std::result::Result<Vec<String>, String> {
    if raw.is_empty() {
        return Ok(Vec::new());
    }

    let decoded = if raw.starts_with(&[0xFF, 0xFE]) {
        let body = &raw[2..];
        if body.len() % 2 != 0 {
            return Err("truncated or odd-length UTF-16LE WSL output".to_string());
        }
        let units: Vec<u16> = body
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        String::from_utf16(&units).map_err(|_| "invalid UTF-16LE sequence in WSL output".to_string())?
    } else if raw.starts_with(&[0xEF, 0xBB, 0xBF]) {
        std::str::from_utf8(&raw[3..])
            .map_err(|_| "invalid UTF-8 sequence in WSL output".to_string())?
            .to_string()
    } else if is_likely_bomless_utf16le(raw) {
        let units: Vec<u16> = raw
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        String::from_utf16(&units).map_err(|_| "invalid UTF-16LE sequence in WSL output".to_string())?
    } else {
        std::str::from_utf8(raw)
            .map_err(|_| "invalid UTF-8 sequence in WSL output".to_string())?
            .to_string()
    };

    let mut out = Vec::new();
    for raw_line in decoded.trim_start_matches('\u{feff}').lines() {
        let trimmed = raw_line.trim_matches(|c: char| c.is_whitespace() || c == '\0');
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.contains('\0') {
            return Err("unexpected interior NUL byte in WSL distro line".to_string());
        }
        out.push(trimmed.to_string());
    }
    Ok(out)
}

/// Decode `wsl.exe -l --running -q` output (handles both Windows default
/// UTF-16LE with/without BOM and UTF-8 when `WSL_UTF8=1`).
pub fn parse_wsl_running_output(raw: &[u8]) -> Vec<String> {
    parse_wsl_running_output_strict(raw).unwrap_or_default()
}

/// Validate a [`process::BoundedOutput`] from `wsl.exe -l --running -q`,
/// failing closed with [`WslRunningProbeResult::Unavailable`] on truncation,
/// reader I/O errors, drain timeout, non-zero exit, or malformed output
/// (`CODEX-SMA9X-5`, `AGY-SMA9X-2`, `AGY-SMA9X-3`).
#[cfg(any(windows, test))]
pub(crate) fn interpret_wsl_running_probe_output(
    out: process::BoundedOutput,
) -> WslRunningProbeResult {
    if !out.status.success() {
        let stderr = decode_wsl_text_lossy(&out.stderr);
        let detail = if stderr.is_empty() {
            format!("wsl.exe exited with status {}", out.status)
        } else {
            format!("wsl.exe exited with status {}: {stderr}", out.status)
        };
        log::warn!("WSL running-distro probe failed: {detail}");
        return WslRunningProbeResult::Unavailable(detail);
    }

    if out.drain_timed_out {
        let detail = "wsl.exe exited but stdout did not close before deadline".to_string();
        log::warn!("WSL running-distro probe incomplete: {detail}");
        return WslRunningProbeResult::Unavailable(detail);
    }
    if let Some(io_err) = out.stdout_io_error {
        let detail = format!("failed reading wsl.exe stdout: {io_err}");
        log::warn!("WSL running-distro probe incomplete: {detail}");
        return WslRunningProbeResult::Unavailable(detail);
    }
    if out.stdout_truncated {
        let detail = "wsl.exe stdout exceeded capture limit; refusing partial distro list".to_string();
        log::warn!("WSL running-distro probe truncated: {detail}");
        return WslRunningProbeResult::Unavailable(detail);
    }

    match parse_wsl_running_output_strict(&out.stdout) {
        Ok(distros) => WslRunningProbeResult::Confirmed(distros),
        Err(detail) => {
            log::warn!("WSL running-distro probe output malformed: {detail}");
            WslRunningProbeResult::Unavailable(detail)
        }
    }
}

/// Execute a prepared `wsl.exe` (or test stub) command under `timeout`,
/// killing and reaping the child process tree if the deadline expires.
#[cfg(any(windows, test))]
pub(crate) fn run_wsl_running_probe_command(
    cmd: std::process::Command,
    timeout: Duration,
) -> WslRunningProbeResult {
    run_wsl_running_probe_command_with_cap(cmd, timeout, process::BOUNDED_STDOUT_CAP)
}

#[cfg(any(windows, test))]
pub(crate) fn run_wsl_running_probe_command_with_cap(
    cmd: std::process::Command,
    timeout: Duration,
    stdout_cap: usize,
) -> WslRunningProbeResult {
    match process::run_output_bounded_with_cap(cmd, timeout, stdout_cap) {
        Ok(out) => interpret_wsl_running_probe_output(out),
        Err(process::ProcessError::TimedOut(elapsed)) => {
            log::warn!(
                "WSL running-distro probe timed out after {}ms; failing closed",
                elapsed.as_millis()
            );
            WslRunningProbeResult::TimedOut(elapsed)
        }
        Err(err) => {
            log::warn!("WSL running-distro probe unavailable: {err}");
            WslRunningProbeResult::Unavailable(err.to_string())
        }
    }
}

#[cfg(not(test))]
fn run_production_wsl_running_probe() -> WslRunningProbeResult {
    #[cfg(windows)]
    {
        let mut cmd = process::hidden_command("wsl.exe");
        cmd.env("WSL_UTF8", "1").args(["-l", "--running", "-q"]);
        run_wsl_running_probe_command(cmd, WSL_RUNNING_PROBE_TIMEOUT)
    }

    #[cfg(not(windows))]
    {
        WslRunningProbeResult::Confirmed(Vec::new())
    }
}

/// Query currently running WSL distributions with a strict bounded timeout.
///
/// Inside [`with_wsl_probe_pass`], reuses the pass's single lazy probe result
/// for the entire command/refresh. Outside a pass, performs a fresh single
/// probe without leaking cached positive state across distinct operations.
pub fn probe_running_wsl_distros() -> WslRunningProbeResult {
    if let Some(pass) = current_wsl_probe_pass() {
        return pass.resolve();
    }

    if let Some(runner) = WSL_PROBE_RUNNER_OVERRIDE.with(|slot| slot.borrow().clone()) {
        return runner();
    }

    #[cfg(test)]
    {
        return TEST_RUNNING_WSL_PROBE
            .with(|slot| slot.borrow().clone())
            .unwrap_or_else(|| WslRunningProbeResult::Confirmed(Vec::new()));
    }

    #[cfg(not(test))]
    run_production_wsl_running_probe()
}

/// List currently running WSL distributions without starting any stopped distro.
/// Fails closed (returns an empty list) if the probe times out or is unavailable.
pub fn running_wsl_distros() -> Vec<String> {
    match probe_running_wsl_distros() {
        WslRunningProbeResult::Confirmed(distros) => distros,
        WslRunningProbeResult::TimedOut(_) | WslRunningProbeResult::Unavailable(_) => Vec::new(),
    }
}

/// True when `distro` is affirmatively confirmed running in WSL (case-insensitive).
/// Returns `false` (fail-closed) if the probe timed out or is unavailable.
pub fn is_wsl_distro_running(distro: &str) -> bool {
    match probe_running_wsl_distros() {
        WslRunningProbeResult::Confirmed(distros) => distros
            .iter()
            .any(|running| running.eq_ignore_ascii_case(distro)),
        WslRunningProbeResult::TimedOut(_) | WslRunningProbeResult::Unavailable(_) => false,
    }
}

/// Lexical non-waking check: returns `Some(block)` when `path` is a WSL UNC
/// path that cannot be safely touched right now (either its distribution is
/// stopped, or the bounded `wsl.exe` probe timed out / was unavailable).
/// Performs zero filesystem syscalls against `path` and never spawns `wsl.exe`
/// for non-WSL paths.
pub fn check_wsl_path_block(path: &str) -> Option<WslPathAccessBlock> {
    let distro = wsl_distro_from_unc_path(path)?;
    match probe_running_wsl_distros() {
        WslRunningProbeResult::Confirmed(running) => {
            if running
                .iter()
                .any(|item| item.eq_ignore_ascii_case(&distro))
            {
                None
            } else {
                Some(WslPathAccessBlock::DistroStopped(distro))
            }
        }
        WslRunningProbeResult::TimedOut(timeout) => {
            Some(WslPathAccessBlock::ProbeTimedOut { distro, timeout })
        }
        WslRunningProbeResult::Unavailable(detail) => {
            Some(WslPathAccessBlock::ProbeUnavailable { distro, detail })
        }
    }
}

/// Lexical non-waking check: returns `Some(distro)` when `path` is a WSL UNC
/// path whose distribution is NOT affirmatively confirmed running (stopped,
/// timed-out probe, or unavailable probe). Performs zero filesystem syscalls
/// against `path`.
pub fn is_stopped_wsl_path(path: &str) -> Option<String> {
    check_wsl_path_block(path).map(|block| block.distro().to_string())
}

/// Lexical non-waking guard: fails before any filesystem syscall when `path`
/// targets a stopped WSL distribution or when the WSL status probe timed out
/// or failed.
pub fn ensure_wsl_path_running(path: &str) -> Result<()> {
    match check_wsl_path_block(path) {
        None => Ok(()),
        Some(WslPathAccessBlock::DistroStopped(distro)) => bail!(
            "WSL distribution {distro:?} is currently stopped; refusing to touch {} so the distro is not woken",
            path
        ),
        Some(WslPathAccessBlock::ProbeTimedOut { distro, timeout }) => bail!(
            "WSL status probe timed out after {}ms while checking distribution {distro:?}; refusing to touch {} so a stopped distro is not woken",
            timeout.as_millis(),
            path
        ),
        Some(WslPathAccessBlock::ProbeUnavailable { distro, detail }) => bail!(
            "WSL status probe unavailable ({detail}) while checking distribution {distro:?}; refusing to touch {} so a stopped distro is not woken",
            path
        ),
    }
}

/// Check whether `skills_dir` can be read right now without waking a dormant WSL
/// distribution. Always validates component-by-component via the non-waking
/// resolver before issuing any directory read, and preserves the tri-state WSL
/// block reason (`CODEX-SMA9X-6`).
pub fn check_target_root_accessibility(skills_dir: &str) -> TargetRootAccessibility {
    with_wsl_probe_pass(|| {
        if let Some(block) = check_wsl_path_block(skills_dir) {
            return TargetRootAccessibility::from_wsl_block(block);
        }
        match skill_identity::resolve_path_non_waking(Path::new(skills_dir), true, false) {
            NonWakingPathStatus::Resolved {
                resolved_path,
                is_dir: true,
                ..
            } => {
                if std::fs::read_dir(&resolved_path).is_ok() {
                    TargetRootAccessibility::Accessible
                } else {
                    TargetRootAccessibility::Inaccessible
                }
            }
            NonWakingPathStatus::UnavailableOffline { .. } => {
                if let Some(block) = check_wsl_path_block(skills_dir) {
                    TargetRootAccessibility::from_wsl_block(block)
                } else {
                    TargetRootAccessibility::Inaccessible
                }
            }
            _ => TargetRootAccessibility::Inaccessible,
        }
    })
}

// ── Hermes home root & named profile auto-discovery ──

fn safe_home_dir() -> Option<PathBuf> {
    effective_home_dir().or_else(|| {
        central_repo::home_base_dir()
            .parent()
            .map(Path::to_path_buf)
    })
}

fn dir_exists_non_waking(path: &Path) -> bool {
    matches!(
        skill_identity::resolve_path_non_waking(path, true, false),
        NonWakingPathStatus::Resolved { is_dir: true, .. }
    )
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
    if dir_exists_non_waking(&windows_local) {
        return Some(windows_local);
    }

    #[cfg(all(windows, not(test)))]
    if let Some(local_data) = dirs::data_local_dir() {
        let candidate = local_data.join("hermes").join("skills");
        if dir_exists_non_waking(&candidate) {
            return Some(candidate);
        }
    }

    let dot_hermes = home.join(".hermes").join("skills");
    if dir_exists_non_waking(&dot_hermes) {
        return Some(dot_hermes);
    }

    None
}

/// Derive the Hermes home root (`<skills_dir>/..`). Returns `None` for WSL UNC
/// roots whose distribution is stopped, offline roots, or paths whose ancestors
/// Resolve the effective Hermes home root (parent of `skills_dir`) without
/// waking stopped WSL distros (`CODEX-W8-W2-7`).
pub fn resolve_hermes_home_root(store: &SkillStore) -> Option<PathBuf> {
    resolve_hermes_home_root_with_policy(store, false)
}

/// Policy-aware Hermes home root resolution (`local_only = true` rejects any
/// WSL path lexically before any OS filesystem call, `CODEX-W8-W2-7`).
pub fn resolve_hermes_home_root_with_policy(
    store: &SkillStore,
    local_only: bool,
) -> Option<PathBuf> {
    let skills_dir = resolve_hermes_skills_dir(store)?;
    let raw = skills_dir.to_string_lossy();
    if local_only && skill_identity::is_any_wsl_path_lexical(&raw).is_some() {
        return None;
    }
    if skill_identity::is_offline_or_stopped_wsl_path(&raw).is_some() {
        return None;
    }
    let home_root = skills_dir.parent().map(Path::to_path_buf)?;
    if !matches!(
        skill_identity::resolve_path_non_waking_with_policy(&home_root, true, false, local_only),
        NonWakingPathStatus::Resolved { is_dir: true, .. }
    ) {
        return None;
    }
    Some(home_root)
}

#[cfg(target_os = "linux")]
fn open_regular_file_non_blocking(path: &Path) -> std::io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    // O_NONBLOCK on Linux (x86_64 & aarch64) prevents blocking if `path`
    // swaps to a FIFO/named pipe between stat and open.
    const O_NONBLOCK_LINUX: i32 = 0o4000;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(O_NONBLOCK_LINUX)
        .open(path)
}

#[cfg(target_os = "macos")]
fn open_regular_file_non_blocking(path: &Path) -> std::io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    // O_NONBLOCK on macOS (Darwin).
    const O_NONBLOCK_MACOS: i32 = 0x0004;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(O_NONBLOCK_MACOS)
        .open(path)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn open_regular_file_non_blocking(path: &Path) -> std::io::Result<File> {
    File::open(path)
}

fn open_and_read_regular_file_capped(path: &Path, max_bytes: u64) -> Result<Vec<u8>> {
    let meta = std::fs::symlink_metadata(path)
        .with_context(|| format!("failed to inspect {}", path.display()))?;
    if !meta.file_type().is_file() {
        bail!("{} is not a regular file", path.display());
    }
    let file = open_regular_file_non_blocking(path)
        .with_context(|| format!("failed to open {}", path.display()))?;
    let open_meta = file
        .metadata()
        .with_context(|| format!("failed to stat open handle for {}", path.display()))?;
    if !open_meta.file_type().is_file() {
        bail!("{} is not a regular file", path.display());
    }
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
    Ok(buf)
}

/// Read a metadata file located at `rel_segments` beneath `skills_dir` (for
/// example `[".bundled_manifest"]` or `[".hub", "lock.json"]`) using the
/// component-by-component non-waking resolver (`CODEX-W8-W2-7`).
///
/// Returns `Ok(None)` only when `skills_dir` or an intermediate directory/leaf
/// is genuinely absent. Fails closed (`Err`) on offline/stopped WSL roots,
/// >16-hop symlink chains or loops, broken intermediate links, non-regular
/// leaves (symlinks, junctions, directories, FIFOs), I/O errors, or oversized
/// files — performing zero OS syscalls against any offline root.
pub(crate) fn read_target_metadata_file_non_waking(
    skills_dir: &Path,
    rel_segments: &[&str],
    max_bytes: u64,
) -> Result<Option<Vec<u8>>> {
    if rel_segments.is_empty() {
        bail!("empty metadata relative path");
    }

    let mut cur = match skill_identity::resolve_path_non_waking(skills_dir, true, true) {
        NonWakingPathStatus::Resolved {
            resolved_path,
            is_dir: true,
            ..
        } => resolved_path,
        NonWakingPathStatus::MissingTail { .. } => return Ok(None),
        NonWakingPathStatus::UnavailableOffline { reason } => {
            bail!("target root '{}' is offline: {reason}", skills_dir.display());
        }
        NonWakingPathStatus::HopLimitOrLoop { .. } => {
            bail!(
                "target root '{}' exceeds symlink traversal limit or contains a loop",
                skills_dir.display()
            );
        }
        NonWakingPathStatus::Broken { .. } => {
            bail!(
                "target root '{}' traverses a broken link or non-directory ancestor",
                skills_dir.display()
            );
        }
        NonWakingPathStatus::Resolved { is_dir: false, .. } => {
            bail!("target root '{}' is not a directory", skills_dir.display());
        }
        NonWakingPathStatus::IoError(msg) => {
            bail!("failed to inspect target root '{}': {msg}", skills_dir.display());
        }
    };

    for seg in &rel_segments[..rel_segments.len() - 1] {
        cur = cur.join(seg);
        match skill_identity::resolve_path_non_waking(&cur, false, true) {
            NonWakingPathStatus::MissingTail { .. } => return Ok(None),
            NonWakingPathStatus::UnavailableOffline { reason } => {
                bail!("metadata directory '{}' is offline: {reason}", cur.display());
            }
            NonWakingPathStatus::HopLimitOrLoop { .. } => {
                bail!(
                    "metadata directory '{}' exceeds symlink traversal limit or contains a loop",
                    cur.display()
                );
            }
            NonWakingPathStatus::Broken { .. } => {
                bail!(
                    "metadata directory '{}' traverses a broken link or non-directory ancestor",
                    cur.display()
                );
            }
            NonWakingPathStatus::IoError(msg) => {
                bail!("failed to inspect metadata directory '{}': {msg}", cur.display());
            }
            NonWakingPathStatus::Resolved {
                resolved_path,
                entry_kind,
                is_dir,
                ..
            } => {
                if matches!(entry_kind, EntryKind::Symlink | EntryKind::Junction) {
                    match skill_identity::resolve_path_non_waking(&resolved_path, true, false) {
                        NonWakingPathStatus::Resolved {
                            resolved_path: linked_dir,
                            is_dir: true,
                            ..
                        } => cur = linked_dir,
                        NonWakingPathStatus::UnavailableOffline { reason } => {
                            bail!(
                                "metadata directory link '{}' points into an offline root: {reason}",
                                cur.display()
                            );
                        }
                        NonWakingPathStatus::HopLimitOrLoop { .. } => {
                            bail!(
                                "metadata directory link '{}' exceeds symlink traversal limit or loops",
                                cur.display()
                            );
                        }
                        NonWakingPathStatus::Broken { .. }
                        | NonWakingPathStatus::MissingTail { .. } => {
                            bail!("metadata directory link '{}' is broken", cur.display());
                        }
                        NonWakingPathStatus::Resolved { is_dir: false, .. } => {
                            bail!(
                                "metadata directory link '{}' does not resolve to a directory",
                                cur.display()
                            );
                        }
                        NonWakingPathStatus::IoError(msg) => {
                            bail!(
                                "failed to inspect metadata directory link '{}': {msg}",
                                cur.display()
                            );
                        }
                    }
                } else if is_dir {
                    cur = resolved_path;
                } else {
                    bail!("{} is not a directory", cur.display());
                }
            }
        }
    }

    let leaf = cur.join(rel_segments[rel_segments.len() - 1]);
    match skill_identity::resolve_path_non_waking(&leaf, false, true) {
        NonWakingPathStatus::MissingTail { .. } => Ok(None),
        NonWakingPathStatus::UnavailableOffline { reason } => {
            bail!("{} is offline: {reason}", leaf.display());
        }
        NonWakingPathStatus::HopLimitOrLoop { .. } => {
            bail!(
                "{} exceeds symlink traversal limit or contains a loop",
                leaf.display()
            );
        }
        NonWakingPathStatus::Broken { .. } => {
            bail!("{} traverses a broken link or non-directory ancestor", leaf.display());
        }
        NonWakingPathStatus::IoError(msg) => {
            bail!("failed to inspect {}: {msg}", leaf.display());
        }
        NonWakingPathStatus::Resolved {
            resolved_path,
            entry_kind,
            is_dir,
            ..
        } => {
            if matches!(entry_kind, EntryKind::Symlink | EntryKind::Junction) {
                bail!("{} is not a regular file", leaf.display());
            }
            if is_dir {
                bail!("{} is not a regular file", leaf.display());
            }
            Ok(Some(open_and_read_regular_file_capped(&resolved_path, max_bytes)?))
        }
    }
}

/// Strictly read a regular file up to `max_bytes` without waking stopped WSL
/// distros or traversing >16-hop/cyclic ancestor links (`CODEX-W8-W2-7`).
/// Returns `Ok(None)` only when `path` (or a non-link parent) does not exist;
/// fails closed on offline roots, symlinks, FIFOs/special files, directories,
/// I/O errors, or files exceeding `max_bytes`.
pub(crate) fn read_regular_file_strict_capped(path: &Path, max_bytes: u64) -> Result<Option<Vec<u8>>> {
    if let (Some(parent), Some(file_name)) = (path.parent(), path.file_name().and_then(|n| n.to_str())) {
        if !parent.as_os_str().is_empty() {
            return read_target_metadata_file_non_waking(parent, &[file_name], max_bytes);
        }
    }
    match skill_identity::resolve_path_non_waking(path, false, true) {
        NonWakingPathStatus::MissingTail { .. } => Ok(None),
        NonWakingPathStatus::UnavailableOffline { reason } => {
            bail!("{} is offline: {reason}", path.display());
        }
        NonWakingPathStatus::HopLimitOrLoop { .. } => {
            bail!(
                "{} exceeds symlink traversal limit or contains a loop",
                path.display()
            );
        }
        NonWakingPathStatus::Broken { .. } => {
            bail!("{} traverses a broken link or non-directory ancestor", path.display());
        }
        NonWakingPathStatus::IoError(msg) => {
            bail!("failed to inspect {}: {msg}", path.display());
        }
        NonWakingPathStatus::Resolved {
            resolved_path,
            entry_kind,
            is_dir,
            ..
        } => {
            if matches!(entry_kind, EntryKind::Symlink | EntryKind::Junction) || is_dir {
                bail!("{} is not a regular file", path.display());
            }
            Ok(Some(open_and_read_regular_file_capped(&resolved_path, max_bytes)?))
        }
    }
}

fn read_regular_file_capped(path: &Path, max_bytes: u64) -> Option<Vec<u8>> {
    read_regular_file_strict_capped(path, max_bytes).ok().flatten()
}

fn read_regular_file_capped_with_policy(
    path: &Path,
    max_bytes: u64,
    local_only: bool,
) -> Option<Vec<u8>> {
    match skill_identity::resolve_path_non_waking_with_policy(path, false, true, local_only) {
        NonWakingPathStatus::Resolved {
            resolved_path,
            entry_kind,
            is_dir: false,
            ..
        } if !matches!(entry_kind, EntryKind::Symlink | EntryKind::Junction) => {
            open_and_read_regular_file_capped(&resolved_path, max_bytes).ok()
        }
        _ => None,
    }
}

/// Parse ONLY non-secret display fields from `<profile_dir>/profile.yaml`.
/// Never reads `.env`, auth configs, or API keys.
fn parse_profile_yaml(profile_dir: &Path, local_only: bool) -> (Option<String>, bool) {
    let yaml_path = profile_dir.join("profile.yaml");
    let Some(bytes) =
        read_regular_file_capped_with_policy(&yaml_path, MAX_METADATA_FILE_BYTES, local_only)
    else {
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
/// anything to disk or SQLite and without waking stopped WSL distributions or
/// traversing offline/over-hop symlinks (`CODEX-W8-W2-7`).
pub fn discover_hermes_profiles_in_root(hermes_root: &Path) -> Result<Vec<HermesProfileMeta>> {
    discover_hermes_profiles_in_root_with_policy(hermes_root, false)
}

/// Policy-aware Hermes named profile discovery under `<hermes_root>/profiles`.
///
/// When `local_only == true`, EVERY segment and symlink hop — `hermes_root`,
/// `profiles/`, every `<profile_dir>`, `<profile_dir>/skills`, `profile.yaml`,
/// and `.no-bundled-skills` — rejects any running or stopped WSL path lexically
/// BEFORE the first OS metadata call (`CODEX-W8-W2-7`).
pub fn discover_hermes_profiles_in_root_with_policy(
    hermes_root: &Path,
    local_only: bool,
) -> Result<Vec<HermesProfileMeta>> {
    if !matches!(
        skill_identity::resolve_path_non_waking_with_policy(hermes_root, true, false, local_only),
        NonWakingPathStatus::Resolved { is_dir: true, .. }
    ) {
        return Ok(Vec::new());
    }

    let profiles_root = hermes_root.join("profiles");
    let resolved_profiles_root = match skill_identity::resolve_path_non_waking_with_policy(
        &profiles_root,
        false,
        false,
        local_only,
    ) {
        NonWakingPathStatus::Resolved {
            resolved_path,
            entry_kind: EntryKind::Other,
            is_dir: true,
            ..
        } => resolved_path,
        _ => return Ok(Vec::new()),
    };

    let Some(canon_profiles_root) = skill_identity::canonicalize_dir_non_waking_with_policy(
        &resolved_profiles_root,
        local_only,
    ) else {
        return Ok(Vec::new());
    };

    let mut discovered = Vec::new();
    let entries = std::fs::read_dir(&resolved_profiles_root)
        .with_context(|| format!("failed to read {}", resolved_profiles_root.display()))?;

    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.is_empty() || name.starts_with('.') {
            continue;
        }

        let profile_dir = entry.path();
        let resolved_profile = match skill_identity::resolve_path_non_waking_with_policy(
            &profile_dir,
            false,
            false,
            local_only,
        ) {
            NonWakingPathStatus::Resolved {
                resolved_path,
                entry_kind,
                is_dir,
                ..
            } => {
                if matches!(entry_kind, EntryKind::Symlink | EntryKind::Junction) {
                    let NonWakingPathStatus::Resolved {
                        resolved_path: linked_profile,
                        is_dir: true,
                        ..
                    } = skill_identity::resolve_path_non_waking_with_policy(
                        &resolved_path,
                        true,
                        false,
                        local_only,
                    )
                    else {
                        continue;
                    };
                    let Some(canon_profile) =
                        skill_identity::canonicalize_dir_non_waking_with_policy(
                            &linked_profile,
                            local_only,
                        )
                    else {
                        continue;
                    };
                    if !canon_profile.starts_with(&canon_profiles_root)
                        || canon_profile == canon_profiles_root
                    {
                        continue;
                    }
                    linked_profile
                } else if is_dir {
                    resolved_path
                } else {
                    continue;
                }
            }
            _ => continue,
        };

        let skills_dir = profile_dir.join("skills");
        let skills_probe = resolved_profile.join("skills");
        match skill_identity::resolve_path_non_waking_with_policy(
            &skills_probe,
            false,
            false,
            local_only,
        ) {
            NonWakingPathStatus::Resolved {
                resolved_path,
                entry_kind,
                is_dir,
                ..
            } => {
                if matches!(entry_kind, EntryKind::Symlink | EntryKind::Junction) {
                    let NonWakingPathStatus::Resolved {
                        resolved_path: linked_skills,
                        is_dir: true,
                        ..
                    } = skill_identity::resolve_path_non_waking_with_policy(
                        &resolved_path,
                        true,
                        false,
                        local_only,
                    )
                    else {
                        continue;
                    };
                    let Some(canon_skills) =
                        skill_identity::canonicalize_dir_non_waking_with_policy(
                            &linked_skills,
                            local_only,
                        )
                    else {
                        continue;
                    };
                    if !canon_skills.starts_with(&canon_profiles_root) {
                        continue;
                    }
                } else if !is_dir {
                    continue;
                }
            }
            _ => continue,
        }

        let (parsed_display_name, hidden) = parse_profile_yaml(&resolved_profile, local_only);
        let display_label = parsed_display_name.unwrap_or_else(|| name.clone());
        let display_name = format!("Hermes ({display_label})");
        let no_bundled_skills = matches!(
            skill_identity::resolve_path_non_waking_with_policy(
                &resolved_profile.join(".no-bundled-skills"),
                false,
                false,
                local_only,
            ),
            NonWakingPathStatus::Resolved { .. }
        );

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
    discover_and_register_hermes_profiles_at_with_policy(store, hermes_root, false)
}

pub fn discover_and_register_hermes_profiles_at_with_policy(
    store: &SkillStore,
    hermes_root: &Path,
    local_only: bool,
) -> Result<Vec<DeploymentTargetRecord>> {
    let profiles = discover_hermes_profiles_in_root_with_policy(hermes_root, local_only)?;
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
    discover_and_register_hermes_profiles_with_policy(store, false)
}

pub fn discover_and_register_hermes_profiles_with_policy(
    store: &SkillStore,
    local_only: bool,
) -> Result<Vec<DeploymentTargetRecord>> {
    with_wsl_probe_pass(|| {
        let Some(hermes_root) = resolve_hermes_home_root_with_policy(store, local_only) else {
            return Ok(Vec::new());
        };
        discover_and_register_hermes_profiles_at_with_policy(store, &hermes_root, local_only)
    })
}

/// Build preview records for Hermes named profiles without writing to SQLite
/// (`CODEX-W2-24`).
pub fn preview_hermes_profiles(store: &SkillStore) -> Result<Vec<DeploymentTargetRecord>> {
    preview_hermes_profiles_with_policy(store, false)
}

pub fn preview_hermes_profiles_with_policy(
    store: &SkillStore,
    local_only: bool,
) -> Result<Vec<DeploymentTargetRecord>> {
    with_wsl_probe_pass(|| {
        preview_hermes_profiles_with_policy_in_pass(store, local_only)
    })
}

fn preview_hermes_profiles_with_policy_in_pass(
    store: &SkillStore,
    local_only: bool,
) -> Result<Vec<DeploymentTargetRecord>> {
    let Some(hermes_root) = resolve_hermes_home_root_with_policy(store, local_only) else {
        return Ok(Vec::new());
    };
    let profiles = discover_hermes_profiles_in_root_with_policy(&hermes_root, local_only)?;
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

    /// Read `<skills_dir>/.bundled_manifest` with non-waking validation,
    /// returning `Err` when protection metadata is offline, cyclic, non-regular,
    /// or unreadable (while absent manifest returns `Ok(Self::default())`).
    pub(crate) fn try_load(skills_dir: &Path) -> Result<Self> {
        let Some(bytes) = read_target_metadata_file_non_waking(
            skills_dir,
            &[".bundled_manifest"],
            MAX_METADATA_FILE_BYTES,
        )?
        else {
            return Ok(Self::default());
        };
        Ok(Self::parse(&String::from_utf8_lossy(&bytes)))
    }

    /// Read `<skills_dir>/.bundled_manifest` if present as a regular file.
    pub fn load(skills_dir: &Path) -> Self {
        Self::try_load(skills_dir).unwrap_or_default()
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

    /// Read `<skills_dir>/.hub/lock.json` with non-waking intermediate `.hub`
    /// and leaf validation, returning `Err` when protection metadata is offline,
    /// cyclic, non-regular, or unreadable (while absent `.hub` or `lock.json`
    /// returns an empty `Ok(HubLockIndex)`).
    pub(crate) fn try_load(skills_dir: &Path) -> Result<Self> {
        let Some(bytes) = read_target_metadata_file_non_waking(
            skills_dir,
            &[".hub", "lock.json"],
            MAX_METADATA_FILE_BYTES,
        )?
        else {
            return Ok(Self {
                case_insensitive: crate::core::target_registry::dir_uses_case_insensitive_fs(
                    &skills_dir.to_string_lossy(),
                ),
                ..Self::default()
            });
        };
        Ok(Self::parse(&String::from_utf8_lossy(&bytes), skills_dir))
    }

    /// Read `<skills_dir>/.hub/lock.json` if present as a regular file.
    pub fn load(skills_dir: &Path) -> Self {
        Self::try_load(skills_dir).unwrap_or_else(|_| Self {
            case_insensitive: crate::core::target_registry::dir_uses_case_insensitive_fs(
                &skills_dir.to_string_lossy(),
            ),
            ..Self::default()
        })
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
    let NonWakingPathStatus::Resolved {
        resolved_path,
        entry_kind: EntryKind::Other,
        is_dir: false,
        ..
    } = skill_identity::resolve_path_non_waking(path, false, false)
    else {
        return HashMap::new();
    };
    let Ok(meta) = std::fs::symlink_metadata(&resolved_path) else {
        return HashMap::new();
    };
    if !meta.file_type().is_file() {
        return HashMap::new();
    }
    let Ok(mut file) = File::open(&resolved_path) else {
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

    #[test]
    fn w2_r1_hermes_profile_discovery_skips_offline_profile_links_without_waking() {
        let scratch = Scratch::new();
        let db_path = scratch.path().join("hermes-offline.db");
        let store = SkillStore::new(&db_path).unwrap();

        let hermes_root = scratch.path().join("home").join(".hermes");
        fs::create_dir_all(hermes_root.join("skills")).unwrap();

        let good_profile = hermes_root.join("profiles").join("good-profile");
        fs::create_dir_all(good_profile.join("skills")).unwrap();
        fs::write(good_profile.join("profile.yaml"), "display_name: Good\n").unwrap();

        let offline_root = scratch.path().join("offline-wsl-root");
        fs::create_dir_all(offline_root.join("skills")).unwrap();

        let offline_profile_link = hermes_root.join("profiles").join("p1");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&offline_root, &offline_profile_link).unwrap();
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_dir(&offline_root, &offline_profile_link).is_err() {
                junction::create(&offline_root, &offline_profile_link).unwrap();
            }
        }

        let p2_dir = hermes_root.join("profiles").join("p2");
        fs::create_dir_all(&p2_dir).unwrap();
        let offline_skills_link = p2_dir.join("skills");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&offline_root, &offline_skills_link).unwrap();
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_dir(&offline_root, &offline_skills_link).is_err() {
                junction::create(&offline_root, &offline_skills_link).unwrap();
            }
        }

        let _offline_guard =
            crate::core::skill_identity::OfflineRootGuard::new(vec![offline_root.clone()]);
        let access_log = crate::core::skill_identity::FsAccessLogGuard::start();

        let direct = discover_hermes_profiles_in_root(&hermes_root).unwrap();
        assert_eq!(direct.len(), 1);
        assert_eq!(direct[0].name, "good-profile");

        let preview = preview_hermes_profiles(&store).unwrap();
        assert_eq!(preview.len(), 1);
        assert_eq!(preview[0].id, "instance:hermes:profile:good-profile");

        let offline_str = offline_root.to_string_lossy();
        let touched_offline: Vec<_> = access_log
            .snapshot()
            .into_iter()
            .filter(|p| {
                let ps = p.to_string_lossy();
                crate::core::target_registry::same_platform_path(&ps, &offline_str)
                    || crate::core::target_registry::strip_lexical_prefix(&ps, &offline_str)
                        .is_some()
            })
            .collect();
        assert!(
            touched_offline.is_empty(),
            "Hermes discovery must perform zero OS syscalls on offline root: {touched_offline:?}"
        );
    }

    #[test]
    fn w2_r2_item_d_local_only_hermes_discovery_skips_running_wsl_child_links_with_zero_wsl_access()
    {
        let scratch = crate::core::central_repo::Scratch::new();
        let store = SkillStore::new(&scratch.path().join("hermes-local-only.db")).unwrap();

        let hermes_root = scratch.path().join("hermes-local-only");
        let hermes_skills = hermes_root.join("skills");
        let local_prof_skills = hermes_root.join("profiles").join("local-prof").join("skills");
        let hybrid_prof_dir = hermes_root.join("profiles").join("hybrid");
        fs::create_dir_all(&hermes_skills).unwrap();
        fs::create_dir_all(&local_prof_skills).unwrap();
        fs::create_dir_all(&hybrid_prof_dir).unwrap();

        let mut custom_paths = std::collections::HashMap::new();
        custom_paths.insert(
            "hermes".to_string(),
            hermes_skills.to_string_lossy().to_string(),
        );
        store
            .set_setting(
                "custom_tool_paths",
                &serde_json::to_string(&custom_paths).unwrap(),
            )
            .unwrap();

        // Two child links pointing at a *running* WSL distro (NO stopped-WSL override!):
        let wsl_prof_link = hermes_root.join("profiles").join("wsl-prof");
        let hybrid_skills_link = hybrid_prof_dir.join("skills");
        #[cfg(windows)]
        {
            let _ = std::os::windows::fs::symlink_dir(
                r"\\wsl.localhost\RunningDistro\home\u\.hermes\profiles\p1",
                &wsl_prof_link,
            );
            let _ = std::os::windows::fs::symlink_dir(
                r"\\wsl.localhost\RunningDistro\home\u\.hermes\skills",
                &hybrid_skills_link,
            );
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(
                "/mnt/wsl/RunningDistro/home/u/.hermes/profiles/p1",
                &wsl_prof_link,
            )
            .unwrap();
            std::os::unix::fs::symlink(
                "/mnt/wsl/RunningDistro/home/u/.hermes/skills",
                &hybrid_skills_link,
            )
            .unwrap();
        }

        let access_log = crate::core::skill_identity::FsAccessLogGuard::start();

        // Direct policy check for verbatim UNC & /mnt/wsl paths before any OS syscall.
        assert!(matches!(
            crate::core::skill_identity::resolve_path_non_waking_with_policy(
                Path::new(r"\\?\UNC\wsl.localhost\RunningDistro\home\u\.hermes"),
                true,
                true,
                true,
            ),
            NonWakingPathStatus::UnavailableOffline { .. }
        ));
        assert!(matches!(
            crate::core::skill_identity::resolve_path_non_waking_with_policy(
                Path::new("/mnt/wsl/RunningDistro/home/u/.hermes"),
                true,
                true,
                true,
            ),
            NonWakingPathStatus::UnavailableOffline { .. }
        ));

        let direct = discover_hermes_profiles_in_root_with_policy(&hermes_root, true).unwrap();
        assert_eq!(direct.len(), 1);
        assert_eq!(direct[0].name, "local-prof");

        let preview = preview_hermes_profiles_with_policy(&store, true).unwrap();
        assert_eq!(preview.len(), 1);
        assert_eq!(preview[0].id, "instance:hermes:profile:local-prof");

        let registered =
            discover_and_register_hermes_profiles_with_policy(&store, true).unwrap();
        assert_eq!(registered.len(), 1);
        assert_eq!(registered[0].id, "instance:hermes:profile:local-prof");

        let wsl_accesses: Vec<String> = access_log
            .snapshot()
            .into_iter()
            .map(|p| p.to_string_lossy().to_string())
            .filter(|p| {
                let low = p.replace('\\', "/").to_ascii_lowercase();
                low.contains("wsl.localhost")
                    || low.contains("wsl$/")
                    || low.starts_with("/mnt/wsl")
            })
            .collect();
        assert!(
            wsl_accesses.is_empty(),
            "local-only Hermes discovery must record ZERO OS accesses to any WSL path: {wsl_accesses:?}"
        );
    }

    #[test]
    fn run_wsl_running_probe_command_kills_slow_child_within_timeout_and_fails_closed() {
        #[cfg(windows)]
        let slow_cmd = process::tests::shell("ping -n 61 127.0.0.1 >nul");
        #[cfg(not(windows))]
        let slow_cmd = process::tests::shell("sleep 60");

        let timeout = Duration::from_millis(200);
        let started = std::time::Instant::now();
        let outcome = run_wsl_running_probe_command(slow_cmd, timeout);
        let elapsed = started.elapsed();

        assert_eq!(
            outcome,
            WslRunningProbeResult::TimedOut(timeout),
            "slow probe must return TimedOut(timeout)"
        );
        assert!(
            elapsed < Duration::from_secs(10),
            "slow 60s probe must be killed within bounded deadline; took {elapsed:?}"
        );
    }

    #[test]
    fn run_wsl_running_probe_command_parses_child_output_and_reports_errors_as_unavailable() {
        #[cfg(windows)]
        let ok_cmd = process::tests::shell("echo openclaw& echo freehand");
        #[cfg(not(windows))]
        let ok_cmd = process::tests::shell("printf 'openclaw\\r\\nfreehand\\r\\n'");

        assert_eq!(
            run_wsl_running_probe_command(ok_cmd, Duration::from_secs(10)),
            WslRunningProbeResult::Confirmed(vec!["openclaw".to_string(), "freehand".to_string()])
        );

        #[cfg(windows)]
        let fail_cmd = process::tests::shell("echo service down 1>&2& exit /b 1");
        #[cfg(not(windows))]
        let fail_cmd = process::tests::shell("echo service down >&2; exit 1");

        match run_wsl_running_probe_command(fail_cmd, Duration::from_secs(10)) {
            WslRunningProbeResult::Unavailable(detail) => {
                assert!(
                    detail.contains("service down"),
                    "expected stderr detail in Unavailable, got: {detail}"
                );
            }
            other => panic!("expected Unavailable on non-zero exit, got: {other:?}"),
        }

        let missing_cmd = process::hidden_command("skills-manager-no-such-wsl-probe-binary-sm-a9x");
        assert!(matches!(
            run_wsl_running_probe_command(missing_cmd, Duration::from_secs(5)),
            WslRunningProbeResult::Unavailable(_)
        ));
    }

    #[test]
    fn parse_wsl_running_output_handles_utf16le_without_bom_and_embedded_nuls() {
        let mut utf16_no_bom = Vec::new();
        for ch in "Ubuntu-24.04\r\nopenclaw\r\n".encode_utf16() {
            utf16_no_bom.extend_from_slice(&ch.to_le_bytes());
        }
        assert_eq!(
            parse_wsl_running_output_strict(&utf16_no_bom).unwrap(),
            vec!["Ubuntu-24.04".to_string(), "openclaw".to_string()]
        );

        let utf8_with_bom_and_nuls = b"\xEF\xBB\xBF\0 openclaw \0\r\n\r\nfreehand\0\n";
        assert_eq!(
            parse_wsl_running_output_strict(utf8_with_bom_and_nuls).unwrap(),
            vec!["openclaw".to_string(), "freehand".to_string()]
        );

        // Even-length un-BOMed UTF-8 with an isolated trailing NUL at an odd offset
        // must NOT be misclassified as UTF-16LE mojibake (`AGY-SMA9X-4`).
        let utf8_even_odd_nul = b"opencla\0\r\n";
        assert_eq!(
            parse_wsl_running_output_strict(utf8_even_odd_nul).unwrap(),
            vec!["opencla".to_string()]
        );

        // Interior NUL inside a distro name, odd-length UTF-16LE, and invalid UTF-8
        // MUST fail closed (`Err`) rather than returning partial/mojibake names.
        assert!(parse_wsl_running_output_strict(b"open\0claw\r\n").is_err());
        assert!(parse_wsl_running_output_strict(b"\xFF\xFE\x00").is_err());
        assert!(parse_wsl_running_output_strict(b"\x80\x81\x82").is_err());

        // Legitimate empty 0-byte clean EOF remains Confirmed([]) (empty Vec).
        assert_eq!(parse_wsl_running_output_strict(b"").unwrap(), Vec::<String>::new());

        // UTF-16LE stderr decodes cleanly with zero embedded NUL bytes (`AGY-SMA9X-3`).
        let mut utf16_err = vec![0xFFu8, 0xFE];
        for ch in "WslService unavailable\r\n".encode_utf16() {
            utf16_err.extend_from_slice(&ch.to_le_bytes());
        }
        let decoded_err = decode_wsl_text_lossy(&utf16_err);
        assert_eq!(decoded_err, "WslService unavailable");
        assert!(!decoded_err.contains('\0'));
    }

    #[test]
    fn interpret_wsl_running_probe_output_rejects_truncation_mid_name_split_io_error_and_drain_timeout()
    {
        #[cfg(windows)]
        let ok_status = process::tests::shell("exit /b 0").status().unwrap();
        #[cfg(not(windows))]
        let ok_status = process::tests::shell("exit 0").status().unwrap();

        // 1. Legitimate empty 0-byte clean EOF -> Confirmed([]).
        let empty = interpret_wsl_running_probe_output(process::BoundedOutput {
            status: ok_status,
            stdout: Vec::new(),
            stderr: Vec::new(),
            stdout_truncated: false,
            stdout_io_error: None,
            drain_timed_out: false,
        });
        assert_eq!(empty, WslRunningProbeResult::Confirmed(Vec::new()));

        // 2. Truncated output sliced mid-name (`Ubuntu-24.04` -> `Ubuntu`) MUST
        //    return Unavailable, NEVER Confirmed(["Ubuntu"]) (`CODEX-SMA9X-5`, `AGY-SMA9X-2`).
        let mut sliced = Vec::with_capacity(262_144);
        while sliced.len() + 6 <= 262_138 {
            sliced.extend_from_slice(b"alpha\n");
        }
        while sliced.len() < 262_138 {
            sliced.push(b'\n');
        }
        sliced.extend_from_slice(b"Ubuntu");
        assert_eq!(sliced.len(), 262_144);
        let truncated = interpret_wsl_running_probe_output(process::BoundedOutput {
            status: ok_status,
            stdout: sliced,
            stderr: Vec::new(),
            stdout_truncated: true,
            stdout_io_error: None,
            drain_timed_out: false,
        });
        assert!(
            matches!(truncated, WslRunningProbeResult::Unavailable(ref m) if m.contains("exceeded capture limit")),
            "truncated stdout must return Unavailable, got {truncated:?}"
        );

        // 3. Reader I/O error -> Unavailable.
        let io_err = interpret_wsl_running_probe_output(process::BoundedOutput {
            status: ok_status,
            stdout: b"openclaw\n".to_vec(),
            stderr: Vec::new(),
            stdout_truncated: false,
            stdout_io_error: Some("broken pipe".to_string()),
            drain_timed_out: false,
        });
        assert!(
            matches!(io_err, WslRunningProbeResult::Unavailable(ref m) if m.contains("broken pipe")),
            "stdout I/O error must return Unavailable, got {io_err:?}"
        );

        // 4. Parent exited 0 while descendant held stdout open past deadline -> Unavailable.
        let drain_timeout = interpret_wsl_running_probe_output(process::BoundedOutput {
            status: ok_status,
            stdout: Vec::new(),
            stderr: Vec::new(),
            stdout_truncated: false,
            stdout_io_error: None,
            drain_timed_out: true,
        });
        assert!(
            matches!(drain_timeout, WslRunningProbeResult::Unavailable(ref m) if m.contains("did not close")),
            "drain timeout must return Unavailable, got {drain_timeout:?}"
        );

        // 5. Non-zero exit with UTF-16LE stderr produces clean NUL-free Unavailable detail.
        #[cfg(windows)]
        let fail_status = process::tests::shell("exit /b 1").status().unwrap();
        #[cfg(not(windows))]
        let fail_status = process::tests::shell("exit 1").status().unwrap();
        let mut utf16_stderr = vec![0xFFu8, 0xFE];
        for ch in "Access denied\r\n".encode_utf16() {
            utf16_stderr.extend_from_slice(&ch.to_le_bytes());
        }
        let failed = interpret_wsl_running_probe_output(process::BoundedOutput {
            status: fail_status,
            stdout: Vec::new(),
            stderr: utf16_stderr,
            stdout_truncated: false,
            stdout_io_error: None,
            drain_timed_out: false,
        });
        match failed {
            WslRunningProbeResult::Unavailable(detail) => {
                assert!(detail.contains("Access denied"), "got: {detail}");
                assert!(!detail.contains('\0'), "stderr leaked NUL bytes: {detail:?}");
            }
            other => panic!("expected Unavailable, got {other:?}"),
        }
    }

    #[test]
    fn wsl_probe_pass_reuses_single_probe_across_nested_checks_and_reprobes_fresh_on_next_operation()
    {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};

        let calls = Arc::new(AtomicUsize::new(0));
        let state = Arc::new(Mutex::new(WslRunningProbeResult::Confirmed(vec![
            "openclaw".to_string(),
        ])));

        let calls_ref = Arc::clone(&calls);
        let state_ref = Arc::clone(&state);
        let _runner_guard = scoped_test_wsl_probe_runner(Arc::new(move || {
            calls_ref.fetch_add(1, Ordering::SeqCst);
            state_ref.lock().unwrap().clone()
        }));

        let wsl_path = r"\\wsl.localhost\openclaw\home\u\.hermes\skills";

        // Pass 1: multiple checks + nested `with_wsl_probe_pass` MUST execute
        // the runner EXACTLY ONCE for the entire pass (no mid-pass expiry).
        with_wsl_probe_pass(|| {
            assert_eq!(check_wsl_path_block(wsl_path), None);
            assert_eq!(calls.load(Ordering::SeqCst), 1);

            *state.lock().unwrap() = WslRunningProbeResult::Confirmed(Vec::new());

            with_wsl_probe_pass(|| {
                assert_eq!(check_wsl_path_block(wsl_path), None);
                assert!(is_wsl_distro_running("openclaw"));
            });
            assert_eq!(
                calls.load(Ordering::SeqCst),
                1,
                "single pass must reuse its single snapshot across nested checks"
            );
        });

        // Immediate back-to-back Pass 2 (0ms gap) after distro stopped MUST
        // re-probe cleanly and refuse the share (zero stale positive reuse!).
        with_wsl_probe_pass(|| {
            assert_eq!(
                check_wsl_path_block(wsl_path),
                Some(WslPathAccessBlock::DistroStopped("openclaw".to_string()))
            );
            assert_eq!(calls.load(Ordering::SeqCst), 2);
        });

        // Immediate Pass 3 with TimedOut also probes once and caches TimedOut within the pass.
        *state.lock().unwrap() = WslRunningProbeResult::TimedOut(WSL_RUNNING_PROBE_TIMEOUT);
        with_wsl_probe_pass(|| {
            assert!(matches!(
                check_wsl_path_block(wsl_path),
                Some(WslPathAccessBlock::ProbeTimedOut { .. })
            ));
            assert!(matches!(
                check_target_root_accessibility(wsl_path),
                TargetRootAccessibility::WslProbeTimedOut { .. }
            ));
            assert_eq!(calls.load(Ordering::SeqCst), 3);
        });
    }

    #[test]
    fn scoped_test_wsl_probe_overrides_are_isolated_across_parallel_threads() {
        use std::sync::{Arc, Barrier};

        let barrier = Arc::new(Barrier::new(2));
        let b1 = Arc::clone(&barrier);
        let b2 = Arc::clone(&barrier);

        let t1 = std::thread::spawn(move || {
            let _guard = scoped_test_running_wsl_probe(Some(WslRunningProbeResult::Confirmed(
                vec!["openclaw".to_string()],
            )));
            b1.wait();
            assert_eq!(
                probe_running_wsl_distros(),
                WslRunningProbeResult::Confirmed(vec!["openclaw".to_string()])
            );
            assert!(is_wsl_distro_running("openclaw"));
            b1.wait();
        });

        let t2 = std::thread::spawn(move || {
            let _guard = scoped_test_running_wsl_probe(Some(WslRunningProbeResult::TimedOut(
                WSL_RUNNING_PROBE_TIMEOUT,
            )));
            b2.wait();
            assert_eq!(
                probe_running_wsl_distros(),
                WslRunningProbeResult::TimedOut(WSL_RUNNING_PROBE_TIMEOUT)
            );
            assert!(!is_wsl_distro_running("openclaw"));
            b2.wait();
        });

        t1.join().unwrap();
        t2.join().unwrap();
        // Current thread remained completely unaffected.
        assert_eq!(
            probe_running_wsl_distros(),
            WslRunningProbeResult::Confirmed(Vec::new())
        );
    }

    #[test]
    fn timed_out_wsl_probe_fails_closed_for_wsl_paths_and_leaves_local_paths_allowed() {
        let wsl_path = r"\\wsl.localhost\openclaw\home\u\.hermes\skills";
        let local_path = r"C:\Users\alice\.claude\skills";

        // 1. TimedOut probe preserves timeout reason distinctly (`CODEX-SMA9X-6`).
        {
            let _guard = scoped_test_running_wsl_probe(Some(WslRunningProbeResult::TimedOut(
                WSL_RUNNING_PROBE_TIMEOUT,
            )));
            assert!(running_wsl_distros().is_empty());
            assert!(!is_wsl_distro_running("openclaw"));

            let block =
                check_wsl_path_block(wsl_path).expect("WSL path must fail closed on timeout");
            assert_eq!(
                block,
                WslPathAccessBlock::ProbeTimedOut {
                    distro: "openclaw".to_string(),
                    timeout: WSL_RUNNING_PROBE_TIMEOUT,
                }
            );
            assert_eq!(block.short_reason(), "wsl_probe_timed_out:openclaw");
            assert_eq!(is_stopped_wsl_path(wsl_path).as_deref(), Some("openclaw"));

            let err = ensure_wsl_path_running(wsl_path).unwrap_err().to_string();
            assert!(err.contains("timed out"), "expected timeout reason, got: {err}");
            assert_eq!(
                check_target_root_accessibility(wsl_path),
                TargetRootAccessibility::WslProbeTimedOut {
                    distro: "openclaw".to_string(),
                    timeout: WSL_RUNNING_PROBE_TIMEOUT,
                }
            );
            assert_eq!(check_wsl_path_block(local_path), None);
            assert!(ensure_wsl_path_running(local_path).is_ok());
        }

        // 2. Unavailable probe preserves unavailable reason distinctly (`CODEX-SMA9X-6`).
        {
            let _guard = scoped_test_running_wsl_probe(Some(WslRunningProbeResult::Unavailable(
                "wsl service down".to_string(),
            )));
            assert_eq!(
                check_wsl_path_block(wsl_path),
                Some(WslPathAccessBlock::ProbeUnavailable {
                    distro: "openclaw".to_string(),
                    detail: "wsl service down".to_string(),
                })
            );
            assert_eq!(
                check_target_root_accessibility(wsl_path),
                TargetRootAccessibility::WslProbeUnavailable {
                    distro: "openclaw".to_string(),
                    detail: "wsl service down".to_string(),
                }
            );
        }

        // 3. Confirmed empty running list reports genuine WslDistroStopped (`CODEX-SMA9X-6`).
        {
            let _guard = scoped_test_running_wsl_probe(Some(WslRunningProbeResult::Confirmed(
                Vec::new(),
            )));
            assert_eq!(
                check_wsl_path_block(wsl_path),
                Some(WslPathAccessBlock::DistroStopped("openclaw".to_string()))
            );
            assert_eq!(
                check_target_root_accessibility(wsl_path),
                TargetRootAccessibility::WslDistroStopped("openclaw".to_string())
            );
        }
    }
}
