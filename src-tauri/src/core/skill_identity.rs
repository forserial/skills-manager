//! Skill identity & frontmatter `name:` collision auditor (`B-11` / `F21`).
//!
//! Compares `SKILL.md` frontmatter `name:` against folder slug across the
//! managed library and deployment targets so `-2` duplicate pairs (`handoff` /
//! `handoff-2`, `pr` / `pr-2`, `research` / `research-2`) and silent target
//! name collisions surface as structured, non-blocking warnings before deploy.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use unicode_normalization::UnicodeNormalization;

use crate::core::agent_surfaces::{self, SurfaceRootKind};
use crate::core::error::AppError;
use crate::core::scanner;
use crate::core::skill_metadata;
use crate::core::skill_store::{SkillRecord, SkillStore};
use crate::core::sync_engine;
use crate::core::target_registry::hermes_profiles;
use crate::core::target_registry::{self, DeploymentRecord, DeploymentTargetRecord, TargetKind};
use crate::core::target_sync::safety;
use crate::core::tool_adapters;
use crate::core::tool_service;

const NON_DOT_SKIP_DIRS: &[&str] = &["node_modules", "__pycache__", "venv"];
pub(crate) const MAX_LINK_HOPS: usize = 16;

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

/// Projected successful addition inside an in-progress `batch_deploy_to_target`
/// dry-run so later batch members see earlier members' slot occupancy and
/// frontmatter `name:` collisions identically to live execution (`CODEX-W8-W1-13`).
#[derive(Debug, Clone)]
pub(crate) struct ProjectedBatchEntry {
    pub skill_id: String,
    pub frontmatter_name: String,
    pub normalized_key: String,
    pub relative_path: String,
    pub target_path: String,
}

/// Canonical case-folded Unicode NFC comparison key for frontmatter `name:` matching.
pub fn normalize_identity_key(name: &str) -> String {
    let trimmed = name.trim();
    if trimmed.is_ascii() {
        return trimmed.to_ascii_lowercase();
    }
    let nfc: String = trimmed.nfc().collect();
    caseless::default_case_fold_str(&nfc)
}

/// Extract the folder basename from a path string purely lexically, falling back
/// to `fallback` only when the path has no leaf segment (`AGY-W8-W1-11`).
pub fn folder_slug_from_path(path: &str, fallback: &str) -> String {
    let trimmed_path = path.trim();
    if let Some(leaf) = trimmed_path
        .rsplit(['/', '\\'])
        .map(str::trim)
        .find(|seg| !seg.is_empty())
    {
        let bytes = leaf.as_bytes();
        let is_bare_drive = bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
        if !is_bare_drive {
            return leaf.to_string();
        }
    }
    fallback.trim().to_string()
}

/// Resolve a `DeploymentTargetRecord`'s effective filesystem `skills_dir`
/// strictly from a captured [`tool_adapters::GlobalToolSettingsSnapshot`],
/// expanding shipped `global://<tool>` placeholders without re-querying SQLite
/// (`R2-09`, `R2-13`).
pub(crate) fn effective_target_skills_dir_from_settings(
    tool_settings: &tool_adapters::GlobalToolSettingsSnapshot,
    target: &DeploymentTargetRecord,
) -> String {
    if target.kind == TargetKind::GlobalAgent
        && target.instance_key.is_none()
        && target.skills_dir.trim().starts_with("global://")
    {
        if let Some(adapter) = tool_settings.find_adapter(&target.agent_key) {
            return adapter.skills_dir().to_string_lossy().to_string();
        }
    }
    target.skills_dir.clone()
}

/// Resolve a `DeploymentTargetRecord`'s effective filesystem `skills_dir`,
/// expanding shipped `global://<tool>` placeholders via the configured adapter
/// (`R2-13`).
pub fn effective_target_skills_dir(
    store: &SkillStore,
    target: &DeploymentTargetRecord,
) -> String {
    if target.kind == TargetKind::GlobalAgent
        && target.instance_key.is_none()
        && target.skills_dir.trim().starts_with("global://")
    {
        if let Some(adapter) = tool_adapters::find_adapter_with_store(store, &target.agent_key) {
            return adapter.skills_dir().to_string_lossy().to_string();
        }
    }
    target.skills_dir.clone()
}

// ── Shared component-by-component non-waking path resolver (`R2-05`) ──

#[cfg(test)]
std::thread_local! {
    static TEST_OFFLINE_ROOTS: std::cell::RefCell<Vec<PathBuf>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

std::thread_local! {
    static TEST_FS_ACCESS_LOG: std::cell::RefCell<Option<Vec<PathBuf>>> =
        const { std::cell::RefCell::new(None) };
}

/// RAII test guard marking one or more local directories as offline/stopped so
/// tests can verify zero OS filesystem syscalls ever touch them (`R2-05`).
#[cfg(test)]
pub(crate) struct OfflineRootGuard {
    prev: Vec<PathBuf>,
}

#[cfg(test)]
fn canonicalize_root_with_existing_prefix(root: &Path) -> Option<(PathBuf, Vec<std::ffi::OsString>)> {
    if path_contains_interior_nul(root)
        || target_registry::is_wsl_unc_path(&root.to_string_lossy())
    {
        return None;
    }
    if let Ok(canon) = dunce::canonicalize(root) {
        return Some((canon, Vec::new()));
    }
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cursor = root;
    while let Some(name) = cursor.file_name() {
        tail.push(name.to_os_string());
        let Some(parent) = cursor.parent() else {
            break;
        };
        cursor = parent;
        if let Ok(base) = dunce::canonicalize(cursor) {
            tail.reverse();
            return Some((base, tail));
        }
    }
    None
}

#[cfg(all(test, windows))]
fn windows_entry_names_for_offline_guard(path: &Path) -> Vec<std::ffi::OsString> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{FindClose, FindFirstFileW, WIN32_FIND_DATAW};

    let Some(wide) = encode_windows_wide_checked(path) else {
        return Vec::new();
    };
    let mut data: WIN32_FIND_DATAW = unsafe { std::mem::zeroed() };
    // SAFETY: `wide` is a NUL-terminated UTF-16 string with no interior NULs;
    // `FindFirstFileW` inspects only the directory entry in `path.parent()`
    // without following a junction/symlink leaf or hydrating cloud files.
    let handle = unsafe { FindFirstFileW(wide.as_ptr(), &mut data) };
    if handle == INVALID_HANDLE_VALUE {
        return Vec::new();
    }
    unsafe {
        FindClose(handle);
    }

    let decode = |buf: &[u16]| -> Option<std::ffi::OsString> {
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        if len == 0 {
            return None;
        }
        let name = std::ffi::OsString::from_wide(&buf[..len]);
        if name == "." || name == ".." {
            None
        } else {
            Some(name)
        }
    };

    let mut names = Vec::with_capacity(2);
    if let Some(long_name) = decode(&data.cFileName) {
        names.push(long_name);
    }
    if let Some(short_name) = decode(&data.cAlternateFileName) {
        if !names.iter().any(|existing| existing == &short_name) {
            names.push(short_name);
        }
    }
    names
}

#[cfg(all(test, windows))]
fn push_windows_entry_name_variants(
    expanded: &mut Vec<PathBuf>,
    parent: &Path,
    entry_names: &[std::ffi::OsString],
    tail: &[std::ffi::OsString],
) {
    for name in entry_names {
        let mut candidate = parent.join(name);
        for seg in tail {
            candidate.push(seg);
        }
        push_unique_offline_root(expanded, candidate);
    }
}

/// Register the long and Windows 8.3 alternate names of the deepest existing
/// directory entry along `root` strictly under that entry's own parent
/// directory (both raw and canonicalized parent), without following a leaf
/// junction/symlink into its target's namespace.
#[cfg(all(test, windows))]
fn register_windows_entry_scoped_aliases(expanded: &mut Vec<PathBuf>, root: &Path) {
    if path_contains_interior_nul(root)
        || target_registry::is_wsl_unc_path(&root.to_string_lossy())
    {
        return;
    }
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cursor = root;
    while let Some(seg) = cursor.file_name() {
        let entry_names = windows_entry_names_for_offline_guard(cursor);
        if !entry_names.is_empty() {
            if let Some(raw_parent) = cursor.parent() {
                let ordered_tail: Vec<std::ffi::OsString> = tail.into_iter().rev().collect();
                push_windows_entry_name_variants(expanded, raw_parent, &entry_names, &ordered_tail);
                if let Some((canon_parent_base, canon_parent_tail)) =
                    canonicalize_root_with_existing_prefix(raw_parent)
                {
                    let mut canon_parent = canon_parent_base;
                    for parent_seg in canon_parent_tail {
                        canon_parent.push(parent_seg);
                    }
                    push_windows_entry_name_variants(
                        expanded,
                        &canon_parent,
                        &entry_names,
                        &ordered_tail,
                    );
                }
            }
            return;
        }
        tail.push(seg.to_os_string());
        let Some(parent) = cursor.parent() else {
            break;
        };
        cursor = parent;
    }
}

#[cfg(test)]
fn push_unique_offline_root(expanded: &mut Vec<PathBuf>, candidate: PathBuf) {
    let candidate_str = candidate.to_string_lossy();
    if !expanded.iter().any(|existing| {
        target_registry::same_platform_path(&existing.to_string_lossy(), &candidate_str)
    }) {
        expanded.push(candidate);
    }
}

#[cfg(test)]
fn expand_offline_root_aliases(roots: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut expanded = Vec::with_capacity(roots.len() * 4);
    for root in roots {
        let canon_parts = canonicalize_root_with_existing_prefix(&root);
        #[cfg(windows)]
        register_windows_entry_scoped_aliases(&mut expanded, &root);
        push_unique_offline_root(&mut expanded, root);
        if let Some((existing_canon, tail)) = canon_parts {
            let mut canon_full = existing_canon.clone();
            for seg in &tail {
                canon_full.push(seg);
            }
            push_unique_offline_root(&mut expanded, canon_full);

            // Separately capture the canonical target entry's own long and 8.3
            // alternate names strictly under `existing_canon.parent()` so target
            // short names never leak into a junction's parent directory.
            #[cfg(windows)]
            if let Some(canon_parent) = existing_canon.parent() {
                let target_names = windows_entry_names_for_offline_guard(&existing_canon);
                push_windows_entry_name_variants(&mut expanded, canon_parent, &target_names, &tail);
            }
        }
    }
    expanded
}

#[cfg(test)]
impl OfflineRootGuard {
    pub(crate) fn new(roots: Vec<PathBuf>) -> Self {
        clear_active_physical_path_cache();
        let expanded = expand_offline_root_aliases(roots);
        let prev = TEST_OFFLINE_ROOTS
            .with(|slot| std::mem::replace(&mut *slot.borrow_mut(), expanded));
        Self { prev }
    }
}

#[cfg(test)]
impl Drop for OfflineRootGuard {
    fn drop(&mut self) {
        clear_active_physical_path_cache();
        let prev = std::mem::take(&mut self.prev);
        TEST_OFFLINE_ROOTS.with(|slot| *slot.borrow_mut() = prev);
    }
}

/// RAII test guard recording every path passed to OS filesystem calls inside
/// the non-waking resolver (`R2-05`). Exposed hidden for binary integration
/// tests (such as `skills-manager-cli`, `CODEX-SMD1J-4`).
#[doc(hidden)]
pub struct FsAccessLogGuard {
    prev: Option<Vec<PathBuf>>,
}

impl FsAccessLogGuard {
    pub fn start() -> Self {
        let prev = TEST_FS_ACCESS_LOG
            .with(|slot| std::mem::replace(&mut *slot.borrow_mut(), Some(Vec::new())));
        Self { prev }
    }

    pub fn snapshot(&self) -> Vec<PathBuf> {
        TEST_FS_ACCESS_LOG.with(|slot| slot.borrow().clone().unwrap_or_default())
    }
}

impl Drop for FsAccessLogGuard {
    fn drop(&mut self) {
        let prev = self.prev.take();
        TEST_FS_ACCESS_LOG.with(|slot| *slot.borrow_mut() = prev);
    }
}

#[inline]
pub(crate) fn has_test_offline_roots() -> bool {
    #[cfg(test)]
    {
        TEST_OFFLINE_ROOTS.with(|slot| !slot.borrow().is_empty())
    }
    #[cfg(not(test))]
    {
        false
    }
}

#[inline]
fn record_test_fs_access(path: &Path) {
    TEST_FS_ACCESS_LOG.with(|slot| {
        if let Some(ref mut log) = *slot.borrow_mut() {
            log.push(path.to_path_buf());
        }
    });
}

/// Strip Windows verbatim/NT device prefixes (`\\?\`, `\??\`, `\\?\UNC\`) for
/// lexical comparison and display.
pub(crate) fn clean_link_target_display(raw: &Path) -> String {
    let raw_str = raw.to_string_lossy();
    let trimmed = raw_str.trim();
    if let Some(rest) = trimmed
        .strip_prefix(r"\\?\UNC\")
        .or_else(|| trimmed.strip_prefix(r"\\?\unc\"))
        .or_else(|| trimmed.strip_prefix(r"\??\UNC\"))
        .or_else(|| trimmed.strip_prefix(r"\??\unc\"))
    {
        return format!(r"\\{rest}");
    }
    if let Some(rest) = trimmed
        .strip_prefix(r"\\?\")
        .or_else(|| trimmed.strip_prefix(r"\??\"))
    {
        return rest.to_string();
    }
    trimmed.to_string()
}

#[cfg(test)]
fn match_candidate_via_bounded_parent_aliases(
    candidate: &Path,
    matches: &impl Fn(&str) -> Option<String>,
) -> Option<String> {
    const MAX_GUARD_ALIAS_HOPS: usize = 4;

    let check_wsl_policy_lexical = |path_str: &str| -> Option<Option<String>> {
        if target_registry::is_wsl_unc_path(path_str)
            || is_any_wsl_path_lexical(path_str).is_some()
        {
            return Some(
                hermes_profiles::ensure_wsl_path_running(path_str)
                    .err()
                    .map(|err| format!("{err:#}")),
            );
        }
        None
    };

    let mut current = candidate.to_path_buf();
    let mut hops = 0usize;

    loop {
        if path_contains_interior_nul(&current) {
            return None;
        }
        // Re-check registered offline roots AND WSL UNC policy at the start of
        // every traversal step so expanding a local link to a WSL UNC target
        // never issues any OS filesystem call on the UNC path (`CODEX-W8-W3-17`).
        let current_str = current.to_string_lossy();
        if let Some(hit) = matches(&current_str) {
            return Some(hit);
        }
        if let Some(wsl_verdict) = check_wsl_policy_lexical(&current_str) {
            return wsl_verdict;
        }

        let components: Vec<Component<'_>> = current.components().collect();
        let last_normal_idx = components
            .iter()
            .rposition(|c| matches!(c, Component::Normal(_)))?;

        let mut resolved = PathBuf::new();
        let mut expanded: Option<PathBuf> = None;

        for (idx, comp) in components.iter().enumerate() {
            match comp {
                Component::Prefix(_) | Component::RootDir => resolved.push(comp),
                Component::CurDir => {}
                Component::ParentDir => {
                    if !resolved.pop() {
                        resolved.push(comp);
                    }
                }
                Component::Normal(seg) => {
                    let parent = resolved.clone();
                    resolved.push(seg);

                    let resolved_str = resolved.to_string_lossy();
                    if let Some(hit) = matches(&resolved_str) {
                        return Some(hit);
                    }
                    if let Some(wsl_verdict) = check_wsl_policy_lexical(&resolved_str) {
                        return wsl_verdict;
                    }

                    let is_last = idx == last_normal_idx
                        && components[idx + 1..]
                            .iter()
                            .all(|c| matches!(c, Component::CurDir));

                    let canonicalize_parent = |base_parent: &Path| {
                        let base_str = base_parent.to_string_lossy();
                        if base_parent.as_os_str().is_empty()
                            || target_registry::is_wsl_unc_path(&base_str)
                            || is_any_wsl_path_lexical(&base_str).is_some()
                        {
                            base_parent.to_path_buf()
                        } else {
                            record_test_fs_access(base_parent);
                            dunce::canonicalize(base_parent)
                                .unwrap_or_else(|_| base_parent.to_path_buf())
                        }
                    };
                    let append_tail = |base: &Path, tail_comps: &[Component<'_>]| {
                        let mut out = base.to_path_buf();
                        for c in tail_comps {
                            if !matches!(c, Component::CurDir) {
                                out.push(c);
                            }
                        }
                        out
                    };

                    let canon_parent = canonicalize_parent(&parent);
                    if is_last {
                        let rebuilt = append_tail(&canon_parent, &components[idx..]);
                        return matches(&rebuilt.to_string_lossy());
                    }

                    // Check canonicalized parent + current segment AND + remaining
                    // tail BEFORE probing `resolved` so an existing or deeper
                    // offline root is never touched by syscalls (including when an
                    // ancestor uses a Windows 8.3 short name like `RUNNER~1`).
                    let canon_prefix = append_tail(&canon_parent, &[Component::Normal(seg)]);
                    if let Some(hit) = matches(&canon_prefix.to_string_lossy()) {
                        return Some(hit);
                    }
                    let canon_full = append_tail(&canon_parent, &components[idx..]);
                    if let Some(hit) = matches(&canon_full.to_string_lossy()) {
                        return Some(hit);
                    }

                    #[cfg(windows)]
                    if component_may_be_windows_short_name(seg) {
                        let is_wsl = {
                            let resolved_lossy = resolved.to_string_lossy();
                            target_registry::is_wsl_unc_path(&resolved_lossy)
                                || is_any_wsl_path_lexical(&resolved_lossy).is_some()
                        };
                        if !is_wsl {
                            if let Some(long_name) =
                                expand_windows_short_name_component(&resolved, seg)
                            {
                                resolved = parent.join(&long_name);
                                if let Some(hit) = matches(&resolved.to_string_lossy()) {
                                    return Some(hit);
                                }
                                let canon_expanded_prefix = canon_parent.join(&long_name);
                                if let Some(hit) =
                                    matches(&canon_expanded_prefix.to_string_lossy())
                                {
                                    return Some(hit);
                                }
                                let canon_expanded_full =
                                    append_tail(&canon_expanded_prefix, &components[idx + 1..]);
                                if let Some(hit) = matches(&canon_expanded_full.to_string_lossy()) {
                                    return Some(hit);
                                }
                            }
                        }
                    }

                    record_test_fs_access(&resolved);
                    match std::fs::symlink_metadata(&resolved) {
                        Ok(meta) => {
                            let is_link = meta.file_type().is_symlink() || {
                                #[cfg(windows)]
                                {
                                    use std::os::windows::fs::MetadataExt;
                                    (meta.file_attributes() & 0x0400) != 0
                                }
                                #[cfg(not(windows))]
                                {
                                    false
                                }
                            };
                            if is_link {
                                record_test_fs_access(&resolved);
                                if let Ok(raw_target) = std::fs::read_link(&resolved) {
                                    hops += 1;
                                    if hops > MAX_GUARD_ALIAS_HOPS {
                                        return None;
                                    }
                                    let mut rebuilt =
                                        resolve_link_target_lexical(&resolved, &raw_target);
                                    for tail_comp in &components[idx + 1..] {
                                        if !matches!(tail_comp, Component::CurDir) {
                                            rebuilt.push(tail_comp);
                                        }
                                    }
                                    let rebuilt_str = rebuilt.to_string_lossy();
                                    if let Some(hit) = matches(&rebuilt_str) {
                                        return Some(hit);
                                    }
                                    if let Some(wsl_verdict) =
                                        check_wsl_policy_lexical(&rebuilt_str)
                                    {
                                        return wsl_verdict;
                                    }
                                    expanded = Some(rebuilt);
                                    break;
                                }
                            }
                        }
                        Err(_) => {
                            let rebuilt = append_tail(&canon_parent, &components[idx..]);
                            return matches(&rebuilt.to_string_lossy());
                        }
                    }
                }
            }
        }

        match expanded {
            Some(next) => {
                let next_str = next.to_string_lossy();
                if let Some(hit) = matches(&next_str) {
                    return Some(hit);
                }
                if let Some(wsl_verdict) = check_wsl_policy_lexical(&next_str) {
                    return wsl_verdict;
                }
                current = next;
            }
            None => return None,
        }
    }
}

/// Purely lexical check for whether `raw` falls inside a stopped WSL distro
/// (or a `#[cfg(test)]` simulated offline root). Performs ZERO OS syscalls
/// in production; in `#[cfg(test)]` with an active `OfflineRootGuard`, falls
/// back to bounded non-leaf ancestor alias resolution on local non-WSL paths
/// so intermediate nested aliases (`outer_alias/real_home/...`) match
/// deterministically without bypassing hop-limit checks or probing offline
/// roots (`CODEX-W8-W3-17`).
pub fn is_offline_or_stopped_wsl_path(raw: &str) -> Option<String> {
    if let Err(err) = hermes_profiles::ensure_wsl_path_running(raw) {
        return Some(format!("{err:#}"));
    }
    #[cfg(test)]
    {
        let matched = TEST_OFFLINE_ROOTS.with(|slot| {
            let roots = slot.borrow();
            if roots.is_empty() {
                return None;
            }
            let check = |candidate: &str| -> Option<String> {
                for root in roots.iter() {
                    let root_str = root.to_string_lossy();
                    if target_registry::same_platform_path(candidate, &root_str)
                        || target_registry::strip_lexical_prefix(candidate, &root_str).is_some()
                    {
                        return Some(format!(
                            "Offline root '{}' is unavailable; refusing to access '{raw}'",
                            root.display()
                        ));
                    }
                }
                None
            };
            if let Some(hit) = check(raw) {
                return Some(hit);
            }
            match_candidate_via_bounded_parent_aliases(Path::new(raw), &check)
        });
        if matched.is_some() {
            return matched;
        }
    }
    None
}

/// Ensure `raw` is not lexically inside a stopped WSL distro or offline root.
pub(crate) fn ensure_path_not_offline(raw: &str) -> anyhow::Result<()> {
    if let Some(reason) = is_offline_or_stopped_wsl_path(raw) {
        anyhow::bail!("{reason}");
    }
    Ok(())
}

/// Collapse `.` and `..` segments lexically on a path whose prefix is already
/// known to contain no unexpanded symlinks (used after expanding a symlink
/// relative to its already-validated parent directory).
fn lexical_collapse_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(_) | Component::RootDir => out.push(comp),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(comp);
                }
            }
            Component::Normal(seg) => out.push(seg),
        }
    }
    out
}

/// Resolve a raw `read_link` target against `link_path`'s already-validated
/// parent directory, collapsing `.` and `..` lexically so relative links like
/// `../offline_root` are caught before any OS probe.
pub(crate) fn resolve_link_target_lexical(link_path: &Path, raw_target: &Path) -> PathBuf {
    let cleaned = PathBuf::from(clean_link_target_display(raw_target));
    let joined = if cleaned.is_absolute() {
        cleaned
    } else if let Some(parent) = link_path.parent() {
        parent.join(cleaned)
    } else {
        cleaned
    };
    lexical_collapse_path(&joined)
}

pub(crate) fn is_broken_link_io_error(err: &std::io::Error) -> bool {
    if matches!(
        err.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
    ) {
        return true;
    }
    #[cfg(windows)]
    {
        // ERROR_FILE_NOT_FOUND (2), ERROR_PATH_NOT_FOUND (3),
        // ERROR_INVALID_NAME (123), ERROR_BAD_PATHNAME (161),
        // ERROR_DIRECTORY (267), ERROR_CANT_RESOLVE_FILENAME (1921),
        // ERROR_REPARSE_TAG_INVALID (4393).
        matches!(
            err.raw_os_error(),
            Some(2 | 3 | 123 | 161 | 267 | 1921 | 4393)
        )
    }
    #[cfg(unix)]
    {
        // ENOENT (2), ENOTDIR (20), ELOOP (40 on Linux, 62 on macOS).
        matches!(err.raw_os_error(), Some(2 | 20 | 40 | 62))
    }
    #[cfg(not(any(windows, unix)))]
    {
        false
    }
}

fn is_not_found_io_error(err: &std::io::Error) -> bool {
    if err.kind() == std::io::ErrorKind::NotFound {
        return true;
    }
    #[cfg(windows)]
    {
        matches!(err.raw_os_error(), Some(2 | 3))
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Outcome of walking a path from its root one component at a time without
/// ever issuing OS syscalls on a stopped WSL distribution or offline root
/// (`R2-05`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NonWakingPathStatus {
    /// Entry exists on disk and every traversed ancestor (plus the leaf when
    /// `follow_leaf == true`) was validated within `MAX_LINK_HOPS`.
    Resolved {
        resolved_path: PathBuf,
        entry_kind: sync_engine::EntryKind,
        is_dir: bool,
        first_leaf_link_target: Option<PathBuf>,
    },
    /// When `allow_missing_tail == true`: every existing ancestor was validated
    /// non-waking and `tail` does not exist on disk yet.
    MissingTail {
        existing_ancestor: PathBuf,
        tail: PathBuf,
    },
    /// Hit a stopped WSL distribution or offline root BEFORE any OS syscall on it.
    UnavailableOffline { reason: String },
    /// Missing entry/ancestor (when `allow_missing_tail == false`), dangling link,
    /// non-directory intermediate component, or invalid path component.
    Broken {
        first_leaf_link_target: Option<PathBuf>,
    },
    /// Exceeded `MAX_LINK_HOPS` (16) or detected a symlink/junction cycle.
    HopLimitOrLoop {
        first_leaf_link_target: Option<PathBuf>,
    },
    /// Other OS error on an accessible prefix (e.g. permission denied).
    IoError(String),
}

fn strip_ascii_prefix_ignore_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    debug_assert!(prefix.is_ascii());
    let bytes = s.as_bytes();
    let prefix_bytes = prefix.as_bytes();
    if bytes.len() >= prefix_bytes.len()
        && bytes[..prefix_bytes.len()].eq_ignore_ascii_case(prefix_bytes)
    {
        // Matching pure-ASCII bytes in valid UTF-8 guarantees `prefix_bytes.len()`
        // lies on a UTF-8 char boundary.
        Some(&s[prefix_bytes.len()..])
    } else {
        None
    }
}

/// Lexical check for ANY WSL path (running or stopped) without executing any
/// OS filesystem call: matches `\\wsl.localhost\<distro>...`,
/// `\\wsl$\<distro>...`, `\\?\UNC\wsl.localhost\...`, `\\?\UNC\wsl$\...`,
/// `//wsl.localhost/...`, `//wsl$/...`, and `/mnt/wsl/...` (`CODEX-W8-W2-7`).
pub fn is_any_wsl_path_lexical(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let normalized = trimmed.replace('\\', "/");
    let unprefixed = if let Some(rest) = strip_ascii_prefix_ignore_case(&normalized, "//?/unc/")
        .or_else(|| strip_ascii_prefix_ignore_case(&normalized, "//./unc/"))
    {
        format!("//{rest}")
    } else {
        normalized
    };

    if target_registry::is_wsl_unc_path(&unprefixed) {
        let distro = target_registry::wsl_distro_from_unc_path(&unprefixed)
            .unwrap_or_else(|| "wsl".to_string());
        return Some(format!(
            "WSL path for distribution '{distro}' is disallowed in local-only mode; pass `--wsl` to discover WSL targets"
        ));
    }

    if let Some(rest) = strip_ascii_prefix_ignore_case(&unprefixed, "/mnt/wsl") {
        if rest.is_empty() || rest.starts_with('/') {
            return Some(
                "WSL path '/mnt/wsl/...' is disallowed in local-only mode; pass `--wsl` to discover WSL targets"
                    .to_string(),
            );
        }
    }
    None
}

fn check_path_blocked_by_policy(raw: &str, local_only: bool) -> Option<String> {
    if local_only {
        if let Some(reason) = is_any_wsl_path_lexical(raw) {
            return Some(reason);
        }
    }
    is_offline_or_stopped_wsl_path(raw)
}

/// Walk `path` component-by-component from its root prefix with a shared total
/// budget of `MAX_LINK_HOPS` (16) symlink/junction expansions across all
/// ancestor and leaf hops (`R2-05`).
///
/// Guarantees:
/// - Never calls `symlink_metadata`, `read_link`, `entry_kind`, `metadata`, or
///   `canonicalize` on any stopped WSL path or simulated offline root (nor on
///   ANY WSL path when `local_only == true`).
/// - Only calls `symlink_metadata(&cur_plus_seg)` AFTER `cur` was already
///   verified to be a real, non-link, non-offline directory.
/// - Fails closed on offline roots, hop-budget exhaustion, cycles, and broken
///   ancestors.
pub(crate) fn resolve_path_non_waking(
    path: &Path,
    follow_leaf: bool,
    allow_missing_tail: bool,
) -> NonWakingPathStatus {
    resolve_path_non_waking_with_policy(path, follow_leaf, allow_missing_tail, false)
}

/// Lightweight no-follow attribute probe for `resolve_path_non_waking_with_policy`.
/// On Windows uses `GetFileAttributesExW` (no kernel handle open / AV filter
/// overhead) and only invokes `sync_engine::entry_kind` when
/// `FILE_ATTRIBUTE_REPARSE_POINT` is set.
#[cfg(windows)]
enum WindowsComponentProbe {
    Plain { is_dir: bool },
    LinkTarget(PathBuf),
    Leaf { kind: sync_engine::EntryKind, is_link: bool, is_dir: bool },
}

fn os_str_contains_nul(s: &std::ffi::OsStr) -> bool {
    if let Some(utf8) = s.to_str() {
        return utf8.as_bytes().contains(&0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        s.encode_wide().any(|u| u == 0)
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        s.as_bytes().contains(&0)
    }
    #[cfg(not(any(windows, unix)))]
    {
        false
    }
}

fn path_contains_interior_nul(path: &Path) -> bool {
    os_str_contains_nul(path.as_os_str())
}

#[cfg(windows)]
fn encode_windows_wide_checked(path: &Path) -> Option<Vec<u16>> {
    use std::os::windows::ffi::OsStrExt;
    let mut wide = Vec::new();
    for unit in path.as_os_str().encode_wide() {
        if unit == 0 {
            return None;
        }
        wide.push(unit);
    }
    wide.push(0);
    Some(wide)
}

#[cfg(windows)]
fn component_may_be_windows_short_name(seg: &std::ffi::OsStr) -> bool {
    if let Some(s) = seg.to_str() {
        let bytes = s.as_bytes();
        return bytes.contains(&b'~')
            && !bytes.contains(&0)
            && !bytes.contains(&b'*')
            && !bytes.contains(&b'?');
    }
    use std::os::windows::ffi::OsStrExt;
    let mut has_tilde = false;
    for unit in seg.encode_wide() {
        if unit == 0 || unit == b'*' as u16 || unit == b'?' as u16 {
            return false;
        }
        if unit == b'~' as u16 {
            has_tilde = true;
        }
    }
    has_tilde
}

/// Resolve the true long filename for a single local Windows path component
/// containing `'~'` (such as an NTFS 8.3 short name like `RUNNER~1`).
///
/// Queries the parent directory entry via `FindFirstFileW` without following
/// reparse points or opening a handle to the child.
#[cfg(windows)]
fn expand_windows_short_name_component(
    path: &Path,
    seg: &std::ffi::OsStr,
) -> Option<std::ffi::OsString> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{FindClose, FindFirstFileW, WIN32_FIND_DATAW};

    let wide = encode_windows_wide_checked(path)?;
    record_test_fs_access(path);
    let mut data: WIN32_FIND_DATAW = unsafe { std::mem::zeroed() };
    // SAFETY: `wide` is a valid NUL-terminated UTF-16 string with no interior
    // NULs outliving the call, and callers already rejected `*`/`?` wildcards
    // and WSL UNC paths.
    let handle = unsafe { FindFirstFileW(wide.as_ptr(), &mut data) };
    if handle == INVALID_HANDLE_VALUE {
        return None;
    }
    unsafe {
        FindClose(handle);
    }

    let len = data
        .cFileName
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(data.cFileName.len());
    if len == 0 {
        return None;
    }
    let long_name = std::ffi::OsString::from_wide(&data.cFileName[..len]);
    if long_name == "." || long_name == ".." || long_name == seg {
        return None;
    }
    Some(long_name)
}

#[cfg(windows)]
fn probe_windows_component_no_follow(
    path: &Path,
    is_last: bool,
) -> std::io::Result<WindowsComponentProbe> {
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileAttributesExW, GetFileExInfoStandard, WIN32_FILE_ATTRIBUTE_DATA,
    };
    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

    let wide = encode_windows_wide_checked(path).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "path contains an interior nul byte",
        )
    })?;
    let mut data: WIN32_FILE_ATTRIBUTE_DATA = unsafe { std::mem::zeroed() };
    let ok = unsafe {
        GetFileAttributesExW(
            wide.as_ptr(),
            GetFileExInfoStandard,
            &mut data as *mut _ as *mut _,
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    let attrs = data.dwFileAttributes;
    let is_reparse_attr = (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0;
    if !is_reparse_attr {
        let is_dir = (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0;
        return Ok(WindowsComponentProbe::Plain { is_dir });
    }
    if !is_last {
        // Intermediate reparse point: read the link target in one handle open
        // instead of opening twice (`entry_kind` + `read_link`). Non-link
        // reparse points (e.g. OneDrive cloud placeholders) fail `read_link`
        // and fall through to `entry_kind` classification.
        if let Ok(target) = std::fs::read_link(path) {
            return Ok(WindowsComponentProbe::LinkTarget(target));
        }
    }
    let kind = sync_engine::entry_kind(path)?;
    let is_link = matches!(
        kind,
        sync_engine::EntryKind::Symlink | sync_engine::EntryKind::Junction
    );
    let is_dir = !is_link && (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0;
    Ok(WindowsComponentProbe::Leaf {
        kind,
        is_link,
        is_dir,
    })
}

#[cfg(not(windows))]
fn probe_path_component_no_follow(path: &Path) -> std::io::Result<(sync_engine::EntryKind, bool, bool)> {
    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        Ok((sync_engine::EntryKind::Symlink, true, false))
    } else {
        Ok((sync_engine::EntryKind::Other, false, meta.file_type().is_dir()))
    }
}

/// Policy-aware non-waking path resolver (`CODEX-W8-W2-7`).
///
/// When `local_only == true`, rejects ANY WSL path (both running and stopped)
/// lexically BEFORE the first OS metadata call on the input path or any
/// symlink/junction hop destination.
pub(crate) fn resolve_path_non_waking_with_policy(
    path: &Path,
    follow_leaf: bool,
    allow_missing_tail: bool,
    local_only: bool,
) -> NonWakingPathStatus {
    resolve_path_non_waking_cached_ancestors(path, follow_leaf, allow_missing_tail, local_only, None)
}

#[derive(Debug, Clone)]
struct VerifiedNonLinkDir {
    dir_id: Option<PhysicalEntryId>,
    chain_ids: Vec<PhysicalEntryId>,
    chain_paths: Vec<PathBuf>,
    wsl_distros: Vec<String>,
    touches_wsl_mnt: bool,
    missing_stable_id: bool,
}

#[derive(Debug, Clone)]
struct VerifiedLinkTarget {
    target: PathBuf,
    chain_ids: Vec<PhysicalEntryId>,
    chain_paths: Vec<PathBuf>,
    wsl_distros: Vec<String>,
    touches_wsl_mnt: bool,
    missing_stable_id: bool,
}

#[cfg(windows)]
#[derive(Debug, Clone)]
struct VerifiedShortNameDir {
    long_path: PathBuf,
    chain_ids: Vec<PhysicalEntryId>,
    chain_paths: Vec<PathBuf>,
    wsl_distros: Vec<String>,
    touches_wsl_mnt: bool,
    missing_stable_id: bool,
}

/// Physical and lexical dependencies captured during a non-waking path walk so
/// `PhysicalPathCache` can evict every alias/descendant affected by a mutation
/// while preserving genuinely disjoint roots across live batches (`CODEX-SMD1J-2`,
/// `CODEX-SMD1J-4`, `AGY-SMD1J-1`).
#[derive(Debug, Clone, Default)]
struct PathWalkDeps {
    visited_paths: Vec<PathBuf>,
    ancestor_ids: Vec<PhysicalEntryId>,
    traversed_link_paths: Vec<PathBuf>,
    wsl_distros: Vec<String>,
    touches_wsl_mnt: bool,
    missing_stable_id: bool,
}

impl PathWalkDeps {
    fn push_path(&mut self, path: &Path) {
        if !path.as_os_str().is_empty() && !self.visited_paths.iter().any(|p| p == path) {
            self.visited_paths.push(path.to_path_buf());
        }
        self.record_wsl_path(path);
    }

    fn push_link_path(&mut self, path: &Path) {
        if !path.as_os_str().is_empty() && !self.traversed_link_paths.iter().any(|p| p == path) {
            self.traversed_link_paths.push(path.to_path_buf());
        }
        self.record_wsl_path(path);
    }

    fn push_id(&mut self, id: Option<PhysicalEntryId>) {
        match id {
            Some(id) => {
                if !self.ancestor_ids.contains(&id) {
                    self.ancestor_ids.push(id);
                }
            }
            None => self.missing_stable_id = true,
        }
    }

    fn push_existing_ids(&mut self, ids: &[PhysicalEntryId]) {
        for &id in ids {
            if !self.ancestor_ids.contains(&id) {
                self.ancestor_ids.push(id);
            }
        }
    }

    fn record_wsl_path(&mut self, path: &Path) {
        let raw = path.to_string_lossy();
        if let Some(distro) = target_registry::wsl_distro_from_unc_path(&raw) {
            let lower = distro.to_ascii_lowercase();
            if !self.wsl_distros.contains(&lower) {
                self.wsl_distros.push(lower);
            }
            if is_wsl_mnt_path(path) {
                self.touches_wsl_mnt = true;
            }
        }
    }

    fn merge_distros(&mut self, distros: &[String], touches_wsl_mnt: bool) {
        for d in distros {
            if !self.wsl_distros.contains(d) {
                self.wsl_distros.push(d.clone());
            }
        }
        if touches_wsl_mnt {
            self.touches_wsl_mnt = true;
        }
    }
}

/// Caller-scoped cache of already-verified ancestor directories and intermediate
/// symlink/junction expansions within a single read-only evaluation pass
/// (`CODEX-W8-W2-18`). Avoids re-probing `/var` (macOS) or aliased home
/// junctions across multiple roots of the same surface.
#[derive(Default)]
pub(crate) struct VerifiedAncestorCache {
    non_link_dirs: HashMap<PathBuf, VerifiedNonLinkDir>,
    link_targets: HashMap<PathBuf, VerifiedLinkTarget>,
    #[cfg(windows)]
    short_name_dirs: HashMap<PathBuf, VerifiedShortNameDir>,
}

/// Same as [`resolve_path_non_waking_with_policy`], optionally reusing a
/// caller-scoped [`VerifiedAncestorCache`] within a single evaluation pass
/// (`CODEX-W8-W2-18`).
pub(crate) fn resolve_path_non_waking_cached_ancestors(
    path: &Path,
    follow_leaf: bool,
    allow_missing_tail: bool,
    local_only: bool,
    verified_ancestors: Option<&mut VerifiedAncestorCache>,
) -> NonWakingPathStatus {
    resolve_path_non_waking_cached_ancestors_inner(
        path,
        follow_leaf,
        allow_missing_tail,
        local_only,
        verified_ancestors,
        None,
    )
}

fn resolve_path_non_waking_cached_ancestors_with_deps(
    path: &Path,
    follow_leaf: bool,
    allow_missing_tail: bool,
    local_only: bool,
    verified_ancestors: Option<&mut VerifiedAncestorCache>,
) -> (NonWakingPathStatus, PathWalkDeps) {
    let mut deps = PathWalkDeps::default();
    let status = resolve_path_non_waking_cached_ancestors_inner(
        path,
        follow_leaf,
        allow_missing_tail,
        local_only,
        verified_ancestors,
        Some(&mut deps),
    );
    (status, deps)
}

fn resolve_path_non_waking_cached_ancestors_inner(
    path: &Path,
    follow_leaf: bool,
    allow_missing_tail: bool,
    local_only: bool,
    mut verified_ancestors: Option<&mut VerifiedAncestorCache>,
    mut deps_out: Option<&mut PathWalkDeps>,
) -> NonWakingPathStatus {
    let track_deps = deps_out.is_some();
    if let Some(deps) = deps_out.as_deref_mut() {
        deps.record_wsl_path(path);
    }
    if path_contains_interior_nul(path) {
        return NonWakingPathStatus::IoError(
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "path contains an interior nul byte",
            )
            .to_string(),
        );
    }
    let initial_str = path.to_string_lossy();
    if let Some(reason) = check_path_blocked_by_policy(&initial_str, local_only) {
        return NonWakingPathStatus::UnavailableOffline { reason };
    }

    let mut current = path.to_path_buf();
    let mut hops_used: usize = 0;
    let mut visited_expansions: HashSet<String> = HashSet::new();
    let mut first_leaf_link_target: Option<PathBuf> = None;

    loop {
        if let Some(deps) = deps_out.as_deref_mut() {
            deps.record_wsl_path(&current);
        }
        if path_contains_interior_nul(&current) {
            return NonWakingPathStatus::IoError(
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "path contains an interior nul byte",
                )
                .to_string(),
            );
        }
        let current_str = current.to_string_lossy();
        if let Some(reason) = check_path_blocked_by_policy(&current_str, local_only) {
            return NonWakingPathStatus::UnavailableOffline { reason };
        }

        let components: Vec<Component<'_>> = current.components().collect();
        let last_normal_idx = components
            .iter()
            .rposition(|c| matches!(c, Component::Normal(_)));

        let Some(last_normal_idx) = last_normal_idx else {
            // Root-only path (e.g. `/` or `C:\` or `\\server\share`).
            record_test_fs_access(&current);
            return match std::fs::symlink_metadata(&current) {
                Ok(meta) => {
                    let kind = sync_engine::entry_kind(&current)
                        .unwrap_or(sync_engine::EntryKind::Other);
                    let is_dir =
                        kind == sync_engine::EntryKind::Other && meta.file_type().is_dir();
                    if let Some(deps) = deps_out.as_deref_mut() {
                        deps.push_path(&current);
                        deps.push_id(physical_entry_file_id_validated(&current));
                    }
                    NonWakingPathStatus::Resolved {
                        resolved_path: current,
                        entry_kind: kind,
                        is_dir,
                        first_leaf_link_target,
                    }
                }
                Err(err) if is_broken_link_io_error(&err) => NonWakingPathStatus::Broken {
                    first_leaf_link_target,
                },
                Err(err) => NonWakingPathStatus::IoError(err.to_string()),
            };
        };

        let mut resolved = PathBuf::new();
        let mut expanded_next: Option<PathBuf> = None;
        let mut iter_chain_ids: Vec<PhysicalEntryId> = Vec::new();
        let mut iter_chain_paths: Vec<PathBuf> = Vec::new();
        let mut iter_wsl_distros: Vec<String> = Vec::new();
        let mut iter_touches_wsl_mnt = false;
        let mut iter_missing_stable_id = false;

        for (idx, comp) in components.iter().enumerate() {
            match comp {
                Component::Prefix(_) | Component::RootDir => {
                    resolved.push(comp);
                }
                Component::CurDir => {}
                Component::ParentDir => {
                    if !resolved.pop() {
                        resolved.push(comp);
                    }
                }
                Component::Normal(seg) => {
                    let prev_dir = resolved.clone();
                    resolved.push(seg);

                    let resolved_str = resolved.to_string_lossy();
                    if let Some(reason) = check_path_blocked_by_policy(&resolved_str, local_only) {
                        return NonWakingPathStatus::UnavailableOffline { reason };
                    }

                    let is_last = idx == last_normal_idx
                        && components[idx + 1..]
                            .iter()
                            .all(|c| matches!(c, Component::CurDir));

                    if !is_last {
                        if let Some(ref cache) = verified_ancestors {
                            if let Some(cached_dir) = cache.non_link_dirs.get(&resolved) {
                                if !track_deps || cached_dir.dir_id.is_some() || cached_dir.missing_stable_id {
                                    if let Some(deps) = deps_out.as_deref_mut() {
                                        for p in &cached_dir.chain_paths {
                                            deps.push_path(p);
                                        }
                                        deps.push_path(&resolved);
                                        deps.push_existing_ids(&cached_dir.chain_ids);
                                        deps.merge_distros(
                                            &cached_dir.wsl_distros,
                                            cached_dir.touches_wsl_mnt,
                                        );
                                        if cached_dir.missing_stable_id {
                                            deps.missing_stable_id = true;
                                        }
                                        for &id in &cached_dir.chain_ids {
                                            if !iter_chain_ids.contains(&id) {
                                                iter_chain_ids.push(id);
                                            }
                                        }
                                        for p in &cached_dir.chain_paths {
                                            if !iter_chain_paths.iter().any(|existing| existing == p) {
                                                iter_chain_paths.push(p.clone());
                                            }
                                        }
                                        for d in &cached_dir.wsl_distros {
                                            if !iter_wsl_distros.contains(d) {
                                                iter_wsl_distros.push(d.clone());
                                            }
                                        }
                                        iter_touches_wsl_mnt |= cached_dir.touches_wsl_mnt;
                                        iter_missing_stable_id |= cached_dir.missing_stable_id;
                                    }
                                    continue;
                                }
                            }
                            #[cfg(windows)]
                            if let Some(cached_short) = cache.short_name_dirs.get(&resolved) {
                                let expanded_str = cached_short.long_path.to_string_lossy();
                                if let Some(reason) =
                                    check_path_blocked_by_policy(&expanded_str, local_only)
                                {
                                    return NonWakingPathStatus::UnavailableOffline { reason };
                                }
                                if let Some(deps) = deps_out.as_deref_mut() {
                                    deps.push_path(&resolved);
                                    for p in &cached_short.chain_paths {
                                        deps.push_path(p);
                                    }
                                    deps.push_path(&cached_short.long_path);
                                    deps.push_existing_ids(&cached_short.chain_ids);
                                    deps.merge_distros(
                                        &cached_short.wsl_distros,
                                        cached_short.touches_wsl_mnt,
                                    );
                                    if cached_short.missing_stable_id {
                                        deps.missing_stable_id = true;
                                    }
                                    for &id in &cached_short.chain_ids {
                                        if !iter_chain_ids.contains(&id) {
                                            iter_chain_ids.push(id);
                                        }
                                    }
                                    for p in &cached_short.chain_paths {
                                        if !iter_chain_paths.iter().any(|existing| existing == p) {
                                            iter_chain_paths.push(p.clone());
                                        }
                                    }
                                    for d in &cached_short.wsl_distros {
                                        if !iter_wsl_distros.contains(d) {
                                            iter_wsl_distros.push(d.clone());
                                        }
                                    }
                                    iter_touches_wsl_mnt |= cached_short.touches_wsl_mnt;
                                    iter_missing_stable_id |= cached_short.missing_stable_id;
                                }
                                resolved = cached_short.long_path.clone();
                                continue;
                            }
                            if let Some(cached_link) = cache.link_targets.get(&resolved) {
                                let mut tail = PathBuf::new();
                                for tail_comp in &components[idx + 1..] {
                                    tail.push(tail_comp);
                                }
                                let visit_key = format!(
                                    "{}\0{}",
                                    target_registry::normalize_platform_dir_key(&resolved_str),
                                    tail.to_string_lossy()
                                );
                                hops_used += 1;
                                if hops_used > MAX_LINK_HOPS || !visited_expansions.insert(visit_key)
                                {
                                    return NonWakingPathStatus::HopLimitOrLoop {
                                        first_leaf_link_target,
                                    };
                                }
                                if let Some(deps) = deps_out.as_deref_mut() {
                                    for p in &cached_link.chain_paths {
                                        deps.push_path(p);
                                    }
                                    deps.push_link_path(&resolved);
                                    deps.push_link_path(&cached_link.target);
                                    deps.push_existing_ids(&cached_link.chain_ids);
                                    deps.merge_distros(
                                        &cached_link.wsl_distros,
                                        cached_link.touches_wsl_mnt,
                                    );
                                    if cached_link.missing_stable_id {
                                        deps.missing_stable_id = true;
                                    }
                                }
                                let mut rebuilt = cached_link.target.clone();
                                rebuilt.push(&tail);
                                if let Some(reason) = check_path_blocked_by_policy(
                                    &rebuilt.to_string_lossy(),
                                    local_only,
                                ) {
                                    return NonWakingPathStatus::UnavailableOffline { reason };
                                }
                                expanded_next = Some(rebuilt);
                                break;
                            }
                        }
                    }

                    drop(resolved_str);
                    record_test_fs_access(&resolved);
                    #[cfg(windows)]
                    let (kind, is_reparse, entry_is_dir, preloaded_link_target) =
                        match probe_windows_component_no_follow(&resolved, is_last) {
                            Ok(WindowsComponentProbe::Plain { is_dir }) => {
                                (sync_engine::EntryKind::Other, false, is_dir, None)
                            }
                            Ok(WindowsComponentProbe::LinkTarget(target)) => {
                                (sync_engine::EntryKind::Symlink, true, false, Some(target))
                            }
                            Ok(WindowsComponentProbe::Leaf {
                                kind,
                                is_link,
                                is_dir,
                            }) => (kind, is_link, is_dir, None),
                            Err(err) if is_not_found_io_error(&err) => {
                                if allow_missing_tail && first_leaf_link_target.is_none() {
                                    let mut tail = PathBuf::new();
                                    for tail_comp in &components[idx..] {
                                        if !matches!(tail_comp, Component::CurDir) {
                                            tail.push(tail_comp);
                                        }
                                    }
                                    return NonWakingPathStatus::MissingTail {
                                        existing_ancestor: prev_dir,
                                        tail,
                                    };
                                }
                                return NonWakingPathStatus::Broken {
                                    first_leaf_link_target,
                                };
                            }
                            Err(err) if is_broken_link_io_error(&err) => {
                                return NonWakingPathStatus::Broken {
                                    first_leaf_link_target,
                                };
                            }
                            Err(err) => return NonWakingPathStatus::IoError(err.to_string()),
                        };
                    #[cfg(not(windows))]
                    let (kind, is_reparse, entry_is_dir, preloaded_link_target): (
                        sync_engine::EntryKind,
                        bool,
                        bool,
                        Option<PathBuf>,
                    ) = match probe_path_component_no_follow(&resolved) {
                        Ok((kind, is_reparse, is_dir)) => (kind, is_reparse, is_dir, None),
                        Err(err) if is_not_found_io_error(&err) => {
                            if allow_missing_tail && first_leaf_link_target.is_none() {
                                let mut tail = PathBuf::new();
                                for tail_comp in &components[idx..] {
                                    if !matches!(tail_comp, Component::CurDir) {
                                        tail.push(tail_comp);
                                    }
                                }
                                return NonWakingPathStatus::MissingTail {
                                    existing_ancestor: prev_dir,
                                    tail,
                                };
                            }
                            return NonWakingPathStatus::Broken {
                                first_leaf_link_target,
                            };
                        }
                        Err(err) if is_broken_link_io_error(&err) => {
                            return NonWakingPathStatus::Broken {
                                first_leaf_link_target,
                            };
                        }
                        Err(err) => return NonWakingPathStatus::IoError(err.to_string()),
                    };

                    #[cfg(windows)]
                    let mut raw_short_resolved: Option<PathBuf> = None;
                    #[cfg(windows)]
                    if component_may_be_windows_short_name(seg) {
                        let is_wsl = {
                            let resolved_lossy = resolved.to_string_lossy();
                            target_registry::is_wsl_unc_path(&resolved_lossy)
                                || is_any_wsl_path_lexical(&resolved_lossy).is_some()
                        };
                        if !is_wsl {
                            if let Some(long_name) =
                                expand_windows_short_name_component(&resolved, seg)
                            {
                                let expanded = prev_dir.join(long_name);
                                if let Some(reason) = check_path_blocked_by_policy(
                                    &expanded.to_string_lossy(),
                                    local_only,
                                ) {
                                    return NonWakingPathStatus::UnavailableOffline { reason };
                                }
                                raw_short_resolved =
                                    Some(std::mem::replace(&mut resolved, expanded));
                            }
                        }
                    }
                    let resolved_str = resolved.to_string_lossy();

                    if !is_last {
                        if is_reparse {
                            let mut tail = PathBuf::new();
                            for tail_comp in &components[idx + 1..] {
                                tail.push(tail_comp);
                            }
                            let visit_key = format!(
                                "{}\0{}",
                                target_registry::normalize_platform_dir_key(&resolved_str),
                                tail.to_string_lossy()
                            );
                            hops_used += 1;
                            if hops_used > MAX_LINK_HOPS || !visited_expansions.insert(visit_key) {
                                return NonWakingPathStatus::HopLimitOrLoop {
                                    first_leaf_link_target,
                                };
                            }
                            let raw_target = match preloaded_link_target {
                                Some(t) => t,
                                None => {
                                    record_test_fs_access(&resolved);
                                    match std::fs::read_link(&resolved) {
                                        Ok(t) => t,
                                        Err(err) if is_broken_link_io_error(&err) => {
                                            return NonWakingPathStatus::Broken {
                                                first_leaf_link_target,
                                            };
                                        }
                                        Err(err) => {
                                            return NonWakingPathStatus::IoError(err.to_string());
                                        }
                                    }
                                }
                            };
                            let raw_str = raw_target.to_string_lossy();
                            if let Some(reason) = check_path_blocked_by_policy(&raw_str, local_only)
                            {
                                return NonWakingPathStatus::UnavailableOffline { reason };
                            }
                            let clean_raw = clean_link_target_display(&raw_target);
                            if let Some(reason) =
                                check_path_blocked_by_policy(&clean_raw, local_only)
                            {
                                return NonWakingPathStatus::UnavailableOffline { reason };
                            }
                            let mut rebuilt = resolve_link_target_lexical(&resolved, &raw_target);
                            if let Some(reason) = check_path_blocked_by_policy(
                                &rebuilt.to_string_lossy(),
                                local_only,
                            ) {
                                return NonWakingPathStatus::UnavailableOffline { reason };
                            }

                            let link_id = if track_deps {
                                physical_entry_file_id_validated(&resolved)
                            } else {
                                None
                            };
                            if track_deps {
                                match link_id {
                                    Some(id) => {
                                        if !iter_chain_ids.contains(&id) {
                                            iter_chain_ids.push(id);
                                        }
                                    }
                                    None => iter_missing_stable_id = true,
                                }
                                if !iter_chain_paths.iter().any(|p| p == &resolved) {
                                    iter_chain_paths.push(resolved.clone());
                                }
                                #[cfg(windows)]
                                if let Some(ref raw_short) = raw_short_resolved {
                                    if !iter_chain_paths.iter().any(|p| p == raw_short) {
                                        iter_chain_paths.push(raw_short.clone());
                                    }
                                }
                                for p in [&resolved, &rebuilt] {
                                    if let Some(d) = target_registry::wsl_distro_from_unc_path(
                                        &p.to_string_lossy(),
                                    ) {
                                        let lower = d.to_ascii_lowercase();
                                        if !iter_wsl_distros.contains(&lower) {
                                            iter_wsl_distros.push(lower);
                                        }
                                        if is_wsl_mnt_path(p) {
                                            iter_touches_wsl_mnt = true;
                                        }
                                    }
                                }
                                if let Some(deps) = deps_out.as_deref_mut() {
                                    deps.push_link_path(&resolved);
                                    #[cfg(windows)]
                                    if let Some(ref raw_short) = raw_short_resolved {
                                        deps.push_link_path(raw_short);
                                    }
                                    deps.push_link_path(&rebuilt);
                                    deps.push_existing_ids(&iter_chain_ids);
                                    deps.merge_distros(&iter_wsl_distros, iter_touches_wsl_mnt);
                                    if iter_missing_stable_id {
                                        deps.missing_stable_id = true;
                                    }
                                }
                            }

                            if let Some(ref mut cache) = verified_ancestors {
                                let link_entry = VerifiedLinkTarget {
                                    target: rebuilt.clone(),
                                    chain_ids: iter_chain_ids.clone(),
                                    chain_paths: iter_chain_paths.clone(),
                                    wsl_distros: iter_wsl_distros.clone(),
                                    touches_wsl_mnt: iter_touches_wsl_mnt,
                                    missing_stable_id: iter_missing_stable_id,
                                };
                                cache.link_targets.insert(resolved.clone(), link_entry.clone());
                                #[cfg(windows)]
                                if let Some(raw_short) = raw_short_resolved.take() {
                                    cache.link_targets.insert(raw_short, link_entry);
                                }
                            }
                            rebuilt.push(&tail);
                            if let Some(reason) = check_path_blocked_by_policy(
                                &rebuilt.to_string_lossy(),
                                local_only,
                            ) {
                                return NonWakingPathStatus::UnavailableOffline { reason };
                            }
                            expanded_next = Some(rebuilt);
                            break;
                        }

                        if !entry_is_dir {
                            return NonWakingPathStatus::Broken {
                                first_leaf_link_target,
                            };
                        }
                        let dir_id = if track_deps {
                            physical_entry_file_id_validated(&resolved)
                        } else {
                            None
                        };
                        if track_deps {
                            match dir_id {
                                Some(id) => {
                                    if !iter_chain_ids.contains(&id) {
                                        iter_chain_ids.push(id);
                                    }
                                }
                                None => iter_missing_stable_id = true,
                            }
                            if !iter_chain_paths.iter().any(|p| p == &resolved) {
                                iter_chain_paths.push(resolved.clone());
                            }
                            #[cfg(windows)]
                            if let Some(ref raw_short) = raw_short_resolved {
                                if !iter_chain_paths.iter().any(|p| p == raw_short) {
                                    iter_chain_paths.push(raw_short.clone());
                                }
                            }
                            if let Some(d) = target_registry::wsl_distro_from_unc_path(&resolved_str)
                            {
                                let lower = d.to_ascii_lowercase();
                                if !iter_wsl_distros.contains(&lower) {
                                    iter_wsl_distros.push(lower);
                                }
                                if is_wsl_mnt_path(&resolved) {
                                    iter_touches_wsl_mnt = true;
                                }
                            }
                            if let Some(deps) = deps_out.as_deref_mut() {
                                deps.push_path(&resolved);
                                #[cfg(windows)]
                                if let Some(ref raw_short) = raw_short_resolved {
                                    deps.push_path(raw_short);
                                }
                                deps.push_existing_ids(&iter_chain_ids);
                                deps.merge_distros(&iter_wsl_distros, iter_touches_wsl_mnt);
                                if iter_missing_stable_id {
                                    deps.missing_stable_id = true;
                                }
                            }
                        }
                        if let Some(ref mut cache) = verified_ancestors {
                            cache.non_link_dirs.insert(
                                resolved.clone(),
                                VerifiedNonLinkDir {
                                    dir_id,
                                    chain_ids: iter_chain_ids.clone(),
                                    chain_paths: iter_chain_paths.clone(),
                                    wsl_distros: iter_wsl_distros.clone(),
                                    touches_wsl_mnt: iter_touches_wsl_mnt,
                                    missing_stable_id: iter_missing_stable_id,
                                },
                            );
                            #[cfg(windows)]
                            if let Some(raw_short) = raw_short_resolved.take() {
                                cache.short_name_dirs.insert(
                                    raw_short,
                                    VerifiedShortNameDir {
                                        long_path: resolved.clone(),
                                        chain_ids: iter_chain_ids.clone(),
                                        chain_paths: iter_chain_paths.clone(),
                                        wsl_distros: iter_wsl_distros.clone(),
                                        touches_wsl_mnt: iter_touches_wsl_mnt,
                                        missing_stable_id: iter_missing_stable_id,
                                    },
                                );
                            }
                        }
                    } else if is_reparse && follow_leaf {
                        record_test_fs_access(&resolved);
                        let raw_target = match std::fs::read_link(&resolved) {
                            Ok(t) => t,
                            Err(err) if is_broken_link_io_error(&err) => {
                                return NonWakingPathStatus::Broken {
                                    first_leaf_link_target,
                                };
                            }
                            Err(err) => return NonWakingPathStatus::IoError(err.to_string()),
                        };
                        if first_leaf_link_target.is_none() {
                            first_leaf_link_target = Some(raw_target.clone());
                        }
                        let raw_str = raw_target.to_string_lossy();
                        if let Some(reason) = check_path_blocked_by_policy(&raw_str, local_only) {
                            return NonWakingPathStatus::UnavailableOffline { reason };
                        }
                        let clean_raw = clean_link_target_display(&raw_target);
                        if let Some(reason) = check_path_blocked_by_policy(&clean_raw, local_only) {
                            return NonWakingPathStatus::UnavailableOffline { reason };
                        }
                        let visit_key = format!(
                            "leaf\0{}",
                            target_registry::normalize_platform_dir_key(&resolved_str)
                        );
                        hops_used += 1;
                        if hops_used > MAX_LINK_HOPS || !visited_expansions.insert(visit_key) {
                            return NonWakingPathStatus::HopLimitOrLoop {
                                first_leaf_link_target,
                            };
                        }
                        let rebuilt = resolve_link_target_lexical(&resolved, &raw_target);
                        if let Some(deps) = deps_out.as_deref_mut() {
                            deps.push_link_path(&resolved);
                            #[cfg(windows)]
                            if let Some(ref raw_short) = raw_short_resolved {
                                deps.push_link_path(raw_short);
                            }
                            deps.push_link_path(&rebuilt);
                            deps.push_id(physical_entry_file_id_validated(&resolved));
                        }
                        if let Some(reason) = check_path_blocked_by_policy(
                            &rebuilt.to_string_lossy(),
                            local_only,
                        ) {
                            return NonWakingPathStatus::UnavailableOffline { reason };
                        }
                        expanded_next = Some(rebuilt);
                        break;
                    } else {
                        let effective_kind = if is_reparse {
                            match kind {
                                sync_engine::EntryKind::Junction => {
                                    sync_engine::EntryKind::Junction
                                }
                                _ => sync_engine::EntryKind::Symlink,
                            }
                        } else {
                            sync_engine::EntryKind::Other
                        };
                        let is_dir = effective_kind == sync_engine::EntryKind::Other
                            && entry_is_dir;
                        return NonWakingPathStatus::Resolved {
                            resolved_path: resolved,
                            entry_kind: effective_kind,
                            is_dir,
                            first_leaf_link_target,
                        };
                    }
                }
            }
        }

        match expanded_next {
            Some(next) => current = next,
            None => {
                // Path ended with trailing `..` after normal components.
                record_test_fs_access(&resolved);
                return match std::fs::symlink_metadata(&resolved) {
                    Ok(meta) => {
                        let kind = sync_engine::entry_kind(&resolved)
                            .unwrap_or(sync_engine::EntryKind::Other);
                        let is_dir =
                            kind == sync_engine::EntryKind::Other && meta.file_type().is_dir();
                        NonWakingPathStatus::Resolved {
                            resolved_path: resolved,
                            entry_kind: kind,
                            is_dir,
                            first_leaf_link_target,
                        }
                    }
                    Err(err) if is_broken_link_io_error(&err) => NonWakingPathStatus::Broken {
                        first_leaf_link_target,
                    },
                    Err(err) => NonWakingPathStatus::IoError(err.to_string()),
                };
            }
        }
    }
}

/// Non-waking directory-entry inspection result for guarded traversal (`AGY-W8-W1-4`,
/// `CODEX-W8-W1-10`, `R2-05`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SafeEntryResolution {
    /// Real directory on disk (not a symlink or Windows junction), with every
    /// ancestor verified free of offline/stopped WSL links.
    RealDir,
    /// Symlink or junction whose entire ancestor + leaf link chain (<= `MAX_LINK_HOPS`)
    /// was verified free of stopped WSL / offline roots and resolved to an existing directory.
    SafeLinkToDir { resolved: PathBuf },
    /// Non-directory, absent, dangling link, cycle, over-budget, or points into a
    /// stopped WSL distro / offline root.
    Skip,
}

/// Returns `true` when `path` itself or any ancestor/symlink/junction hop
/// reachable from `path` points into a stopped WSL distribution or offline root,
/// OR cannot be safely validated within `MAX_LINK_HOPS` (fail-closed, `R2-05`).
#[cfg(test)]
pub(crate) fn path_points_into_stopped_wsl(path: &Path) -> bool {
    matches!(
        resolve_path_non_waking(path, true, true),
        NonWakingPathStatus::UnavailableOffline { .. }
            | NonWakingPathStatus::HopLimitOrLoop { .. }
    )
}

/// Canonicalize `path` ONLY after verifying component-by-component that it
/// resolves to an accessible, non-offline directory within `MAX_LINK_HOPS` (`R2-05`).
pub(crate) fn canonicalize_dir_non_waking(path: &Path) -> Option<PathBuf> {
    match resolve_path_non_waking(path, true, false) {
        NonWakingPathStatus::Resolved {
            resolved_path,
            is_dir: true,
            ..
        } => {
            record_test_fs_access(&resolved_path);
            dunce::canonicalize(&resolved_path).ok().or(Some(resolved_path))
        }
        _ => None,
    }
}

/// Canonicalize `path` ONLY after verifying component-by-component that it
/// resolves to any accessible, non-offline entry within `MAX_LINK_HOPS` (`R2-05`).
pub(crate) fn canonicalize_existing_non_waking(path: &Path) -> Option<PathBuf> {
    match resolve_path_non_waking(path, true, false) {
        NonWakingPathStatus::Resolved { resolved_path, .. } => {
            record_test_fs_access(&resolved_path);
            dunce::canonicalize(&resolved_path).ok().or(Some(resolved_path))
        }
        _ => None,
    }
}

/// Inspect a directory entry component-by-component without calling `metadata()`
/// or `is_dir()` on any stopped WSL / offline path (`AGY-W8-W1-4`, `CODEX-W8-W1-10`,
/// `R2-05`).
pub(crate) fn inspect_dir_entry_non_waking(path: &Path) -> SafeEntryResolution {
    match resolve_path_non_waking(path, false, false) {
        NonWakingPathStatus::Resolved {
            resolved_path,
            entry_kind,
            is_dir,
            ..
        } => {
            if entry_kind == sync_engine::EntryKind::Other {
                if is_dir {
                    SafeEntryResolution::RealDir
                } else {
                    SafeEntryResolution::Skip
                }
            } else {
                match resolve_path_non_waking(&resolved_path, true, false) {
                    NonWakingPathStatus::Resolved {
                        resolved_path: target,
                        is_dir: true,
                        ..
                    } => SafeEntryResolution::SafeLinkToDir { resolved: target },
                    _ => SafeEntryResolution::Skip,
                }
            }
        }
        _ => SafeEntryResolution::Skip,
    }
}

/// Normalize a directory path for physical root comparisons without waking
/// stopped WSL distros (`//wsl$/` and `//wsl.localhost/` map to one key, and
/// WSL distro names fold ASCII-lowercase while preserving Linux subpath case).
pub(crate) fn canonical_wsl_or_local_dir_key(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if target_registry::is_wsl_unc_path(trimmed) {
        return canonical_wsl_lexical_key(trimmed);
    }
    if let Some(canon) = canonicalize_dir_non_waking(Path::new(trimmed)) {
        return target_registry::normalize_platform_dir_key(&canon.to_string_lossy());
    }
    target_registry::normalize_platform_dir_key(trimmed)
}

pub fn canonical_wsl_lexical_key(raw: &str) -> String {
    let norm = target_registry::normalize_platform_dir_key(raw);
    let rest = norm
        .strip_prefix("//wsl.localhost/")
        .or_else(|| norm.strip_prefix("//wsl$/"));
    let Some(rest) = rest else {
        return norm;
    };
    let mut parts = rest.splitn(2, '/');
    let distro = parts.next().unwrap_or("").to_ascii_lowercase();
    match parts.next() {
        Some(tail) if !tail.is_empty() => format!("//wsl.localhost/{distro}/{tail}"),
        _ => format!("//wsl.localhost/{distro}"),
    }
}

// ── Volume-aware physical directory-entry & root identity (`R2-07`) ──

#[cfg(windows)]
fn windows_handle_file_info_no_follow(
    path: &Path,
) -> Option<windows_sys::Win32::Storage::FileSystem::BY_HANDLE_FILE_INFORMATION> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE,
        FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };

    let wide = encode_windows_wide_checked(path)?;
    record_test_fs_access(path);
    // SAFETY: `wide` is a valid NUL-terminated UTF-16 path with no interior NULs
    // that outlives `CreateFileW`. Passing `dwDesiredAccess = 0` opens a
    // metadata-only handle without requiring read/write permissions, and
    // `FILE_FLAG_OPEN_REPARSE_POINT` inspects the link entry itself rather than
    // its pointee.
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return None;
    }
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    let ok = unsafe { GetFileInformationByHandle(handle, &mut info) };
    unsafe {
        CloseHandle(handle);
    }
    if ok == 0 {
        return None;
    }
    Some(info)
}

#[cfg(windows)]
fn windows_physical_id_from_handle_info(
    info: &windows_sys::Win32::Storage::FileSystem::BY_HANDLE_FILE_INFORMATION,
) -> Option<PhysicalEntryId> {
    let volume = u64::from(info.dwVolumeSerialNumber);
    let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    if volume == 0 && index == 0 {
        return None;
    }
    Some((volume, index))
}

/// Return the OS-level `(volume/device, file_index/inode)` of an already-validated
/// directory entry WITHOUT following a leaf symlink or Windows junction (`R2-07`).
#[cfg(windows)]
fn physical_entry_file_id_validated(path: &Path) -> Option<(u64, u64)> {
    let info = windows_handle_file_info_no_follow(path)?;
    windows_physical_id_from_handle_info(&info)
}

#[cfg(unix)]
fn physical_entry_file_id_validated(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    record_test_fs_access(path);
    let meta = std::fs::symlink_metadata(path).ok()?;
    Some((meta.dev(), meta.ino()))
}

#[cfg(not(any(windows, unix)))]
fn physical_entry_file_id_validated(_path: &Path) -> Option<(u64, u64)> {
    None
}

/// OS-level physical file/directory-entry identity (`(volume_serial, file_index)`
/// on Windows via `FILE_FLAG_OPEN_REPARSE_POINT`; `(dev, ino)` on Unix via
/// `symlink_metadata`). Never follows a leaf symlink or Windows junction.
pub type PhysicalEntryId = (u64, u64);

/// Deterministically serialize a [`PhysicalEntryId`] for persisted scan-time
/// broken-link identity verification (`CODEX-W8-W2-2`).
pub fn format_physical_entry_id(id: PhysicalEntryId) -> String {
    #[cfg(windows)]
    {
        format!("win:{:016x}:{:016x}", id.0, id.1)
    }
    #[cfg(unix)]
    {
        format!("unix:{:016x}:{:016x}", id.0, id.1)
    }
    #[cfg(not(any(windows, unix)))]
    {
        format!("phys:{:016x}:{:016x}", id.0, id.1)
    }
}

/// Compute the OS-level [`PhysicalEntryId`] directly from an already-opened
/// [`std::fs::File`] handle without re-querying any filesystem pathname
/// (`CODEX-W10-W1-6`, `CODEX-W10-W1-1`).
pub(crate) fn physical_entry_id_from_file(file: &std::fs::File) -> Option<PhysicalEntryId> {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
        };

        let handle = file.as_raw_handle() as _;
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: `handle` is borrowed from a live `std::fs::File` and `info`
        // is a properly aligned stack buffer valid for the duration of the call.
        let ok = unsafe { GetFileInformationByHandle(handle, &mut info) };
        if ok == 0 {
            return None;
        }
        let volume = u64::from(info.dwVolumeSerialNumber);
        let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
        if volume == 0 && index == 0 {
            return None;
        }
        Some((volume, index))
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = file.metadata().ok()?;
        Some((meta.dev(), meta.ino()))
    }

    #[cfg(not(any(windows, unix)))]
    {
        let _ = file;
        None
    }
}

/// Compute the OS-level [`PhysicalEntryId`] for an already-validated path
/// without following a leaf symlink or Windows junction.
pub(crate) fn physical_entry_id_no_follow(path: &Path) -> Option<PhysicalEntryId> {
    let raw = path.to_string_lossy();
    if raw.trim().is_empty() || is_offline_or_stopped_wsl_path(&raw).is_some() {
        return None;
    }
    physical_entry_file_id_validated(path)
}

/// Single-observation physical identity + rename-invariant leaf fingerprint
/// (plus raw symlink target when obtained from the exact same OS descriptor,
/// such as Linux `O_PATH` + `readlinkat`) for an already-validated broken-link
/// leaf without following it (`CODEX-SMA9M-1`, `CODEX-SMA9M-2`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BrokenLinkLeafObservation {
    pub physical_id: PhysicalEntryId,
    pub leaf_fingerprint: String,
    pub raw_link_target: Option<PathBuf>,
}

impl BrokenLinkLeafObservation {
    pub(crate) fn same_leaf(&self, other: &Self) -> bool {
        self.physical_id == other.physical_id && self.leaf_fingerprint == other.leaf_fingerprint
    }
}

/// Reconcile a cleaned link target from `resolve_path_non_waking` with an
/// optional handle-bound raw link target (e.g. Linux `readlinkat(fd, "")`).
/// Returns `None` if both are present and disagree, indicating a mid-check swap.
pub(crate) fn reconcile_broken_link_target_display(
    resolved_target: Option<&Path>,
    handle_target: Option<&Path>,
) -> Option<String> {
    let from_resolve = resolved_target
        .map(clean_link_target_display)
        .filter(|s| !s.trim().is_empty());
    let from_handle = handle_target
        .map(clean_link_target_display)
        .filter(|s| !s.trim().is_empty());
    match (from_resolve, from_handle) {
        (Some(a), Some(b)) if a == b => Some(a),
        (Some(_), Some(_)) => None,
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

#[cfg(test)]
type LeafObservationOverrideFn =
    Box<dyn FnMut(&Path, Option<BrokenLinkLeafObservation>) -> Option<BrokenLinkLeafObservation>>;

#[cfg(test)]
thread_local! {
    static TEST_LEAF_OBSERVATION_OVERRIDE: std::cell::RefCell<Option<LeafObservationOverrideFn>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) struct LeafObservationOverrideGuard {
    prev: Option<LeafObservationOverrideFn>,
}

#[cfg(test)]
impl LeafObservationOverrideGuard {
    pub(crate) fn new(
        f: impl FnMut(&Path, Option<BrokenLinkLeafObservation>) -> Option<BrokenLinkLeafObservation>
            + 'static,
    ) -> Self {
        let prev =
            TEST_LEAF_OBSERVATION_OVERRIDE.with(|slot| slot.borrow_mut().replace(Box::new(f)));
        Self { prev }
    }
}

#[cfg(test)]
impl Drop for LeafObservationOverrideGuard {
    fn drop(&mut self) {
        let prev = self.prev.take();
        TEST_LEAF_OBSERVATION_OVERRIDE.with(|slot| *slot.borrow_mut() = prev);
    }
}

#[cfg(test)]
fn apply_test_leaf_observation_override(
    path: &Path,
    observed: Option<BrokenLinkLeafObservation>,
) -> Option<BrokenLinkLeafObservation> {
    let maybe_hook = TEST_LEAF_OBSERVATION_OVERRIDE.with(|slot| slot.borrow_mut().take());
    if let Some(mut hook) = maybe_hook {
        let out = hook(path, observed);
        TEST_LEAF_OBSERVATION_OVERRIDE.with(|slot| *slot.borrow_mut() = Some(hook));
        out
    } else {
        observed
    }
}

#[cfg(all(unix, not(target_os = "linux")))]
fn system_time_to_epoch_secs_nanos(t: std::time::SystemTime) -> (i128, u32) {
    match t.duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => (i128::from(d.as_secs()), d.subsec_nanos()),
        Err(err) => {
            let d = err.duration();
            let secs = i128::from(d.as_secs());
            let nanos = d.subsec_nanos();
            if nanos == 0 {
                (-secs, 0)
            } else {
                (-secs - 1, 1_000_000_000 - nanos)
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod linux_leaf_identity {
    use super::{BrokenLinkLeafObservation, PhysicalEntryId};
    use std::ffi::{CString, OsString};
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    use std::path::{Path, PathBuf};

    const STATX_BTIME: u32 = 0x0000_0800;
    const INITIAL_HANDLE_BYTES: u32 = 128;
    const MAX_HANDLE_BYTES: usize = 256;
    const MAX_READLINK_BYTES: usize = 65_536;

    struct FdGuard(libc::c_int);

    impl Drop for FdGuard {
        fn drop(&mut self) {
            // SAFETY: `self.0` is an owned file descriptor returned by `libc::open`.
            unsafe {
                libc::close(self.0);
            }
        }
    }

    #[repr(C)]
    #[derive(Copy, Clone, Default)]
    struct LinuxStatxTimestamp {
        tv_sec: i64,
        tv_nsec: u32,
        __reserved: i32,
    }

    #[repr(C)]
    #[derive(Copy, Clone, Default)]
    struct LinuxStatx {
        stx_mask: u32,
        stx_blksize: u32,
        stx_attributes: u64,
        stx_nlink: u32,
        stx_uid: u32,
        stx_gid: u32,
        stx_mode: u16,
        __spare0: [u16; 1],
        stx_ino: u64,
        stx_size: u64,
        stx_blocks: u64,
        stx_attributes_mask: u64,
        stx_atime: LinuxStatxTimestamp,
        stx_btime: LinuxStatxTimestamp,
        stx_ctime: LinuxStatxTimestamp,
        stx_mtime: LinuxStatxTimestamp,
        stx_rdev_major: u32,
        stx_rdev_minor: u32,
        stx_dev_major: u32,
        stx_dev_minor: u32,
        stx_mnt_id: u64,
        stx_dio_mem_align: u32,
        stx_dio_offset_align: u32,
        __spare3: [u64; 12],
    }

    #[repr(C)]
    struct LinuxFileHandle {
        handle_bytes: u32,
        handle_type: i32,
        f_handle: [u8; MAX_HANDLE_BYTES],
    }

    fn empty_c_path() -> *const libc::c_char {
        b"\0".as_ptr().cast::<libc::c_char>()
    }

    fn query_btime_on_fd(fd: libc::c_int) -> Option<String> {
        let mut stx = LinuxStatx::default();
        // SAFETY: `fd` is an open `O_PATH` descriptor, `empty_c_path()` is a
        // valid NUL-terminated empty string for `AT_EMPTY_PATH`, and `stx` is a
        // properly aligned kernel `struct statx` buffer.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_statx,
                fd,
                empty_c_path(),
                libc::AT_EMPTY_PATH | libc::AT_SYMLINK_NOFOLLOW,
                STATX_BTIME,
                &mut stx as *mut LinuxStatx,
            )
        };
        if rc == 0 && (stx.stx_mask & STATX_BTIME) != 0 {
            Some(format!("{}:{}", stx.stx_btime.tv_sec, stx.stx_btime.tv_nsec))
        } else {
            None
        }
    }

    fn query_file_handle_on_fd(fd: libc::c_int) -> Option<(i32, String)> {
        let mut fh = LinuxFileHandle {
            handle_bytes: INITIAL_HANDLE_BYTES,
            handle_type: 0,
            f_handle: [0u8; MAX_HANDLE_BYTES],
        };
        let mut mount_id: libc::c_int = 0;

        // SAFETY: `fd` is an open `O_PATH | O_NOFOLLOW` descriptor, `empty_c_path()`
        // is NUL-terminated for `AT_EMPTY_PATH`, `fh.handle_bytes` does not exceed
        // `fh.f_handle.len()`, and `mount_id` is writable. `name_to_handle_at`
        // requires no privileges and encodes the filesystem's rename-stable inode
        // generation (`FILEID_INO32_GEN` on ext4/xfs/btrfs/tmpfs/f2fs).
        let mut rc = unsafe {
            libc::syscall(
                libc::SYS_name_to_handle_at,
                fd,
                empty_c_path(),
                &mut fh as *mut LinuxFileHandle,
                &mut mount_id as *mut libc::c_int,
                libc::AT_EMPTY_PATH,
            )
        };
        if rc != 0
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::EOVERFLOW)
            && fh.handle_bytes > 0
            && (fh.handle_bytes as usize) <= MAX_HANDLE_BYTES
        {
            rc = unsafe {
                libc::syscall(
                    libc::SYS_name_to_handle_at,
                    fd,
                    empty_c_path(),
                    &mut fh as *mut LinuxFileHandle,
                    &mut mount_id as *mut libc::c_int,
                    libc::AT_EMPTY_PATH,
                )
            };
        }

        if rc != 0 || fh.handle_bytes == 0 || (fh.handle_bytes as usize) > MAX_HANDLE_BYTES {
            // Filesystems without `export_operations` return `EOPNOTSUPP`/`ENOSYS`;
            // omit `;fh=...` cleanly so the fingerprint remains deterministic.
            return None;
        }
        let hex_bytes = hex::encode(&fh.f_handle[..fh.handle_bytes as usize]);
        Some((fh.handle_type, hex_bytes))
    }

    fn readlink_on_fd(fd: libc::c_int) -> Option<PathBuf> {
        let mut cap = 4096usize;
        loop {
            let mut buf = vec![0u8; cap];
            // SAFETY: `fd` is an open `O_PATH | O_NOFOLLOW` symlink descriptor,
            // `empty_c_path()` is NUL-terminated, and `buf` has length `cap`.
            let n = unsafe {
                libc::readlinkat(
                    fd,
                    empty_c_path(),
                    buf.as_mut_ptr().cast::<libc::c_char>(),
                    buf.len(),
                )
            };
            if n < 0 {
                return None;
            }
            let len = n as usize;
            if len < cap {
                buf.truncate(len);
                return Some(PathBuf::from(OsString::from_vec(buf)));
            }
            if cap >= MAX_READLINK_BYTES {
                return None;
            }
            cap = (cap * 2).min(MAX_READLINK_BYTES);
        }
    }

    pub(super) fn observe_no_follow(path: &Path) -> Option<BrokenLinkLeafObservation> {
        let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
        // SAFETY: `c_path` is NUL-terminated. `O_PATH | O_NOFOLLOW` opens the
        // symlink inode itself without following its destination, even when dangling.
        let raw_fd = unsafe {
            libc::open(
                c_path.as_ptr(),
                libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if raw_fd < 0 {
            return None;
        }
        let fd = FdGuard(raw_fd);

        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `fd.0` is an open descriptor and `st` is writable.
        if unsafe { libc::fstat(fd.0, &mut st) } != 0 {
            return None;
        }
        let physical_id: PhysicalEntryId = (st.st_dev as u64, st.st_ino as u64);

        let mut leaf_fingerprint = format!("unix:m={}:{}", st.st_mtime, st.st_mtime_nsec);
        if let Some(btime) = query_btime_on_fd(fd.0) {
            leaf_fingerprint.push_str(";b=");
            leaf_fingerprint.push_str(&btime);
        }
        if let Some((handle_type, handle_hex)) = query_file_handle_on_fd(fd.0) {
            leaf_fingerprint.push_str(&format!(";fh={handle_type}:{handle_hex}"));
        }

        let raw_link_target = if (st.st_mode & libc::S_IFMT) == libc::S_IFLNK {
            readlink_on_fd(fd.0)
        } else {
            None
        };

        Some(BrokenLinkLeafObservation {
            physical_id,
            leaf_fingerprint,
            raw_link_target,
        })
    }
}

fn broken_link_leaf_observation_no_follow_raw(path: &Path) -> Option<BrokenLinkLeafObservation> {
    #[cfg(windows)]
    {
        let info = windows_handle_file_info_no_follow(path)?;
        let physical_id = windows_physical_id_from_handle_info(&info)?;
        let creation_time = (u64::from(info.ftCreationTime.dwHighDateTime) << 32)
            | u64::from(info.ftCreationTime.dwLowDateTime);
        let last_write_time = (u64::from(info.ftLastWriteTime.dwHighDateTime) << 32)
            | u64::from(info.ftLastWriteTime.dwLowDateTime);
        Some(BrokenLinkLeafObservation {
            physical_id,
            leaf_fingerprint: format!("win:c={creation_time};m={last_write_time}"),
            raw_link_target: None,
        })
    }

    #[cfg(target_os = "linux")]
    {
        record_test_fs_access(path);
        linux_leaf_identity::observe_no_follow(path)
    }

    #[cfg(all(unix, not(target_os = "linux")))]
    {
        use std::os::unix::fs::MetadataExt;
        record_test_fs_access(path);
        let meta = std::fs::symlink_metadata(path).ok()?;
        let physical_id: PhysicalEntryId = (meta.dev(), meta.ino());
        let mtime = format!("{}:{}", meta.mtime(), meta.mtime_nsec());
        let leaf_fingerprint = match meta.created().ok().map(system_time_to_epoch_secs_nanos) {
            Some((s, ns)) => format!("unix:m={mtime};b={s}:{ns}"),
            None => format!("unix:m={mtime}"),
        };
        Some(BrokenLinkLeafObservation {
            physical_id,
            leaf_fingerprint,
            raw_link_target: None,
        })
    }

    #[cfg(not(any(windows, unix)))]
    {
        let _ = path;
        None
    }
}

/// Atomically capture BOTH the OS-level [`PhysicalEntryId`] AND a rename-invariant
/// leaf fingerprint from a single no-follow handle/metadata query for an
/// already-validated broken-link leaf (`CODEX-SMA9M-1`, `CODEX-SMA9M-2`).
///
/// Never follows leaf symlinks/junctions and never wakes stopped WSL distros.
pub(crate) fn broken_link_leaf_observation_no_follow(
    path: &Path,
) -> Option<BrokenLinkLeafObservation> {
    let raw = path.to_string_lossy();
    if raw.trim().is_empty() || is_offline_or_stopped_wsl_path(&raw).is_some() {
        return None;
    }
    let observed = broken_link_leaf_observation_no_follow_raw(path);
    #[cfg(test)]
    {
        apply_test_leaf_observation_override(path, observed)
    }
    #[cfg(not(test))]
    {
        observed
    }
}

/// Compute the OS-level [`PhysicalEntryId`] for a leaf entry whose parent
/// directory has **already** been validated non-waking, avoiding redundant
/// root-to-parent ancestor walks during per-root scans (`CODEX-W8-W2-18`).
pub(crate) fn physical_entry_id_under_validated_parent(path: &Path) -> Option<PhysicalEntryId> {
    physical_entry_id_no_follow(path)
}

/// Compute the OS-level [`PhysicalEntryId`] of an already-validated real
/// directory (used to tag resolved skill directories for `O(1)` identity
/// comparisons without re-walking ancestors).
pub(crate) fn physical_dir_id_validated(dir: &Path) -> Option<PhysicalEntryId> {
    physical_entry_id_under_validated_parent(dir)
}

/// Compute the OS-level [`PhysicalEntryId`] of an arbitrary path using full
/// non-waking component-by-component validation (never following a leaf symlink
/// or Windows junction).
pub(crate) fn physical_entry_id_non_waking(path: &Path) -> Option<PhysicalEntryId> {
    let raw = path.to_string_lossy();
    if raw.trim().is_empty() {
        return None;
    }
    match resolve_path_non_waking(path, false, true) {
        NonWakingPathStatus::Resolved { resolved_path, .. } => {
            physical_entry_file_id_validated(&resolved_path)
        }
        _ => None,
    }
}

/// Verify that a candidate root stays strictly local (not a WSL UNC path, not
/// offline/stopped WSL, not a symlink/junction resolving into ANY running or
/// stopped WSL root, and not exceeding the link-hop budget) before local-only
/// discovery walks it (`CODEX-W8-W2-7`).
pub fn check_local_only_root_non_waking(path: &Path) -> Result<(), String> {
    let raw = path.to_string_lossy();
    if raw.trim().is_empty() {
        return Ok(());
    }
    if let Some(reason) = check_path_blocked_by_policy(&raw, true) {
        return Err(reason);
    }
    match resolve_path_non_waking_with_policy(path, true, true, true) {
        NonWakingPathStatus::UnavailableOffline { reason } => Err(reason),
        NonWakingPathStatus::HopLimitOrLoop { .. } => Err(format!(
            "symlink/junction chain exceeded hop limit or looped at {}",
            path.display()
        )),
        NonWakingPathStatus::IoError(msg) => Err(msg),
        NonWakingPathStatus::Resolved { resolved_path, .. } => {
            if let Some(reason) = is_any_wsl_path_lexical(&resolved_path.to_string_lossy()) {
                Err(reason)
            } else {
                Ok(())
            }
        }
        NonWakingPathStatus::MissingTail {
            existing_ancestor, ..
        } => {
            if let Some(reason) = is_any_wsl_path_lexical(&existing_ancestor.to_string_lossy()) {
                Err(reason)
            } else {
                Ok(())
            }
        }
        _ => Ok(()),
    }
}

/// Canonicalize `path` ONLY after verifying component-by-component under the
/// given `local_only` policy that it resolves to an accessible, non-offline
/// directory within `MAX_LINK_HOPS` (`CODEX-W8-W2-7`).
pub(crate) fn canonicalize_dir_non_waking_with_policy(
    path: &Path,
    local_only: bool,
) -> Option<PathBuf> {
    match resolve_path_non_waking_with_policy(path, true, false, local_only) {
        NonWakingPathStatus::Resolved {
            resolved_path,
            is_dir: true,
            ..
        } => {
            if local_only && is_any_wsl_path_lexical(&resolved_path.to_string_lossy()).is_some() {
                return None;
            }
            record_test_fs_access(&resolved_path);
            dunce::canonicalize(&resolved_path).ok().or(Some(resolved_path))
        }
        _ => None,
    }
}

#[cfg(all(test, windows))]
pub(crate) fn windows_short_path_for_test(path: &Path) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::Storage::FileSystem::GetShortPathNameW;

    let wide = encode_windows_wide_checked(path)?;
    let needed = unsafe { GetShortPathNameW(wide.as_ptr(), std::ptr::null_mut(), 0) };
    if needed == 0 {
        return None;
    }
    let mut buf = vec![0u16; needed as usize];
    let written = unsafe { GetShortPathNameW(wide.as_ptr(), buf.as_mut_ptr(), needed) };
    if written == 0 || written >= needed {
        return None;
    }
    let short = PathBuf::from(std::ffi::OsString::from_wide(&buf[..written as usize]));
    let short_str = short.to_string_lossy();
    let orig_str = path.to_string_lossy();
    if short_str.contains('~') && !short_str.eq_ignore_ascii_case(&orig_str) {
        Some(short)
    } else {
        None
    }
}

#[cfg(test)]
pub(crate) fn physical_entry_id_for_test(path: &Path) -> Option<(u64, u64)> {
    physical_entry_file_id_validated(path)
}

/// 1-to-1 simple Unicode uppercase matching NTFS `$UpCase` semantics: characters
/// whose full Unicode uppercase expands to multiple characters (such as `ß -> SS`)
/// stay unchanged so `Straße` and `STRASSE` remain distinct even before creation.
fn simple_one_to_one_upper(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        let mut up = ch.to_uppercase();
        let first = up.next();
        if up.next().is_none() {
            if let Some(c) = first {
                out.push(c);
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn exact_lexical_path_equal(path_a: &Path, path_b: &Path) -> bool {
    let a = path_a.to_string_lossy();
    let b = path_b.to_string_lossy();
    if target_registry::is_wsl_unc_path(&a) && target_registry::is_wsl_unc_path(&b) {
        return canonical_wsl_lexical_key(&a) == canonical_wsl_lexical_key(&b);
    }
    target_registry::same_platform_path(&a, &b)
}

fn same_validated_dir_on_disk(dir_a: &Path, dir_b: &Path) -> bool {
    if let (Some(id_a), Some(id_b)) = (
        physical_entry_file_id_validated(dir_a),
        physical_entry_file_id_validated(dir_b),
    ) {
        return id_a == id_b;
    }
    match (dunce::canonicalize(dir_a), dunce::canonicalize(dir_b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => exact_lexical_path_equal(dir_a, dir_b),
    }
}

fn same_missing_tail_under_ancestor(ancestor: &Path, tail_a: &Path, tail_b: &Path) -> bool {
    let norm_a = target_registry::normalize_relative_path(&tail_a.to_string_lossy());
    let norm_b = target_registry::normalize_relative_path(&tail_b.to_string_lossy());
    if norm_a == norm_b {
        return true;
    }
    if !target_registry::dir_uses_case_insensitive_fs(&ancestor.to_string_lossy()) {
        return false;
    }
    simple_one_to_one_upper(&norm_a) == simple_one_to_one_upper(&norm_b)
}

#[derive(Debug, Clone)]
enum CachedEntryResolution {
    Resolved {
        resolved_path: PathBuf,
        is_link: bool,
        file_id: Option<PhysicalEntryId>,
        deps: PathWalkDeps,
    },
    MissingTail {
        existing_ancestor: PathBuf,
        ancestor_id: Option<PhysicalEntryId>,
        tail: PathBuf,
        deps: PathWalkDeps,
    },
    UnavailableOffline {
        deps: PathWalkDeps,
    },
    Other,
}

#[derive(Debug, Clone)]
enum CachedDirRootResolution {
    ResolvedDir {
        resolved_path: PathBuf,
        dir_id: Option<PhysicalEntryId>,
        deps: PathWalkDeps,
    },
    ResolvedNonDir {
        deps: PathWalkDeps,
    },
    MissingTail {
        existing_ancestor: PathBuf,
        ancestor_id: Option<PhysicalEntryId>,
        tail: PathBuf,
        deps: PathWalkDeps,
    },
    UnavailableOffline {
        deps: PathWalkDeps,
    },
    Other,
}

/// Pass-scoped cache for [`same_physical_entry_non_waking`] and
/// [`same_physical_dir_root_non_waking`] (`sm-d1j`).
///
/// Deduplicates repeated non-waking path walks and OS file-ID lookups across
/// read-only dry-runs and uninterrupted locked batches while recording full
/// physical ancestor-ID and link-target dependencies so any disk mutation
/// evicts every affected alias/subtree across all spellings while preserving
/// provably disjoint roots.
#[derive(Default)]
struct PhysicalPathCache {
    ancestors: VerifiedAncestorCache,
    entries: HashMap<PathBuf, CachedEntryResolution>,
    dir_roots: HashMap<PathBuf, CachedDirRootResolution>,
}

impl PhysicalPathCache {
    fn clear(&mut self) {
        self.ancestors = VerifiedAncestorCache::default();
        self.entries.clear();
        self.dir_roots.clear();
    }
}

thread_local! {
    static ACTIVE_PHYSICAL_PATH_CACHE: std::cell::RefCell<Option<PhysicalPathCache>> =
        const { std::cell::RefCell::new(None) };
}

struct ActivePhysicalPathCacheGuard {
    previous: Option<PhysicalPathCache>,
    clear_previous_on_drop: bool,
}

impl Drop for ActivePhysicalPathCacheGuard {
    fn drop(&mut self) {
        let mut prev = self.previous.take();
        if self.clear_previous_on_drop {
            if let Some(ref mut outer) = prev {
                outer.clear();
            }
        }
        ACTIVE_PHYSICAL_PATH_CACHE.with(|slot| {
            *slot.borrow_mut() = prev;
        });
    }
}

struct TakenPhysicalPathCacheGuard {
    cache: Option<PhysicalPathCache>,
}

impl Drop for TakenPhysicalPathCacheGuard {
    fn drop(&mut self) {
        if let Some(cache) = self.cache.take() {
            ACTIVE_PHYSICAL_PATH_CACHE.with(|slot| {
                *slot.borrow_mut() = Some(cache);
            });
        }
    }
}

/// Run `f` inside a re-entrant pass-scoped physical-path resolution cache
/// (`sm-d1j`).
///
/// Reuses an enclosing cache only within the same read-only or uninterrupted
/// locked pass. Live mutating boundaries that acquire locks must use
/// [`with_fresh_physical_path_cache`] or [`clear_active_physical_path_cache`]
/// so pre-lock observations never bleed into locked execution (`CODEX-SMD1J-1`).
#[doc(hidden)]
pub fn with_physical_path_cache<T>(f: impl FnOnce() -> T) -> T {
    let already_active = ACTIVE_PHYSICAL_PATH_CACHE.with(|slot| slot.borrow().is_some());
    if already_active {
        return f();
    }
    let previous = ACTIVE_PHYSICAL_PATH_CACHE
        .with(|slot| slot.borrow_mut().replace(PhysicalPathCache::default()));
    let _guard = ActivePhysicalPathCacheGuard {
        previous,
        clear_previous_on_drop: false,
    };
    f()
}

/// Run `f` inside a brand-new empty [`PhysicalPathCache`] that never inherits
/// pre-lock observations and clears any enclosing cache on exit (`CODEX-SMD1J-1`).
pub(crate) fn with_fresh_physical_path_cache<T>(f: impl FnOnce() -> T) -> T {
    let previous = ACTIVE_PHYSICAL_PATH_CACHE
        .with(|slot| slot.borrow_mut().replace(PhysicalPathCache::default()));
    let _guard = ActivePhysicalPathCacheGuard {
        previous,
        clear_previous_on_drop: true,
    };
    f()
}

/// Clear all cached physical-path entries, directory roots, and verified
/// ancestors in the active thread-local cache (no-op if none is active).
pub(crate) fn clear_active_physical_path_cache() {
    ACTIVE_PHYSICAL_PATH_CACHE.with(|slot| {
        if let Some(cache) = slot.borrow_mut().as_mut() {
            cache.clear();
        }
    });
}

/// RAII guard clearing any active [`PhysicalPathCache`] on drop (used around
/// uninstrumented disk mutations such as `core/target_sync` so any composed
/// caller can never observe stale physical identities).
pub(crate) struct ClearPhysicalPathCacheOnDrop;

impl Drop for ClearPhysicalPathCacheOnDrop {
    fn drop(&mut self) {
        clear_active_physical_path_cache();
    }
}

fn is_physical_path_cache_active() -> bool {
    ACTIVE_PHYSICAL_PATH_CACHE.with(|slot| slot.borrow().is_some())
}

fn normalize_path_for_eviction(path: &Path) -> String {
    let raw = path.to_string_lossy();
    if target_registry::is_wsl_unc_path(&raw) {
        return canonical_wsl_lexical_key(&raw);
    }
    let norm = target_registry::normalize_platform_dir_key(&raw);
    if cfg!(any(windows, target_os = "macos")) {
        simple_one_to_one_upper(&norm)
    } else {
        norm
    }
}

/// Directional containment check: returns `true` when `candidate` is the same
/// path as `mutated` or a descendant beneath `mutated` (never true merely
/// because `candidate` is a shared ancestor like `/tmp`).
fn is_same_or_descendant_evict(candidate_norm: &str, mutated_norm: &str) -> bool {
    if candidate_norm.is_empty() || mutated_norm.is_empty() {
        return false;
    }
    if candidate_norm == mutated_norm {
        return true;
    }
    candidate_norm.starts_with(mutated_norm)
        && (mutated_norm.ends_with('/')
            || candidate_norm.as_bytes().get(mutated_norm.len()) == Some(&b'/'))
}

fn is_wsl_mnt_path(path: &Path) -> bool {
    let raw = path.to_string_lossy();
    if !target_registry::is_wsl_unc_path(&raw) {
        return false;
    }
    let key = canonical_wsl_lexical_key(&raw);
    let Some(after_prefix) = key.strip_prefix("//wsl.localhost/") else {
        return false;
    };
    let Some((_, tail)) = after_prefix.split_once('/') else {
        return false;
    };
    tail == "mnt" || tail.starts_with("mnt/")
}

fn first_normal_component(path: &Path) -> Option<std::ffi::OsString> {
    path.components().find_map(|c| match c {
        Component::Normal(seg) => Some(seg.to_os_string()),
        _ => None,
    })
}

fn is_pure_other_wsl_distro_entry(
    raw_path: &Path,
    deps: &PathWalkDeps,
    mutated_distro: Option<&str>,
) -> bool {
    let raw_str = raw_path.to_string_lossy();
    let Some(raw_distro) = target_registry::wsl_distro_from_unc_path(&raw_str) else {
        return false;
    };
    let raw_distro_lower = raw_distro.to_ascii_lowercase();
    if mutated_distro.is_some_and(|m| m == raw_distro_lower) {
        return false;
    }
    if is_wsl_mnt_path(raw_path) || deps.touches_wsl_mnt {
        return false;
    }
    deps.wsl_distros
        .iter()
        .all(|d| d == &raw_distro_lower)
}

#[derive(Debug, Clone)]
struct MutationFootprint {
    affected_paths_norm: Vec<String>,
    affected_ids: Vec<PhysicalEntryId>,
    affected_parent_ids: Vec<PhysicalEntryId>,
    wsl_distro: Option<String>,
    is_wsl_mnt: bool,
    uncertain: bool,
}

impl MutationFootprint {
    fn capture(path: &Path) -> Self {
        let mut fp = Self {
            affected_paths_norm: Vec::new(),
            affected_ids: Vec::new(),
            affected_parent_ids: Vec::new(),
            wsl_distro: None,
            is_wsl_mnt: false,
            uncertain: false,
        };
        fp.record_path(path);
        fp.capture_live_state(path);
        fp
    }

    fn record_path(&mut self, path: &Path) {
        if path.as_os_str().is_empty() {
            return;
        }
        let norm = normalize_path_for_eviction(path);
        if !norm.is_empty() && !self.affected_paths_norm.contains(&norm) {
            self.affected_paths_norm.push(norm);
        }
        let raw = path.to_string_lossy();
        if let Some(distro) = target_registry::wsl_distro_from_unc_path(&raw) {
            let lower = distro.to_ascii_lowercase();
            if self.wsl_distro.is_none() {
                self.wsl_distro = Some(lower);
            }
            if is_wsl_mnt_path(path) {
                self.is_wsl_mnt = true;
            }
        }
    }

    fn record_id(&mut self, id: Option<PhysicalEntryId>) {
        if let Some(id) = id {
            if !self.affected_ids.contains(&id) {
                self.affected_ids.push(id);
            }
        }
    }

    fn record_parent_id(&mut self, id: Option<PhysicalEntryId>) {
        if let Some(id) = id {
            if !self.affected_parent_ids.contains(&id) {
                self.affected_parent_ids.push(id);
            }
        }
    }

    fn capture_live_state(&mut self, path: &Path) {
        match resolve_path_non_waking(path, false, true) {
            NonWakingPathStatus::Resolved { resolved_path, .. } => {
                self.record_path(&resolved_path);
                let leaf_id = physical_entry_file_id_validated(&resolved_path);
                if leaf_id.is_none() {
                    self.uncertain = true;
                }
                self.record_id(leaf_id);
                if let Some(parent) = resolved_path.parent() {
                    if !parent.as_os_str().is_empty() {
                        let parent_id = physical_entry_file_id_validated(parent);
                        if parent_id.is_none() {
                            self.uncertain = true;
                        }
                        self.record_parent_id(parent_id);
                    }
                }
            }
            NonWakingPathStatus::MissingTail {
                existing_ancestor,
                tail,
            } => {
                if !existing_ancestor.as_os_str().is_empty() {
                    let anc_id = physical_entry_file_id_validated(&existing_ancestor);
                    if anc_id.is_none() {
                        self.uncertain = true;
                    }
                    self.record_parent_id(anc_id);
                    if let Some(first_seg) = first_normal_component(&tail) {
                        self.record_path(&existing_ancestor.join(first_seg));
                    }
                    self.record_path(&existing_ancestor.join(&tail));
                } else {
                    self.uncertain = true;
                }
            }
            NonWakingPathStatus::UnavailableOffline { .. } => {
                // Never wake stopped WSL; if this was a local link pointing
                // offline, mark uncertain so all local non-WSL entries evict.
                if !target_registry::is_wsl_unc_path(&path.to_string_lossy()) {
                    self.uncertain = true;
                }
            }
            NonWakingPathStatus::Broken { .. }
            | NonWakingPathStatus::HopLimitOrLoop { .. }
            | NonWakingPathStatus::IoError(_) => {
                self.uncertain = true;
            }
        }
    }

    fn path_affected(&self, candidate: &Path) -> bool {
        if candidate.as_os_str().is_empty() {
            return false;
        }
        let cand_norm = normalize_path_for_eviction(candidate);
        self.affected_paths_norm
            .iter()
            .any(|mut_norm| is_same_or_descendant_evict(&cand_norm, mut_norm))
    }

    fn ids_affected(&self, ids: &[PhysicalEntryId]) -> bool {
        ids.iter().any(|id| self.affected_ids.contains(id))
    }

    fn deps_affected(&self, raw_path: &Path, deps: &PathWalkDeps) -> bool {
        if let Some(ref mut_distro) = self.wsl_distro {
            if !self.is_wsl_mnt {
                // Non-`/mnt/` WSL mutation: keep pure entries on other WSL distros
                // and pure local entries that never traversed into `mut_distro`.
                if is_pure_other_wsl_distro_entry(raw_path, deps, Some(mut_distro.as_str())) {
                    return false;
                }
                if !target_registry::is_wsl_unc_path(&raw_path.to_string_lossy())
                    && deps.wsl_distros.is_empty()
                    && !deps.touches_wsl_mnt
                {
                    return false;
                }
                return true;
            }
        }

        // Local mutation (or WSL `/mnt/...` DrvFs mutation):
        if is_pure_other_wsl_distro_entry(raw_path, deps, None) {
            return false;
        }
        if self.uncertain || deps.missing_stable_id || deps.touches_wsl_mnt {
            return true;
        }
        if self.ids_affected(&deps.ancestor_ids) {
            return true;
        }
        if self.path_affected(raw_path) {
            return true;
        }
        deps.visited_paths.iter().any(|p| self.path_affected(p))
            || deps
                .traversed_link_paths
                .iter()
                .any(|p| self.path_affected(p))
    }

    fn missing_tail_affected(
        &self,
        raw_path: &Path,
        existing_ancestor: &Path,
        ancestor_id: Option<PhysicalEntryId>,
        tail: &Path,
        deps: &PathWalkDeps,
    ) -> bool {
        if self.deps_affected(raw_path, deps) {
            return true;
        }
        if let Some(ref mut_distro) = self.wsl_distro {
            if !self.is_wsl_mnt
                && (is_pure_other_wsl_distro_entry(raw_path, deps, Some(mut_distro.as_str()))
                    || (!target_registry::is_wsl_unc_path(&raw_path.to_string_lossy())
                        && deps.wsl_distros.is_empty()
                        && !deps.touches_wsl_mnt))
            {
                return false;
            }
        }
        if is_pure_other_wsl_distro_entry(raw_path, deps, None) {
            return false;
        }
        if ancestor_id.is_some_and(|id| self.affected_parent_ids.contains(&id)) {
            return true;
        }
        let projected = existing_ancestor.join(tail);
        self.path_affected(&projected)
    }

    fn ancestor_record_affected(
        &self,
        key_path: &Path,
        extra_path: Option<&Path>,
        chain_ids: &[PhysicalEntryId],
        chain_paths: &[PathBuf],
        wsl_distros: &[String],
        touches_wsl_mnt: bool,
        missing_stable_id: bool,
    ) -> bool {
        if let Some(ref mut_distro) = self.wsl_distro {
            if !self.is_wsl_mnt {
                let key_distro = target_registry::wsl_distro_from_unc_path(&key_path.to_string_lossy())
                    .map(|d| d.to_ascii_lowercase());
                if let Some(ref kd) = key_distro {
                    if kd != mut_distro
                        && !is_wsl_mnt_path(key_path)
                        && !touches_wsl_mnt
                        && wsl_distros.iter().all(|d| d == kd)
                    {
                        return false;
                    }
                } else if wsl_distros.is_empty() && !touches_wsl_mnt {
                    return false;
                }
                return true;
            }
        }

        if let Some(kd) = target_registry::wsl_distro_from_unc_path(&key_path.to_string_lossy()) {
            let kd_lower = kd.to_ascii_lowercase();
            if !is_wsl_mnt_path(key_path)
                && !touches_wsl_mnt
                && wsl_distros.iter().all(|d| d == &kd_lower)
            {
                return false;
            }
        }
        if self.uncertain || missing_stable_id || touches_wsl_mnt {
            return true;
        }
        if self.ids_affected(chain_ids) || self.path_affected(key_path) {
            return true;
        }
        if extra_path.is_some_and(|p| self.path_affected(p)) {
            return true;
        }
        chain_paths.iter().any(|p| self.path_affected(p))
    }
}

fn invalidate_physical_path_cache_with_footprint(fp: &MutationFootprint) {
    ACTIVE_PHYSICAL_PATH_CACHE.with(|slot| {
        let mut guard = slot.borrow_mut();
        let Some(cache) = guard.as_mut() else {
            return;
        };

        cache.entries.retain(|raw_path, entry| match entry {
            CachedEntryResolution::UnavailableOffline { deps } => {
                // Only pure lexical WSL UNC paths on an unaffected distro stay
                // invariant across mutations; local links previously cached as
                // `UnavailableOffline` must evict (`AGY-SMD1J-1`, `CODEX-SMD1J-2`).
                is_pure_other_wsl_distro_entry(
                    raw_path,
                    deps,
                    fp.wsl_distro.as_deref().filter(|_| !fp.is_wsl_mnt),
                )
            }
            CachedEntryResolution::Resolved { deps, .. } => !fp.deps_affected(raw_path, deps),
            CachedEntryResolution::MissingTail {
                existing_ancestor,
                ancestor_id,
                tail,
                deps,
            } => !fp.missing_tail_affected(raw_path, existing_ancestor, *ancestor_id, tail, deps),
            CachedEntryResolution::Other => false,
        });

        cache.dir_roots.retain(|raw_path, root| match root {
            CachedDirRootResolution::UnavailableOffline { deps } => {
                is_pure_other_wsl_distro_entry(
                    raw_path,
                    deps,
                    fp.wsl_distro.as_deref().filter(|_| !fp.is_wsl_mnt),
                )
            }
            CachedDirRootResolution::ResolvedDir { deps, .. }
            | CachedDirRootResolution::ResolvedNonDir { deps } => !fp.deps_affected(raw_path, deps),
            CachedDirRootResolution::MissingTail {
                existing_ancestor,
                ancestor_id,
                tail,
                deps,
            } => !fp.missing_tail_affected(raw_path, existing_ancestor, *ancestor_id, tail, deps),
            CachedDirRootResolution::Other => false,
        });

        cache.ancestors.non_link_dirs.retain(|dir_path, info| {
            !fp.ancestor_record_affected(
                dir_path,
                None,
                &info.chain_ids,
                &info.chain_paths,
                &info.wsl_distros,
                info.touches_wsl_mnt,
                info.missing_stable_id,
            )
        });
        cache.ancestors.link_targets.retain(|link_path, info| {
            !fp.ancestor_record_affected(
                link_path,
                Some(&info.target),
                &info.chain_ids,
                &info.chain_paths,
                &info.wsl_distros,
                info.touches_wsl_mnt,
                info.missing_stable_id,
            )
        });
        #[cfg(windows)]
        cache.ancestors.short_name_dirs.retain(|short_p, info| {
            !fp.ancestor_record_affected(
                short_p,
                Some(&info.long_path),
                &info.chain_ids,
                &info.chain_paths,
                &info.wsl_distros,
                info.touches_wsl_mnt,
                info.missing_stable_id,
            )
        });
    });
}

/// RAII guard that captures a path's pre-mutation physical footprint (raw +
/// non-waking resolved path, leaf ID, and parent ID) when a physical-path cache
/// is active and evicts all affected aliases, subtrees, and ancestor proofs on
/// drop (covering normal returns, errors, rollbacks, and panics).
pub(crate) struct PhysicalPathMutationInvalidator {
    path: PathBuf,
    footprint: Option<MutationFootprint>,
    armed: bool,
}

impl PhysicalPathMutationInvalidator {
    pub(crate) fn new(path: &Path) -> Self {
        let footprint = is_physical_path_cache_active().then(|| MutationFootprint::capture(path));
        Self {
            path: path.to_path_buf(),
            footprint,
            armed: true,
        }
    }

    /// Disarm the guard when a speculative filesystem removal (such as pruning
    /// a non-empty parent directory) made no disk change.
    pub(crate) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PhysicalPathMutationInvalidator {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let Some(mut fp) = self.footprint.take() else {
            return;
        };
        // Also capture post-mutation state (e.g. newly created leaf ID /
        // resolved path) before running eviction.
        fp.capture_live_state(&self.path);
        invalidate_physical_path_cache_with_footprint(&fp);
    }
}

fn resolve_cached_entry(
    path: &Path,
    ancestors: Option<&mut VerifiedAncestorCache>,
) -> CachedEntryResolution {
    let (status, mut deps) =
        resolve_path_non_waking_cached_ancestors_with_deps(path, false, true, false, ancestors);
    match status {
        NonWakingPathStatus::Resolved {
            resolved_path,
            entry_kind,
            ..
        } => {
            let is_link = matches!(
                entry_kind,
                sync_engine::EntryKind::Symlink | sync_engine::EntryKind::Junction
            );
            let file_id = physical_entry_file_id_validated(&resolved_path);
            deps.push_path(&resolved_path);
            deps.push_id(file_id);
            CachedEntryResolution::Resolved {
                resolved_path,
                is_link,
                file_id,
                deps,
            }
        }
        NonWakingPathStatus::MissingTail {
            existing_ancestor,
            tail,
        } => {
            let ancestor_id = if existing_ancestor.as_os_str().is_empty() {
                None
            } else {
                physical_entry_file_id_validated(&existing_ancestor)
            };
            deps.push_path(&existing_ancestor);
            deps.push_id(ancestor_id);
            CachedEntryResolution::MissingTail {
                existing_ancestor,
                ancestor_id,
                tail,
                deps,
            }
        }
        NonWakingPathStatus::UnavailableOffline { .. } => {
            CachedEntryResolution::UnavailableOffline { deps }
        }
        _ => CachedEntryResolution::Other,
    }
}

fn resolve_cached_dir_root(
    root: &Path,
    ancestors: Option<&mut VerifiedAncestorCache>,
) -> CachedDirRootResolution {
    let (status, mut deps) =
        resolve_path_non_waking_cached_ancestors_with_deps(root, true, true, false, ancestors);
    match status {
        NonWakingPathStatus::Resolved {
            resolved_path,
            is_dir: true,
            ..
        } => {
            let dir_id = physical_entry_file_id_validated(&resolved_path);
            deps.push_path(&resolved_path);
            deps.push_id(dir_id);
            CachedDirRootResolution::ResolvedDir {
                resolved_path,
                dir_id,
                deps,
            }
        }
        NonWakingPathStatus::Resolved {
            resolved_path,
            is_dir: false,
            ..
        } => {
            let entry_id = physical_entry_file_id_validated(&resolved_path);
            deps.push_path(&resolved_path);
            deps.push_id(entry_id);
            CachedDirRootResolution::ResolvedNonDir { deps }
        }
        NonWakingPathStatus::MissingTail {
            existing_ancestor,
            tail,
        } => {
            let ancestor_id = if existing_ancestor.as_os_str().is_empty() {
                None
            } else {
                physical_entry_file_id_validated(&existing_ancestor)
            };
            deps.push_path(&existing_ancestor);
            deps.push_id(ancestor_id);
            CachedDirRootResolution::MissingTail {
                existing_ancestor,
                ancestor_id,
                tail,
                deps,
            }
        }
        NonWakingPathStatus::UnavailableOffline { .. } => {
            CachedDirRootResolution::UnavailableOffline { deps }
        }
        _ => CachedDirRootResolution::Other,
    }
}

fn same_validated_dir_with_ids(
    dir_a: &Path,
    id_a: Option<PhysicalEntryId>,
    dir_b: &Path,
    id_b: Option<PhysicalEntryId>,
) -> bool {
    if let (Some(a), Some(b)) = (id_a, id_b) {
        return a == b;
    }
    match (dunce::canonicalize(dir_a), dunce::canonicalize(dir_b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => exact_lexical_path_equal(dir_a, dir_b),
    }
}

fn compare_cached_dir_root_resolutions(
    root_a: &Path,
    res_a: &CachedDirRootResolution,
    root_b: &Path,
    res_b: &CachedDirRootResolution,
) -> bool {
    match (res_a, res_b) {
        (
            CachedDirRootResolution::ResolvedDir {
                resolved_path: pa,
                dir_id: id_a,
                ..
            },
            CachedDirRootResolution::ResolvedDir {
                resolved_path: pb,
                dir_id: id_b,
                ..
            },
        ) => same_validated_dir_with_ids(pa, *id_a, pb, *id_b),
        (
            CachedDirRootResolution::ResolvedDir { .. }
            | CachedDirRootResolution::ResolvedNonDir { .. },
            CachedDirRootResolution::MissingTail { .. },
        )
        | (
            CachedDirRootResolution::MissingTail { .. },
            CachedDirRootResolution::ResolvedDir { .. }
            | CachedDirRootResolution::ResolvedNonDir { .. },
        ) => false,
        (
            CachedDirRootResolution::MissingTail {
                existing_ancestor: anc_a,
                ancestor_id: id_a,
                tail: tail_a,
                ..
            },
            CachedDirRootResolution::MissingTail {
                existing_ancestor: anc_b,
                ancestor_id: id_b,
                tail: tail_b,
                ..
            },
        ) => {
            same_validated_dir_with_ids(anc_a, *id_a, anc_b, *id_b)
                && same_missing_tail_under_ancestor(anc_a, tail_a, tail_b)
        }
        _ => exact_lexical_path_equal(root_a, root_b),
    }
}

fn compare_cached_entry_resolutions(
    path_a: &Path,
    res_a: &CachedEntryResolution,
    path_b: &Path,
    res_b: &CachedEntryResolution,
) -> bool {
    match (res_a, res_b) {
        (
            CachedEntryResolution::Resolved {
                resolved_path: pa,
                is_link: a_is_link,
                file_id: id_a,
                ..
            },
            CachedEntryResolution::Resolved {
                resolved_path: pb,
                is_link: b_is_link,
                file_id: id_b,
                ..
            },
        ) => {
            if a_is_link != b_is_link {
                return false;
            }
            if let (Some(a), Some(b)) = (id_a, id_b) {
                return a == b;
            }
            if !a_is_link {
                if let (Ok(ca), Ok(cb)) = (dunce::canonicalize(pa), dunce::canonicalize(pb)) {
                    return ca == cb;
                }
            }
            // Fallback for links on filesystems without stable file IDs.
            match (pa.parent(), pb.parent(), pa.file_name(), pb.file_name()) {
                (Some(parent_a), Some(parent_b), Some(name_a), Some(name_b)) => {
                    same_validated_dir_on_disk(parent_a, parent_b)
                        && (name_a == name_b
                            || target_registry::paths_are_physical_aliases_on_disk(
                                parent_a,
                                &name_a.to_string_lossy(),
                                &name_b.to_string_lossy(),
                            ))
                }
                _ => exact_lexical_path_equal(pa, pb),
            }
        }
        (
            CachedEntryResolution::Resolved { .. },
            CachedEntryResolution::MissingTail { .. },
        )
        | (
            CachedEntryResolution::MissingTail { .. },
            CachedEntryResolution::Resolved { .. },
        ) => false,
        (
            CachedEntryResolution::MissingTail {
                existing_ancestor: anc_a,
                ancestor_id: id_a,
                tail: tail_a,
                ..
            },
            CachedEntryResolution::MissingTail {
                existing_ancestor: anc_b,
                ancestor_id: id_b,
                tail: tail_b,
                ..
            },
        ) => {
            same_validated_dir_with_ids(anc_a, *id_a, anc_b, *id_b)
                && same_missing_tail_under_ancestor(anc_a, tail_a, tail_b)
        }
        _ => exact_lexical_path_equal(path_a, path_b),
    }
}

/// Compare two **directory roots** (following leaf symlinks/junctions) using
/// volume-aware physical identity without ever waking stopped WSL distros or
/// offline roots (`R2-04`, `R2-05`, `R2-07`).
///
/// For example, if `custom_global` is a directory symlink/junction pointing to
/// `~/.agents/skills`, `same_physical_dir_root_non_waking(custom_global, shared)`
/// returns `true`.
pub fn same_physical_dir_root_non_waking(root_a: &Path, root_b: &Path) -> bool {
    let a_str = root_a.to_string_lossy();
    let b_str = root_b.to_string_lossy();
    if a_str.trim().is_empty() || b_str.trim().is_empty() {
        return false;
    }

    let taken = ACTIVE_PHYSICAL_PATH_CACHE.with(|slot| slot.borrow_mut().take());
    if let Some(cache) = taken {
        let mut guard = TakenPhysicalPathCacheGuard { cache: Some(cache) };
        let cache_mut = guard.cache.as_mut().expect("cache just inserted");
        let res_a = match cache_mut.dir_roots.get(root_a) {
            Some(cached) => cached.clone(),
            None => {
                let resolved = resolve_cached_dir_root(root_a, Some(&mut cache_mut.ancestors));
                cache_mut.dir_roots.insert(root_a.to_path_buf(), resolved.clone());
                resolved
            }
        };
        let res_b = match cache_mut.dir_roots.get(root_b) {
            Some(cached) => cached.clone(),
            None => {
                let resolved = resolve_cached_dir_root(root_b, Some(&mut cache_mut.ancestors));
                cache_mut.dir_roots.insert(root_b.to_path_buf(), resolved.clone());
                resolved
            }
        };
        return compare_cached_dir_root_resolutions(root_a, &res_a, root_b, &res_b);
    }

    let res_a = resolve_cached_dir_root(root_a, None);
    let res_b = resolve_cached_dir_root(root_b, None);
    compare_cached_dir_root_resolutions(root_a, &res_a, root_b, &res_b)
}

/// Compare two **skill placement entries** at the directory-entry level (never
/// following a leaf symlink/junction to its pointee!) using volume-aware OS
/// file identity (`(volume_serial, file_index)` with `FILE_FLAG_OPEN_REPARSE_POINT`
/// on Windows, `(dev, ino)` via `symlink_metadata` on Unix), without ever waking
/// stopped WSL distros or offline roots (`R2-05`, `R2-07`).
///
/// Guarantees:
/// - Distinct coexisting NTFS directories (`Straße` vs `STRASSE`) return `false`.
/// - Case aliases of the same NTFS/APFS entry (`DemoSkill` vs `demoskill`) return `true`.
/// - Parent-directory symlink aliases (`alias_dir/demo` vs `real_dir/demo`) return `true`.
/// - A symlink entry (`target/demo -> central/demo`) and its pointee (`central/demo`)
///   or a different symlink (`other/demo -> central/demo`) return `false`.
pub(crate) fn same_physical_entry_non_waking(path_a: &Path, path_b: &Path) -> bool {
    let a_str = path_a.to_string_lossy();
    let b_str = path_b.to_string_lossy();
    if a_str.trim().is_empty() || b_str.trim().is_empty() {
        return false;
    }

    let taken = ACTIVE_PHYSICAL_PATH_CACHE.with(|slot| slot.borrow_mut().take());
    if let Some(cache) = taken {
        let mut guard = TakenPhysicalPathCacheGuard { cache: Some(cache) };
        let cache_mut = guard.cache.as_mut().expect("cache just inserted");
        let res_a = match cache_mut.entries.get(path_a) {
            Some(cached) => cached.clone(),
            None => {
                let resolved = resolve_cached_entry(path_a, Some(&mut cache_mut.ancestors));
                cache_mut.entries.insert(path_a.to_path_buf(), resolved.clone());
                resolved
            }
        };
        let res_b = match cache_mut.entries.get(path_b) {
            Some(cached) => cached.clone(),
            None => {
                let resolved = resolve_cached_entry(path_b, Some(&mut cache_mut.ancestors));
                cache_mut.entries.insert(path_b.to_path_buf(), resolved.clone());
                resolved
            }
        };
        return compare_cached_entry_resolutions(path_a, &res_a, path_b, &res_b);
    }

    let res_a = resolve_cached_entry(path_a, None);
    let res_b = resolve_cached_entry(path_b, None);
    compare_cached_entry_resolutions(path_a, &res_a, path_b, &res_b)
}

/// Coarse pre-filter bucket key for `PhysicalEntrySet` (never trusted as final
/// identity — exact volume-aware equality is always verified with
/// [`same_physical_entry_non_waking`], `R2-07`).
pub(crate) fn physical_entry_bucket_key(
    path: &Path,
    parent_memo: &mut HashMap<PathBuf, String>,
) -> String {
    let raw = path.to_string_lossy();
    if target_registry::is_wsl_unc_path(&raw) {
        return canonical_wsl_lexical_key(&raw);
    }
    let (Some(parent), Some(leaf_os)) = (path.parent(), path.file_name()) else {
        return canonical_wsl_or_local_dir_key(&raw);
    };
    let parent_key = match parent_memo.get(parent) {
        Some(cached) => cached.clone(),
        None => {
            let key = canonical_wsl_or_local_dir_key(&parent.to_string_lossy());
            parent_memo.insert(parent.to_path_buf(), key.clone());
            key
        }
    };
    let leaf = leaf_os.to_string_lossy();
    let ci = target_registry::dir_uses_case_insensitive_fs(&parent.to_string_lossy());
    let folded_leaf = target_registry::fold_relative_path_for_fs(&leaf, ci);
    format!("{parent_key}/{folded_leaf}")
}

struct PhysicalEntrySet {
    buckets: HashMap<String, Vec<PathBuf>>,
}

impl PhysicalEntrySet {
    fn new() -> Self {
        Self {
            buckets: HashMap::new(),
        }
    }

    fn insert(&mut self, path: &Path, parent_memo: &mut HashMap<PathBuf, String>) -> bool {
        let bucket_key = physical_entry_bucket_key(path, parent_memo);
        let bucket = self.buckets.entry(bucket_key).or_default();
        if bucket
            .iter()
            .any(|existing| same_physical_entry_non_waking(existing, path))
        {
            return false;
        }
        bucket.push(path.to_path_buf());
        true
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
    hermes_profiles::with_wsl_probe_pass(|| audit_library_identity_in_pass(store))
}

fn audit_library_identity_in_pass(store: &SkillStore) -> Result<LibraryIdentityReportDto, AppError> {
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
/// waking stopped WSL distros, following symlink cycles, descending into
/// external symlinked container directories, or crossing embedded bundle
/// `skills/` containers (`AGY-W8-W1-4`, `CODEX-W8-W1-10`, `R2-05`).
///
/// Returns `(relative_path, entry_path, read_dir_path)` where `read_dir_path`
/// is the validated real directory for reading `SKILL.md`.
fn collect_live_target_skill_dirs(root: &Path, recursive: bool) -> Vec<(String, PathBuf, PathBuf)> {
    let validated_root = match resolve_path_non_waking(root, true, false) {
        NonWakingPathStatus::Resolved {
            resolved_path,
            is_dir: true,
            ..
        } => resolved_path,
        _ => return Vec::new(),
    };
    let mut results = Vec::new();
    let mut visited = HashSet::new();
    walk_live_target_dirs(
        &validated_root,
        &validated_root,
        recursive,
        &mut visited,
        &mut results,
    );
    results
}

fn walk_live_target_dirs(
    root: &Path,
    dir: &Path,
    recursive: bool,
    visited: &mut HashSet<PathBuf>,
    results: &mut Vec<(String, PathBuf, PathBuf)>,
) {
    let Some(canonical) = canonicalize_dir_non_waking(dir) else {
        return;
    };
    if !visited.insert(canonical) {
        return;
    }

    record_test_fs_access(dir);
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };

    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if should_skip_dir_name(&name) {
            continue;
        }

        let path = entry.path();
        match inspect_dir_entry_non_waking(&path) {
            SafeEntryResolution::Skip => continue,
            SafeEntryResolution::SafeLinkToDir { resolved } => {
                // Allow a validated leaf skill symlink/junction to supply its
                // `SKILL.md` marker, but NEVER recursively descend through a
                // symlinked container directory (`CODEX-W8-W1-10`).
                if scanner::has_safe_skill_marker(&resolved) {
                    if let Ok(rel_os) = path.strip_prefix(root) {
                        let rel = target_registry::normalize_relative_path(&rel_os.to_string_lossy());
                        if !rel.is_empty() {
                            results.push((rel, path, resolved));
                        }
                    }
                }
            }
            SafeEntryResolution::RealDir => {
                if scanner::has_safe_skill_marker(&path) {
                    if let Ok(rel_os) = path.strip_prefix(root) {
                        let rel = target_registry::normalize_relative_path(&rel_os.to_string_lossy());
                        if !rel.is_empty() {
                            results.push((rel, path.clone(), path));
                        }
                    }
                    continue;
                }

                if !recursive {
                    continue;
                }
                // Skip embedded bundle containers (e.g. `<bundle>/skills/<nested>`).
                let nested_skills = path.join("skills");
                if path != root
                    && !matches!(
                        inspect_dir_entry_non_waking(&nested_skills),
                        SafeEntryResolution::Skip
                    )
                {
                    continue;
                }
                walk_live_target_dirs(root, &path, true, visited, results);
            }
        }
    }
}

struct CollisionScanRoot {
    origin_target_id: String,
    origin_label: String,
    skills_dir: String,
    root_key: String,
    recursive: bool,
    is_deploy_target: bool,
    surface_id: Option<String>,
}

fn collect_surface_collision_roots(
    store: &SkillStore,
    target: &DeploymentTargetRecord,
) -> Result<Vec<CollisionScanRoot>, AppError> {
    let effective_dir = effective_target_skills_dir(store, target);
    let target_root_key = canonical_wsl_or_local_dir_key(&effective_dir);
    let mut roots: Vec<CollisionScanRoot> = vec![CollisionScanRoot {
        origin_target_id: target.id.clone(),
        origin_label: target.display_name.clone(),
        skills_dir: effective_dir.clone(),
        root_key: target_root_key.clone(),
        recursive: target.recursive_scan,
        is_deploy_target: true,
        surface_id: None,
    }];
    let mut index_by_key: HashMap<String, usize> = HashMap::new();
    if !target_root_key.is_empty() {
        index_by_key.insert(target_root_key.clone(), 0);
    }

    let all_targets = store.list_deployment_targets().map_err(AppError::db)?;
    let target_by_id: HashMap<&str, &DeploymentTargetRecord> = all_targets
        .iter()
        .map(|t| (t.id.as_str(), t))
        .collect();
    let disabled_tools = tool_service::disabled_tools_set(store);

    let surfaces = agent_surfaces::list_agent_surfaces(store, false).unwrap_or_default();
    for surface in surfaces {
        let surface_reads_target = surface.read_roots.iter().any(|r| {
            r.target_id.as_deref() == Some(target.id.as_str())
                || r.resolved_path.as_deref().is_some_and(|p| {
                    same_physical_dir_root_non_waking(Path::new(p), Path::new(&effective_dir))
                })
        });
        if !surface_reads_target {
            continue;
        }

        for read_root in &surface.read_roots {
            let is_dir_root = matches!(
                read_root.root,
                SurfaceRootKind::SharedUserDir
                    | SurfaceRootKind::GlobalAgentDir { .. }
                    | SurfaceRootKind::InstanceTargetDir { .. }
                    | SurfaceRootKind::CustomPath { .. }
                    | SurfaceRootKind::VendorSystemDir { .. }
                    | SurfaceRootKind::VendorSyncedDir { .. }
            );
            if !is_dir_root {
                continue;
            }
            let Some(ref resolved_path) = read_root.resolved_path else {
                continue;
            };
            if resolved_path.trim().is_empty() {
                continue;
            }

            // Skip explicitly disabled global/registered targets (except the deploy target itself).
            if let Some(ref tid) = read_root.target_id {
                if tid != &target.id
                    && target_by_id
                        .get(tid.as_str())
                        .is_some_and(|rec| !rec.enabled)
                {
                    continue;
                }
            }
            if let SurfaceRootKind::GlobalAgentDir { ref agent_key, .. } = read_root.root {
                if read_root.target_id.as_deref() != Some(target.id.as_str())
                    && disabled_tools.contains(agent_key)
                {
                    continue;
                }
            }

            let root_key = canonical_wsl_or_local_dir_key(resolved_path);
            if root_key.is_empty() {
                continue;
            }
            let recursive = read_root.root.is_recursive()
                || read_root
                    .target_id
                    .as_deref()
                    .and_then(|tid| target_by_id.get(tid))
                    .is_some_and(|rec| rec.recursive_scan);

            if let Some(existing_idx) = index_by_key.get(&root_key).copied().or_else(|| {
                roots.iter().position(|existing| {
                    same_physical_dir_root_non_waking(
                        Path::new(&existing.skills_dir),
                        Path::new(resolved_path),
                    )
                })
            }) {
                roots[existing_idx].recursive |= recursive;
                continue;
            }

            let origin_target_id = read_root
                .target_id
                .clone()
                .unwrap_or_else(|| format!("surface:{}:{}", surface.surface_id, read_root.label));
            index_by_key.insert(root_key.clone(), roots.len());
            roots.push(CollisionScanRoot {
                origin_target_id,
                origin_label: read_root.label.clone(),
                skills_dir: resolved_path.clone(),
                root_key,
                recursive,
                is_deploy_target: false,
                surface_id: Some(surface.surface_id.clone()),
            });
        }
    }

    Ok(roots)
}

/// Check whether deploying `skill_id` to `(target_id, dest_rel_path)` would
/// collide by normalized frontmatter `name:` with another active deployment or
/// unmanaged live skill already on `target_id` or any enabled agent surface
/// reading `target_id` (`CODEX-W8-W1-12`).
///
/// Strictly non-waking: never probes `\\wsl.localhost\...` or `\\wsl$\...`
/// roots or symlink targets whose WSL distribution is not currently running.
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
    check_target_deploy_collisions_with_projected(store, &skill, &target, dest_rel_path, &[])
}

/// Target-record variant of [`check_target_deploy_collisions`] that works on an
/// in-memory preview target (such as dry-run against unseeded `shared:user_agents`)
/// without requiring a persisted `deployment_targets` row.
#[allow(dead_code)]
pub(crate) fn check_target_deploy_collisions_for_target(
    store: &SkillStore,
    skill: &SkillRecord,
    target: &DeploymentTargetRecord,
    dest_rel_path: &str,
) -> Result<Vec<IdentityCollisionWarningDto>, AppError> {
    check_target_deploy_collisions_with_projected(store, skill, target, dest_rel_path, &[])
}

/// Load all unified `deployments` rows across all registered targets without
/// modifying `target_registry.rs` (owned by Lane 1A).
pub(crate) fn list_all_deployments_from_store(
    store: &SkillStore,
) -> Result<Vec<DeploymentRecord>, AppError> {
    let targets = store.list_deployment_targets().map_err(AppError::db)?;
    let mut all = Vec::new();
    for t in targets {
        let mut deps = store
            .list_deployments_for_target(&t.id)
            .map_err(AppError::db)?;
        all.append(&mut deps);
    }
    Ok(all)
}

/// Surface-wide and batch-aware variant of [`check_target_deploy_collisions_for_target`]
/// (`CODEX-W8-W1-12`, `CODEX-W8-W1-13`).
pub(crate) fn check_target_deploy_collisions_with_projected(
    store: &SkillStore,
    skill: &SkillRecord,
    target: &DeploymentTargetRecord,
    dest_rel_path: &str,
    projected_additions: &[ProjectedBatchEntry],
) -> Result<Vec<IdentityCollisionWarningDto>, AppError> {
    hermes_profiles::with_wsl_probe_pass(|| {
        with_physical_path_cache(|| {
            check_target_deploy_collisions_with_projected_in_pass(
                store,
                skill,
                target,
                dest_rel_path,
                projected_additions,
            )
        })
    })
}

fn check_target_deploy_collisions_with_projected_in_pass(
    store: &SkillStore,
    skill: &SkillRecord,
    target: &DeploymentTargetRecord,
    dest_rel_path: &str,
    projected_additions: &[ProjectedBatchEntry],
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

    let effective_skills_dir = effective_target_skills_dir(store, target);
    let candidate_rel = target_registry::normalize_relative_path(dest_rel_path);
    let candidate_dest = safety::join_rel_segments(Path::new(&effective_skills_dir), &candidate_rel);
    let mut parent_memo: HashMap<PathBuf, String> = HashMap::new();

    let scan_roots = collect_surface_collision_roots(store, target)?;
    let all_targets = store.list_deployment_targets().map_err(AppError::db)?;
    let all_deployments = list_all_deployments_from_store(store)?;

    // Group active deployments by their target's effective physical root key so
    // shipped `global://<tool>` placeholders and shared roots attribute tracked
    // deployments accurately (`R2-13`).
    let target_effective_dir_by_id: HashMap<&str, String> = all_targets
        .iter()
        .map(|t| (t.id.as_str(), effective_target_skills_dir(store, t)))
        .collect();
    let target_root_key_by_id: HashMap<&str, String> = target_effective_dir_by_id
        .iter()
        .map(|(&id, dir)| (id, canonical_wsl_or_local_dir_key(dir)))
        .collect();
    let mut deps_by_root_key: HashMap<String, Vec<&DeploymentRecord>> = HashMap::new();
    for dep in &all_deployments {
        if !dep.enabled {
            continue;
        }
        let Some(root_key) = target_root_key_by_id.get(dep.target_id.as_str()) else {
            continue;
        };
        if !root_key.is_empty() {
            deps_by_root_key
                .entry(root_key.clone())
                .or_default()
                .push(dep);
        }
    }

    let mut warnings = Vec::new();
    let mut seen_physical_entries = PhysicalEntrySet::new();

    for root in &scan_roots {
        let root_unavailable = matches!(
            resolve_path_non_waking(Path::new(&root.skills_dir), true, false),
            NonWakingPathStatus::UnavailableOffline { .. }
                | NonWakingPathStatus::HopLimitOrLoop { .. }
        );
        let root_stopped_wsl =
            root_unavailable || is_offline_or_stopped_wsl_path(&root.skills_dir).is_some();

        // 1. Tracked deployments residing under this scan root.
        let mut root_deps: Vec<&DeploymentRecord> = deps_by_root_key
            .get(&root.root_key)
            .cloned()
            .unwrap_or_default();
        // Also capture tracked deployments whose target root is a physical directory
        // alias of `root.skills_dir` with a different lexical root key.
        for dep in &all_deployments {
            if !dep.enabled {
                continue;
            }
            let Some(dep_root_dir) = target_effective_dir_by_id.get(dep.target_id.as_str()) else {
                continue;
            };
            if target_root_key_by_id
                .get(dep.target_id.as_str())
                .is_some_and(|k| k == &root.root_key)
            {
                continue;
            }
            if same_physical_dir_root_non_waking(Path::new(dep_root_dir), Path::new(&root.skills_dir))
            {
                root_deps.push(dep);
            }
        }

        if !root_deps.is_empty() {
            // Prefer deployments belonging to the deploy target itself when multiple
            // targets share one physical root (`shared:user_agents` vs `global:cline`).
            let mut ordered: Vec<&DeploymentRecord> = root_deps;
            ordered.sort_by(|a, b| {
                let a_primary = a.target_id == root.origin_target_id;
                let b_primary = b.target_id == root.origin_target_id;
                b_primary
                    .cmp(&a_primary)
                    .then_with(|| a.relative_path.cmp(&b.relative_path))
                    .then_with(|| a.id.cmp(&b.id))
            });

            for dep in ordered {
                let dep_rel = target_registry::normalize_relative_path(&dep.relative_path);
                let dep_effective_path = if dep.target_path.trim().starts_with("global://") {
                    target_effective_dir_by_id
                        .get(dep.target_id.as_str())
                        .map(|dir| safety::join_rel_segments(Path::new(dir), &dep_rel))
                        .unwrap_or_else(|| PathBuf::from(&dep.target_path))
                } else {
                    PathBuf::from(&dep.target_path)
                };

                // Re-deploying the same skill into its own physical slot (even when
                // exposed through another root) is not a collision against itself.
                if same_physical_entry_non_waking(&dep_effective_path, &candidate_dest) {
                    seen_physical_entries.insert(&dep_effective_path, &mut parent_memo);
                    if dep.skill_id == skill.id {
                        continue;
                    }
                } else if !seen_physical_entries.insert(&dep_effective_path, &mut parent_memo) {
                    continue;
                }

                let Some(dep_frontmatter_name) = resolve_active_deployment_frontmatter_name(
                    store,
                    dep,
                    &dep_effective_path,
                    &dep_rel,
                    root_stopped_wsl,
                )?
                else {
                    // Missing/stale on an accessible root: never emit a phantom collision.
                    continue;
                };

                if normalize_identity_key(&dep_frontmatter_name) != candidate_key {
                    continue;
                }

                let location_note = if root.is_deploy_target {
                    format!("at '{dep_rel}'")
                } else if let Some(ref surface_id) = root.surface_id {
                    format!(
                        "in {} at '{dep_rel}' (surface '{surface_id}')",
                        root.origin_label
                    )
                } else {
                    format!("in {} at '{dep_rel}'", root.origin_label)
                };

                warnings.push(IdentityCollisionWarningDto {
                    frontmatter_name: dep_frontmatter_name,
                    normalized_key: candidate_key.clone(),
                    target_id: dep.target_id.clone(),
                    candidate_skill_id: skill.id.clone(),
                    candidate_relative_path: candidate_rel.clone(),
                    colliding_relative_path: dep_rel,
                    colliding_path: dep_effective_path.to_string_lossy().to_string(),
                    colliding_skill_id: Some(dep.skill_id.clone()),
                    colliding_source: "tracked_deployment".to_string(),
                    message: format!(
                        "Frontmatter name '{}' collides with active deployment '{}' {}",
                        candidate_fm_name, dep.skill_id, location_note
                    ),
                });
            }
        }

        // 2. Live unmanaged (or unindexed cross-surface) skill directories on disk.
        if !root_stopped_wsl {
            scan_live_root_collisions(
                root,
                skill,
                &candidate_fm_name,
                &candidate_key,
                &candidate_rel,
                &candidate_dest,
                &mut parent_memo,
                &mut seen_physical_entries,
                &mut warnings,
            );
        }
    }

    // 3. Projected earlier additions in the same dry-run batch (`CODEX-W8-W1-13`).
    for proj in projected_additions {
        if proj.normalized_key != candidate_key {
            continue;
        }
        let proj_path = Path::new(&proj.target_path);
        if same_physical_entry_non_waking(proj_path, &candidate_dest) && proj.skill_id == skill.id {
            continue;
        }
        if !seen_physical_entries.insert(proj_path, &mut parent_memo) {
            continue;
        }
        warnings.push(IdentityCollisionWarningDto {
            frontmatter_name: proj.frontmatter_name.clone(),
            normalized_key: candidate_key.clone(),
            target_id: target.id.clone(),
            candidate_skill_id: skill.id.clone(),
            candidate_relative_path: candidate_rel.clone(),
            colliding_relative_path: proj.relative_path.clone(),
            colliding_path: proj.target_path.clone(),
            colliding_skill_id: Some(proj.skill_id.clone()),
            colliding_source: "tracked_deployment".to_string(),
            message: format!(
                "Frontmatter name '{}' collides with active deployment '{}' at '{}'",
                candidate_fm_name, proj.skill_id, proj.relative_path
            ),
        });
    }

    warnings.sort_by(|a, b| {
        a.target_id
            .cmp(&b.target_id)
            .then_with(|| a.colliding_relative_path.cmp(&b.colliding_relative_path))
            .then_with(|| a.colliding_skill_id.cmp(&b.colliding_skill_id))
            .then_with(|| a.colliding_source.cmp(&b.colliding_source))
    });

    Ok(warnings)
}

/// Resolve the frontmatter name of a tracked deployment.
///
/// - On a stopped WSL root (unavailable), falls back to `central_path` without
///   probing disk.
/// - On an accessible root, inspects disk without waking stopped WSL symlinks;
///   if the directory is missing or has no skill marker on disk, returns
///   `Ok(None)` so stale DB rows never produce phantom collisions (`CODEX-W8-W1-12`).
fn resolve_active_deployment_frontmatter_name(
    store: &SkillStore,
    dep: &DeploymentRecord,
    live_path: &Path,
    dep_rel: &str,
    root_stopped_wsl: bool,
) -> Result<Option<String>, AppError> {
    let leaf_fallback = dep_rel.rsplit('/').next().unwrap_or(dep_rel);
    let dep_stopped_wsl =
        root_stopped_wsl || is_offline_or_stopped_wsl_path(&live_path.to_string_lossy()).is_some();

    if dep_stopped_wsl {
        if let Some(other_skill) = store.get_skill_by_id(&dep.skill_id).map_err(AppError::db)? {
            let slug = folder_slug_from_path(&other_skill.central_path, &other_skill.name);
            let fallback = if slug.is_empty() {
                other_skill.name.as_str()
            } else {
                slug.as_str()
            };
            let (name, _) =
                resolve_dir_frontmatter_name(Path::new(&other_skill.central_path), fallback);
            return Ok(Some(name));
        }
        return Ok(Some(leaf_fallback.to_string()));
    }

    let read_dir = match inspect_dir_entry_non_waking(live_path) {
        SafeEntryResolution::RealDir => live_path.to_path_buf(),
        SafeEntryResolution::SafeLinkToDir { resolved } => resolved,
        SafeEntryResolution::Skip => return Ok(None),
    };
    if !scanner::has_safe_skill_marker(&read_dir) {
        return Ok(None);
    }

    let (name, from_fm) = resolve_dir_frontmatter_name(&read_dir, leaf_fallback);
    if from_fm {
        return Ok(Some(name));
    }

    if let Some(other_skill) = store.get_skill_by_id(&dep.skill_id).map_err(AppError::db)? {
        let slug = folder_slug_from_path(&other_skill.central_path, &other_skill.name);
        let fallback = if slug.is_empty() {
            other_skill.name.as_str()
        } else {
            slug.as_str()
        };
        let (central_name, _) =
            resolve_dir_frontmatter_name(Path::new(&other_skill.central_path), fallback);
        return Ok(Some(central_name));
    }

    Ok(Some(leaf_fallback.to_string()))
}

#[allow(clippy::too_many_arguments)]
fn scan_live_root_collisions(
    root: &CollisionScanRoot,
    candidate_skill: &SkillRecord,
    candidate_fm_name: &str,
    candidate_key: &str,
    candidate_rel: &str,
    candidate_dest: &Path,
    parent_memo: &mut HashMap<PathBuf, String>,
    seen_physical_entries: &mut PhysicalEntrySet,
    warnings: &mut Vec<IdentityCollisionWarningDto>,
) {
    let root_path = Path::new(&root.skills_dir);
    if matches!(
        inspect_dir_entry_non_waking(root_path),
        SafeEntryResolution::Skip
    ) {
        return;
    }

    for (rel, entry_path, read_dir) in collect_live_target_skill_dirs(root_path, root.recursive) {
        if same_physical_entry_non_waking(&entry_path, candidate_dest)
            || !seen_physical_entries.insert(&entry_path, parent_memo)
        {
            continue;
        }

        let leaf_fallback = rel.rsplit('/').next().unwrap_or(&rel);
        let (live_name, _) = resolve_dir_frontmatter_name(&read_dir, leaf_fallback);
        if normalize_identity_key(&live_name) != candidate_key {
            continue;
        }

        let location_note = if root.is_deploy_target {
            format!("at '{rel}'")
        } else if let Some(ref surface_id) = root.surface_id {
            format!("in {} at '{rel}' (surface '{surface_id}')", root.origin_label)
        } else {
            format!("in {} at '{rel}'", root.origin_label)
        };

        warnings.push(IdentityCollisionWarningDto {
            frontmatter_name: live_name,
            normalized_key: candidate_key.to_string(),
            target_id: root.origin_target_id.clone(),
            candidate_skill_id: candidate_skill.id.clone(),
            candidate_relative_path: candidate_rel.to_string(),
            colliding_relative_path: rel,
            colliding_path: entry_path.to_string_lossy().to_string(),
            colliding_skill_id: None,
            colliding_source: "unmanaged_live_entry".to_string(),
            message: format!(
                "Frontmatter name '{}' collides with unmanaged skill {}",
                candidate_fm_name, location_note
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

    fn create_test_dir_link(src: &Path, dst: &Path) -> bool {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(src, dst).is_ok()
        }
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_dir(src, dst).is_ok() {
                true
            } else {
                junction::create(src, dst).is_ok()
            }
        }
    }

    #[test]
    fn agy_w8_w1_11_folder_slug_preserves_unknown_and_identity_key_case_folds_unicode() {
        assert_eq!(folder_slug_from_path("/skills/unknown", "fallback"), "unknown");
        assert_eq!(
            folder_slug_from_path(r"C:\skills\unknown\", "fallback"),
            "unknown"
        );
        assert_eq!(folder_slug_from_path("", "fallback"), "fallback");
        assert_eq!(folder_slug_from_path("/", "fallback"), "fallback");
        assert_eq!(folder_slug_from_path("C:\\", "fallback"), "fallback");

        assert_eq!(
            normalize_identity_key("Straße"),
            normalize_identity_key("STRASSE")
        );
        assert_eq!(normalize_identity_key("Straße"), "strasse");
    }

    #[test]
    fn agy_w8_w1_4_and_codex_w8_w1_10_non_waking_links_and_no_external_container_recursion() {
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

        let target_dir = scratch.path().join("local-hermes");
        fs::create_dir_all(&target_dir).unwrap();
        let target = make_target(
            "instance:hermes:profile:safe-links",
            &target_dir.to_string_lossy(),
            true,
        );
        store.upsert_deployment_target(&target).unwrap();

        let _cand = create_library_skill(&store, "sk-cand", "handoff-cand", Some("handoff"));

        // 1. Direct stopped-WSL symlink AND 2-hop local->stopped-WSL symlink must be skipped safely.
        let stopped_wsl = PathBuf::from(r"\\wsl.localhost\dormant-distro\home\alice\.hermes\skills\bad");
        #[cfg(unix)]
        let hop2_ok = std::os::unix::fs::symlink(&stopped_wsl, scratch.path().join("hop2-wsl")).is_ok();
        #[cfg(windows)]
        let hop2_ok = std::os::windows::fs::symlink_dir(&stopped_wsl, scratch.path().join("hop2-wsl")).is_ok();
        if hop2_ok {
            let _ = create_test_dir_link(&stopped_wsl, &target_dir.join("direct-wsl"));
            let _ = create_test_dir_link(&scratch.path().join("hop2-wsl"), &target_dir.join("two-hop-wsl"));
            assert!(path_points_into_stopped_wsl(&target_dir.join("direct-wsl")));
            assert!(path_points_into_stopped_wsl(&target_dir.join("two-hop-wsl")));
            assert_eq!(
                inspect_dir_entry_non_waking(&target_dir.join("two-hop-wsl")),
                SafeEntryResolution::Skip
            );
        }

        // Verify scenario_service::ownership_key does not probe stopped WSL paths.
        let mut memo = HashMap::new();
        let wsl_key = crate::core::scenario_service::ownership_key(&stopped_wsl, &mut memo);
        assert_eq!(wsl_key, stopped_wsl);

        // 2. External symlinked container directory MUST NOT be recursively walked.
        let ext_container = scratch.path().join("external-container");
        let ext_nested = ext_container.join("nested-handoff");
        fs::create_dir_all(&ext_nested).unwrap();
        fs::write(ext_nested.join("SKILL.md"), "---\nname: handoff\n---\n").unwrap();
        assert!(create_test_dir_link(
            &ext_container,
            &target_dir.join("linked-container")
        ));

        // 3. External leaf skill symlink SHOULD still supply its `SKILL.md` marker.
        let ext_leaf = scratch.path().join("external-leaf-skill");
        fs::create_dir_all(&ext_leaf).unwrap();
        fs::write(ext_leaf.join("SKILL.md"), "---\nname: handoff\n---\n").unwrap();
        assert!(create_test_dir_link(&ext_leaf, &target_dir.join("linked-leaf")));

        let warnings =
            check_target_deploy_collisions(&store, "sk-cand", &target.id, "handoff-cand").unwrap();
        assert_eq!(
            warnings.len(),
            1,
            "expected only the leaf symlink collision, not external container recursion: {warnings:?}"
        );
        assert_eq!(warnings[0].colliding_relative_path, "linked-leaf");
    }

    #[test]
    fn codex_w8_w1_12_surface_wide_shared_to_codex_dedup_dual_roots_and_skip_missing_stale_row() {
        let scratch = central_repo::Scratch::new();
        let store = SkillStore::new(&scratch.path().join("db.sqlite")).unwrap();

        let home = scratch.path().join("home");
        let codex_skills = home.join(".codex").join("skills");
        let agents_skills = home.join(".agents").join("skills");
        fs::create_dir_all(&codex_skills).unwrap();
        fs::create_dir_all(&agents_skills).unwrap();

        // 1. Existing skill in `~/.codex/skills` must warn when deploying same-name skill to `shared:user_agents`.
        let codex_existing = codex_skills.join("codex-alpha");
        fs::create_dir_all(&codex_existing).unwrap();
        fs::write(
            codex_existing.join("SKILL.md"),
            "---\nname: shared-collide\n---\n",
        )
        .unwrap();

        let _cand = create_library_skill(
            &store,
            "sk-shared-cand",
            "shared-alpha",
            Some("shared-collide"),
        );

        let warnings = check_target_deploy_collisions(
            &store,
            "sk-shared-cand",
            target_registry::SHARED_USER_AGENTS_TARGET_ID,
            "shared-alpha",
        )
        .unwrap();
        assert_eq!(warnings.len(), 1, "expected Codex surface collision: {warnings:?}");
        assert_eq!(warnings[0].target_id, "global:codex");
        assert_eq!(warnings[0].colliding_relative_path, "codex-alpha");

        // 2. One physical skill exposed through BOTH `shared:user_agents` and `global:cline`
        //    must produce 1 warning for another skill and 0 warnings against itself!
        let shared_target = target_registry::ensure_shared_user_agents_target(&store).unwrap();
        let cline_target = store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: "global:cline".to_string(),
                kind: TargetKind::GlobalAgent,
                agent_key: "cline".to_string(),
                instance_key: None,
                project_id: None,
                display_name: "Cline".to_string(),
                skills_dir: agents_skills.to_string_lossy().to_string(),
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

        let _solo = create_library_skill(&store, "sk-solo-dual", "solo-dual", Some("dual-root"));
        let _other = create_library_skill(&store, "sk-other-dual", "other-dual", Some("dual-root"));
        let solo_path = agents_skills.join("solo-dual");
        fs::create_dir_all(&solo_path).unwrap();
        fs::write(solo_path.join("SKILL.md"), "---\nname: dual-root\n---\n").unwrap();

        for (dep_id, tid) in [("dep-solo-shared", &shared_target.id), ("dep-solo-cline", &cline_target.id)] {
            store
                .upsert_deployment(&DeploymentRecord {
                    id: dep_id.to_string(),
                    skill_id: "sk-solo-dual".to_string(),
                    target_id: tid.clone(),
                    relative_path: "solo-dual".to_string(),
                    target_path: solo_path.to_string_lossy().to_string(),
                    mode: "copy".to_string(),
                    enabled: true,
                    status: "ok".to_string(),
                    synced_at: Some(1),
                    last_error: None,
                    source_hash: None,
                    deployed_tree_oid: None,
                })
                .unwrap();
        }

        let dual_warnings = check_target_deploy_collisions(
            &store,
            "sk-other-dual",
            &shared_target.id,
            "other-dual",
        )
        .unwrap();
        assert_eq!(
            dual_warnings.len(),
            1,
            "single physical entry exposed via two roots must not warn twice: {dual_warnings:?}"
        );

        let self_warnings = check_target_deploy_collisions(
            &store,
            "sk-solo-dual",
            &cline_target.id,
            "solo-dual",
        )
        .unwrap();
        assert!(
            self_warnings.is_empty(),
            "single physical entry exposed via two roots must not warn against itself: {self_warnings:?}"
        );

        // 3. Stale enabled DB row whose on-disk directory was deleted must NOT produce a phantom warning.
        let _stale = create_library_skill(&store, "sk-stale", "stale-ghost", Some("ghost-name"));
        let _ghost_cand =
            create_library_skill(&store, "sk-ghost-cand", "ghost-cand", Some("ghost-name"));
        store
            .upsert_deployment(&DeploymentRecord {
                id: "dep-stale-missing".to_string(),
                skill_id: "sk-stale".to_string(),
                target_id: shared_target.id.clone(),
                relative_path: "stale-ghost".to_string(),
                target_path: agents_skills.join("stale-ghost").to_string_lossy().to_string(),
                mode: "copy".to_string(),
                enabled: true,
                status: "ok".to_string(),
                synced_at: Some(1),
                last_error: None,
                source_hash: None,
                deployed_tree_oid: None,
            })
            .unwrap();

        let ghost_warnings = check_target_deploy_collisions(
            &store,
            "sk-ghost-cand",
            &shared_target.id,
            "ghost-cand",
        )
        .unwrap();
        assert!(
            ghost_warnings.is_empty(),
            "missing stale deployment on an accessible local root must not produce phantom collisions: {ghost_warnings:?}"
        );
    }

    #[test]
    fn r2_05_non_waking_resolver_blocks_ancestor_alias_and_over_budget_links() {
        let scratch = crate::core::central_repo::Scratch::new();
        let offline_root = scratch.path().join("offline_root");
        let offline_skill = offline_root.join("child-skill");
        fs::create_dir_all(&offline_skill).unwrap();
        fs::write(
            offline_skill.join("SKILL.md"),
            "---\nname: child-skill\n---\n# Offline\n",
        )
        .unwrap();

        let parent = scratch.path().join("parent");
        fs::create_dir_all(&parent).unwrap();
        let alias = parent.join("alias");
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_dir(&offline_root, &alias).is_err() {
                junction::create(&offline_root, &alias).unwrap();
            }
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&offline_root, &alias).unwrap();
        }

        let _offline = OfflineRootGuard::new(vec![offline_root.clone()]);
        let log_guard = FsAccessLogGuard::start();

        let alias_child = alias.join("child-skill");
        assert!(matches!(
            resolve_path_non_waking(&alias_child, false, false),
            NonWakingPathStatus::UnavailableOffline { .. }
        ));
        assert_eq!(
            inspect_dir_entry_non_waking(&alias_child),
            SafeEntryResolution::Skip,
            "ancestor alias to offline root must never return RealDir"
        );
        assert!(canonicalize_dir_non_waking(&alias_child).is_none());
        assert!(collect_live_target_skill_dirs(&alias, false).is_empty());
        assert!(path_points_into_stopped_wsl(&alias_child));

        let offline_str = offline_root.to_string_lossy();
        for p in log_guard.snapshot() {
            let ps = p.to_string_lossy();
            assert!(
                !target_registry::same_platform_path(&ps, &offline_str)
                    && target_registry::strip_lexical_prefix(&ps, &offline_str).is_none(),
                "zero OS syscalls may touch offline_root, saw {}",
                p.display()
            );
        }

        // 17-hop chain (> MAX_LINK_HOPS = 16) must fail closed as HopLimitOrLoop
        // and never canonicalize or report RealDir.
        let chain_dir = scratch.path().join("hop-chain");
        let leaf_real = chain_dir.join("real");
        fs::create_dir_all(&leaf_real).unwrap();
        let mut prev = leaf_real;
        for i in 0..17 {
            let link = chain_dir.join(format!("hop-{i}"));
            #[cfg(windows)]
            {
                if std::os::windows::fs::symlink_dir(&prev, &link).is_err() {
                    junction::create(&prev, &link).unwrap();
                }
            }
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&prev, &link).unwrap();
            }
            prev = link;
        }
        assert!(matches!(
            resolve_path_non_waking(&prev, true, false),
            NonWakingPathStatus::HopLimitOrLoop { .. }
        ));
        assert_eq!(inspect_dir_entry_non_waking(&prev), SafeEntryResolution::Skip);
        assert!(canonicalize_dir_non_waking(&prev).is_none());
        assert!(path_points_into_stopped_wsl(&prev));
    }

    #[test]
    fn signoff_delta_unicode_home() {
        // Byte 8 falls inside multi-byte UTF-8 codepoints in `C:/abc/東京/hermes`
        // and `C:\א\hermes`; lexical WSL detection must never slice mid-codepoint.
        assert_eq!(is_any_wsl_path_lexical("C:/abc/東京/hermes"), None);
        assert_eq!(is_any_wsl_path_lexical(r"C:\א\hermes"), None);
        assert_eq!(is_any_wsl_path_lexical("/home/用户/.hermes"), None);

        assert!(is_any_wsl_path_lexical(r"\\wsl.localhost\Ubuntu\home\東京\.hermes").is_some());
        assert!(
            is_any_wsl_path_lexical(r"\\?\UNC\wsl.localhost\Ubuntu\home\東京\.hermes").is_some()
        );
        assert!(is_any_wsl_path_lexical(r"\\.\UNC\wsl$\Debian\home\א\.hermes").is_some());
        assert!(is_any_wsl_path_lexical("/mnt/wsl/Ubuntu/home/用户/.hermes").is_some());

        // Real local Unicode Hermes home works cleanly under local-only policy,
        // including when TempDir/HOME traverses an OS alias (`/var -> /private/var`,
        // Windows 8.3 short paths, or a directory junction/symlink).
        let scratch = crate::core::central_repo::Scratch::new();
        let unicode_home = scratch.path().join("東京").join("hermes");
        let prof_skills = unicode_home.join("profiles").join("用户-prof").join("skills");
        fs::create_dir_all(&prof_skills).unwrap();

        let expected_unicode_home =
            match resolve_path_non_waking_with_policy(&unicode_home, true, false, true) {
                NonWakingPathStatus::Resolved {
                    resolved_path,
                    is_dir: true,
                    ..
                } => resolved_path,
                other => panic!("expected resolved local Unicode Hermes home, got {other:?}"),
            };
        let discovered =
            crate::core::hermes_profiles::discover_hermes_profiles_in_root_with_policy(
                &unicode_home,
                true,
            )
            .unwrap();
        assert_eq!(discovered.len(), 1);
        assert_eq!(discovered[0].name, "用户-prof");
        assert_eq!(
            discovered[0].profile_dir,
            expected_unicode_home.join("profiles").join("用户-prof")
        );

        // Also prove deterministic alias-root traversal (`alias_root -> unicode_home`).
        let alias_home = scratch.path().join("alias-unicode-hermes");
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_dir(&unicode_home, &alias_home).is_err() {
                junction::create(&unicode_home, &alias_home).unwrap();
            }
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&unicode_home, &alias_home).unwrap();
        }
        let discovered_via_alias =
            crate::core::hermes_profiles::discover_hermes_profiles_in_root_with_policy(
                &alias_home,
                true,
            )
            .unwrap();
        assert_eq!(discovered_via_alias.len(), 1);
        assert_eq!(discovered_via_alias[0].name, "用户-prof");
        assert_eq!(
            discovered_via_alias[0].profile_dir,
            expected_unicode_home.join("profiles").join("用户-prof")
        );
    }

    #[test]
    fn w3_r2_offline_root_guard_matches_nested_aliased_temp_and_home() {
        let scratch = crate::core::central_repo::Scratch::new();
        let outer_real = scratch.path().join("outer-temp-real");
        let outer_alias = scratch.path().join("outer-temp-alias");
        let real_home = outer_real.join("real-home");
        let alias_home_under_real = outer_real.join("alias-home");
        fs::create_dir_all(&real_home).unwrap();

        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_dir(&outer_real, &outer_alias).is_err() {
                junction::create(&outer_real, &outer_alias).unwrap();
            }
            if std::os::windows::fs::symlink_dir(&real_home, &alias_home_under_real).is_err() {
                junction::create(&real_home, &alias_home_under_real).unwrap();
            }
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outer_real, &outer_alias).unwrap();
            std::os::unix::fs::symlink(&real_home, &alias_home_under_real).unwrap();
        }

        let spelling_double_alias = outer_alias
            .join("alias-home")
            .join("offline-leaf")
            .join("skills");
        let spelling_intermediate = outer_alias
            .join("real-home")
            .join("offline-leaf")
            .join("skills");
        let spelling_canonical = dunce::canonicalize(&real_home)
            .unwrap()
            .join("offline-leaf")
            .join("skills");

        let _guard = OfflineRootGuard::new(vec![
            spelling_double_alias.clone(),
            PathBuf::from(r"\\wsl.localhost\NeverWakeNestedDistro\home\dev\.hermes\skills"),
        ]);
        let fs_log = FsAccessLogGuard::start();

        assert!(
            is_offline_or_stopped_wsl_path(&spelling_double_alias.to_string_lossy()).is_some(),
            "outer_alias/alias_home spelling must match OfflineRootGuard"
        );
        assert!(
            is_offline_or_stopped_wsl_path(&spelling_intermediate.to_string_lossy()).is_some(),
            "intermediate outer_alias/real_home spelling must match OfflineRootGuard"
        );
        assert!(
            is_offline_or_stopped_wsl_path(&spelling_canonical.to_string_lossy()).is_some(),
            "canonical real_home spelling must match OfflineRootGuard"
        );
        let wsl_log = FsAccessLogGuard::start();
        assert!(
            is_offline_or_stopped_wsl_path(
                r"\\wsl.localhost\NeverWakeNestedDistro\home\dev\.hermes\skills\foo"
            )
            .is_some(),
            "WSL UNC root must match OfflineRootGuard without canonicalization"
        );
        assert!(
            wsl_log.snapshot().is_empty(),
            "WSL UNC OfflineRootGuard check must issue 0 FS probes: {:?}",
            wsl_log.snapshot()
        );
        drop(wsl_log);

        let probed = fs_log.snapshot();
        assert!(
            !probed.iter().any(|p| {
                let s = p.to_string_lossy();
                s.contains("offline-leaf")
                    || target_registry::is_wsl_unc_path(&s)
                    || is_any_wsl_path_lexical(&s).is_some()
            }),
            "OfflineRootGuard checks must never probe offline roots or WSL UNC paths: {probed:?}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn w3_r3_offline_root_guard_stops_before_wsl_unc_after_local_link_expansion() {
        let scratch = crate::core::central_repo::Scratch::new();
        let unrelated_offline = scratch.path().join("unrelated-offline");
        fs::create_dir_all(&unrelated_offline).unwrap();

        let local_bridge = scratch.path().join("local-wsl-bridge");
        let wsl_target = Path::new(r"\\wsl.localhost\unregistered-stopped-distro\home\user");

        if let Err(err) = std::os::windows::fs::symlink_dir(wsl_target, &local_bridge) {
            if err.raw_os_error() == Some(1314) {
                // Symlink privilege not held on this runner; skip OS-link step.
                return;
            }
            panic!("failed to create local WSL UNC symlink: {err}");
        }

        let _guard = OfflineRootGuard::new(vec![unrelated_offline.clone()]);
        hermes_profiles::set_test_running_wsl_distros(Some(vec![]));
        let fs_log = FsAccessLogGuard::start();

        let candidate = local_bridge.join("skills").join("foo");
        let guard_verdict = is_offline_or_stopped_wsl_path(&candidate.to_string_lossy());
        let resolve_verdict = resolve_path_non_waking(&candidate, false, false);
        let probed = fs_log.snapshot();
        hermes_profiles::set_test_running_wsl_distros(None);

        assert!(
            guard_verdict.is_some(),
            "expanding local link to stopped WSL UNC must return offline verdict"
        );
        assert!(
            matches!(resolve_verdict, NonWakingPathStatus::UnavailableOffline { .. }),
            "non-waking resolve through local WSL bridge must fail closed as UnavailableOffline, got: {resolve_verdict:?}"
        );
        assert!(
            !probed.iter().any(|p| {
                let s = p.to_string_lossy();
                let lower = s.to_ascii_lowercase();
                lower.contains("wsl.localhost")
                    || lower.contains("wsl$")
                    || target_registry::is_wsl_unc_path(&s)
            }),
            "zero filesystem calls may target any WSL UNC path after local link expansion: {probed:?}"
        );
    }

    #[test]
    fn w3_r4_offline_root_guard_stops_after_local_link_expands_into_offline_root() {
        let scratch = crate::core::central_repo::Scratch::new();
        let offline_root = scratch.path().join("offline-mount").join("skills-root");
        fs::create_dir_all(offline_root.join("sub").join("foo")).unwrap();

        let local_bridge = scratch.path().join("local-offline-bridge");
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_dir(&offline_root, &local_bridge).is_err() {
                junction::create(&offline_root, &local_bridge).unwrap();
            }
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&offline_root, &local_bridge).unwrap();
        }

        let _guard = OfflineRootGuard::new(vec![offline_root.clone()]);
        let fs_log = FsAccessLogGuard::start();

        let candidate = local_bridge.join("sub").join("foo");
        let guard_verdict = is_offline_or_stopped_wsl_path(&candidate.to_string_lossy());
        let resolve_verdict = resolve_path_non_waking(&candidate, false, false);
        let probed = fs_log.snapshot();

        assert!(
            guard_verdict.is_some(),
            "expanding local link into registered offline root must return offline verdict"
        );
        assert!(
            matches!(resolve_verdict, NonWakingPathStatus::UnavailableOffline { .. }),
            "non-waking resolve through local link to offline root must fail closed as UnavailableOffline, got: {resolve_verdict:?}"
        );
        assert!(
            !probed.iter().any(|p| {
                let s = p.to_string_lossy();
                s.contains("offline-mount") || s.contains("skills-root")
            }),
            "zero filesystem calls may touch offline_root or any path beneath it after local link expansion: {probed:?}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn win83_offline_root_guard_matches_nested_aliased_temp_and_home_under_short_path() {
        let scratch = crate::core::central_repo::Scratch::new();
        let long_base = scratch.path().join("runneradmin_long_home");
        fs::create_dir_all(&long_base).unwrap();

        let Some(short_base) = windows_short_path_for_test(&long_base) else {
            eprintln!(
                "[win83] volume has 8dot3name disabled for {}; skipping live 8.3 probe",
                long_base.display()
            );
            return;
        };
        assert!(
            short_base.to_string_lossy().contains('~'),
            "expected an 8.3 short path containing '~', got {}",
            short_base.display()
        );

        let outer_real = short_base.join("outer-temp-real");
        let outer_alias = short_base.join("outer-temp-alias");
        let real_home = outer_real.join("real-home");
        let alias_home_under_real = outer_real.join("alias-home");
        fs::create_dir_all(&real_home).unwrap();

        if std::os::windows::fs::symlink_dir(&outer_real, &outer_alias).is_err() {
            junction::create(&outer_real, &outer_alias).unwrap();
        }
        if std::os::windows::fs::symlink_dir(&real_home, &alias_home_under_real).is_err() {
            junction::create(&real_home, &alias_home_under_real).unwrap();
        }

        // Non-waking resolution must expand Windows 8.3 ancestors to match `dunce::canonicalize`.
        let expected_real_home = dunce::canonicalize(&real_home).unwrap();
        match resolve_path_non_waking(&outer_alias.join("real-home"), true, false) {
            NonWakingPathStatus::Resolved {
                resolved_path,
                is_dir: true,
                ..
            } => {
                assert!(
                    target_registry::same_platform_path(
                        &resolved_path.to_string_lossy(),
                        &expected_real_home.to_string_lossy(),
                    ),
                    "expected 8.3 ancestor to expand to '{}', got '{}'",
                    expected_real_home.display(),
                    resolved_path.display()
                );
            }
            other => panic!("expected Resolved dir for aliased 8.3 real-home, got {other:?}"),
        }

        // Literal '~' filenames that are NOT 8.3 aliases must still resolve cleanly.
        let literal_tilde = real_home.join("literal~tilde-dir");
        fs::create_dir_all(&literal_tilde).unwrap();
        match resolve_path_non_waking(&literal_tilde, true, false) {
            NonWakingPathStatus::Resolved {
                resolved_path,
                is_dir: true,
                ..
            } => {
                let expected_tilde = dunce::canonicalize(&literal_tilde).unwrap();
                assert!(
                    target_registry::same_platform_path(
                        &resolved_path.to_string_lossy(),
                        &expected_tilde.to_string_lossy(),
                    ),
                    "expected literal '~' dir '{}', got '{}'",
                    expected_tilde.display(),
                    resolved_path.display()
                );
            }
            other => panic!("expected Resolved dir for literal '~' dir, got {other:?}"),
        }

        // Stopped WSL UNC path containing '~' must never issue any FS probe.
        hermes_profiles::set_test_running_wsl_distros(Some(vec![]));
        let wsl_log = FsAccessLogGuard::start();
        let wsl_tilde_path = Path::new(r"\\wsl.localhost\Stopped83Distro\home\user~1\skills");
        assert!(matches!(
            resolve_path_non_waking(wsl_tilde_path, true, false),
            NonWakingPathStatus::UnavailableOffline { .. }
        ));
        assert!(
            wsl_log.snapshot().is_empty(),
            "stopped WSL UNC path containing '~' must issue 0 FS probes: {:?}",
            wsl_log.snapshot()
        );
        drop(wsl_log);
        hermes_profiles::set_test_running_wsl_distros(None);

        let spelling_double_alias = outer_alias
            .join("alias-home")
            .join("offline-leaf")
            .join("skills");
        let spelling_intermediate = outer_alias
            .join("real-home")
            .join("offline-leaf")
            .join("skills");
        let spelling_canonical = expected_real_home.join("offline-leaf").join("skills");

        let _guard = OfflineRootGuard::new(vec![
            spelling_double_alias.clone(),
            PathBuf::from(r"\\wsl.localhost\NeverWakeNestedDistro\home\dev\.hermes\skills"),
        ]);
        let fs_log = FsAccessLogGuard::start();

        assert!(
            is_offline_or_stopped_wsl_path(&spelling_double_alias.to_string_lossy()).is_some(),
            "outer_alias/alias_home 8.3 spelling must match OfflineRootGuard"
        );
        assert!(
            is_offline_or_stopped_wsl_path(&spelling_intermediate.to_string_lossy()).is_some(),
            "intermediate outer_alias/real_home 8.3 spelling must match OfflineRootGuard"
        );
        assert!(
            is_offline_or_stopped_wsl_path(&spelling_canonical.to_string_lossy()).is_some(),
            "canonical real_home spelling must match OfflineRootGuard"
        );
        assert!(
            matches!(
                resolve_path_non_waking(&spelling_intermediate, false, false),
                NonWakingPathStatus::UnavailableOffline { .. }
            ),
            "non-waking resolve on 8.3 intermediate offline path must fail closed"
        );

        let probed = fs_log.snapshot();
        assert!(
            !probed.iter().any(|p| {
                let s = p.to_string_lossy();
                s.contains("offline-leaf")
                    || target_registry::is_wsl_unc_path(&s)
                    || is_any_wsl_path_lexical(&s).is_some()
            }),
            "OfflineRootGuard checks under 8.3 short path must never probe offline roots or WSL UNC paths: {probed:?}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn win83_offline_root_guard_blocks_short_and_tilde_leaves_with_zero_probes() {
        let scratch = crate::core::central_repo::Scratch::new();
        let real_home = scratch.path().join("real-home");
        let alias_home = scratch.path().join("alias-home");
        let protected_long = real_home.join("protected-offline-leaf");
        let protected_sub = protected_long.join("sub");
        let tilde_offline = real_home.join("my~offline-leaf");
        let tilde_sub = tilde_offline.join("sub");
        fs::create_dir_all(&protected_sub).unwrap();
        fs::create_dir_all(&tilde_sub).unwrap();
        fs::write(protected_sub.join("SKILL.md"), "---\nname: secret\n---\n").unwrap();
        fs::write(tilde_sub.join("SKILL.md"), "---\nname: tilde\n---\n").unwrap();

        if std::os::windows::fs::symlink_dir(&real_home, &alias_home).is_err() {
            junction::create(&real_home, &alias_home).unwrap();
        }

        let Some(short_protected_full) = windows_short_path_for_test(&protected_long) else {
            eprintln!(
                "[win83] volume has 8dot3name disabled for {}; skipping short-leaf guard test",
                protected_long.display()
            );
            return;
        };
        let short_leaf = short_protected_full
            .file_name()
            .expect("8.3 short leaf name")
            .to_os_string();
        let short_leaf_lower = short_leaf.to_string_lossy().to_ascii_lowercase();
        assert!(
            short_leaf_lower.contains('~'),
            "expected 8.3 short leaf containing '~', got '{}'",
            short_leaf.to_string_lossy()
        );

        let tilde_short_leaf_lower = windows_short_path_for_test(&tilde_offline)
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_ascii_lowercase()));

        // (a) Verify `FindFirstFileW` expansion on a non-offline 8.3 directory IS logged.
        let allowed_long = real_home.join("allowed-long-dir");
        fs::create_dir_all(&allowed_long).unwrap();
        let allowed_short = windows_short_path_for_test(&allowed_long)
            .expect("8.3 short path for allowed-long-dir");
        let allowed_log = FsAccessLogGuard::start();
        let expanded_allowed = expand_windows_short_name_component(
            &allowed_short,
            allowed_short.file_name().unwrap(),
        );
        assert_eq!(
            expanded_allowed.as_deref(),
            Some(std::ffi::OsStr::new("allowed-long-dir"))
        );
        assert!(
            allowed_log
                .snapshot()
                .iter()
                .any(|p| target_registry::same_platform_path(
                    &p.to_string_lossy(),
                    &allowed_short.to_string_lossy()
                )),
            "FindFirstFileW lookup must be recorded in FsAccessLogGuard: {:?}",
            allowed_log.snapshot()
        );
        drop(allowed_log);

        // (b) Protected directory registered by LONG name + literal '~' offline leaf.
        {
            let _guard =
                OfflineRootGuard::new(vec![protected_long.clone(), tilde_offline.clone()]);
            let fs_log = FsAccessLogGuard::start();

            let short_queries = vec![
                real_home.join(&short_leaf),
                real_home.join(&short_leaf).join("sub").join("SKILL.md"),
                alias_home.join(&short_leaf),
                alias_home.join(&short_leaf).join("sub").join("SKILL.md"),
                real_home.join("my~offline-leaf"),
                alias_home.join("my~offline-leaf"),
                alias_home.join("my~offline-leaf").join("sub").join("SKILL.md"),
            ];
            for q in &short_queries {
                assert!(
                    is_offline_or_stopped_wsl_path(&q.to_string_lossy()).is_some(),
                    "OfflineRootGuard must block '{}'",
                    q.display()
                );
                assert!(
                    matches!(
                        resolve_path_non_waking(q, false, false),
                        NonWakingPathStatus::UnavailableOffline { .. }
                    ),
                    "resolve_path_non_waking(follow=false) must block '{}'",
                    q.display()
                );
                assert!(
                    matches!(
                        resolve_path_non_waking(q, true, false),
                        NonWakingPathStatus::UnavailableOffline { .. }
                    ),
                    "resolve_path_non_waking(follow=true) must block '{}'",
                    q.display()
                );
            }
            if let Some(ref tilde_short_leaf) = tilde_short_leaf_lower {
                let q = alias_home
                    .join(tilde_short_leaf)
                    .join("sub")
                    .join("SKILL.md");
                assert!(is_offline_or_stopped_wsl_path(&q.to_string_lossy()).is_some());
                assert!(matches!(
                    resolve_path_non_waking(&q, false, false),
                    NonWakingPathStatus::UnavailableOffline { .. }
                ));
            }

            let probed = fs_log.snapshot();
            assert!(
                !probed.iter().any(|p| {
                    let lower = p.to_string_lossy().to_ascii_lowercase();
                    lower.contains("protected-offline-leaf")
                        || lower.contains(&short_leaf_lower)
                        || lower.contains("my~offline-leaf")
                        || tilde_short_leaf_lower
                            .as_deref()
                            .is_some_and(|s| lower.contains(s))
                }),
                "zero FS accesses may touch protected long, 8.3 short, or literal-tilde leaves: {probed:?}"
            );
        }

        // (c) Protected directory registered by 8.3 SHORT leaf, queried by LONG leaf.
        {
            let _guard = OfflineRootGuard::new(vec![real_home.join(&short_leaf)]);
            let fs_log = FsAccessLogGuard::start();

            for q in [
                alias_home.join("protected-offline-leaf"),
                alias_home
                    .join("protected-offline-leaf")
                    .join("sub")
                    .join("SKILL.md"),
            ] {
                assert!(is_offline_or_stopped_wsl_path(&q.to_string_lossy()).is_some());
                assert!(matches!(
                    resolve_path_non_waking(&q, false, false),
                    NonWakingPathStatus::UnavailableOffline { .. }
                ));
            }

            let probed = fs_log.snapshot();
            assert!(
                !probed.iter().any(|p| {
                    let lower = p.to_string_lossy().to_ascii_lowercase();
                    lower.contains("protected-offline-leaf") || lower.contains(&short_leaf_lower)
                }),
                "short-registered OfflineRootGuard must never probe protected leaf by long or short name: {probed:?}"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn win83_interior_nul_paths_fail_closed_without_truncation_or_probes() {
        let scratch = crate::core::central_repo::Scratch::new();
        let long_dir = scratch.path().join("runneradmin_nul_target");
        let tilde_dir = scratch.path().join("literal~nuldir");
        fs::create_dir_all(&long_dir).unwrap();
        fs::create_dir_all(&tilde_dir).unwrap();
        fs::write(long_dir.join("SKILL.md"), "---\nname: target\n---\n").unwrap();
        fs::write(tilde_dir.join("SKILL.md"), "---\nname: tilde\n---\n").unwrap();

        let short_dir = windows_short_path_for_test(&long_dir).unwrap_or_else(|| long_dir.clone());

        assert!(!component_may_be_windows_short_name(std::ffi::OsStr::new(
            "RUNNER~1\0junk"
        )));
        assert!(!component_may_be_windows_short_name(std::ffi::OsStr::new(
            "literal~nuldir\0tail"
        )));

        let malformed_cases = [
            PathBuf::from(format!("{}\0junk", short_dir.display())),
            PathBuf::from(format!("{}\0junk\\SKILL.md", short_dir.display())),
            PathBuf::from(format!("{}\0tail", tilde_dir.display())),
            PathBuf::from(format!("{}\0tail\\SKILL.md", tilde_dir.display())),
            PathBuf::from(format!("{}\0suffix", long_dir.display())),
        ];

        let _guard = OfflineRootGuard::new(vec![scratch.path().join("unrelated-offline")]);
        let fs_log = FsAccessLogGuard::start();

        for bad in &malformed_cases {
            if let Some(leaf) = bad.file_name() {
                assert!(
                    expand_windows_short_name_component(bad, leaf).is_none(),
                    "expand_windows_short_name_component must reject interior NUL path '{bad:?}'"
                );
            }
            assert!(
                is_offline_or_stopped_wsl_path(&bad.to_string_lossy()).is_none(),
                "unrelated OfflineRootGuard must not match interior NUL path '{bad:?}'"
            );
            match resolve_path_non_waking(bad, true, false) {
                NonWakingPathStatus::IoError(msg) => {
                    assert!(
                        msg.to_ascii_lowercase().contains("nul"),
                        "expected invalid-input NUL error, got '{msg}'"
                    );
                }
                other => panic!(
                    "interior NUL path '{bad:?}' must fail closed with IoError, got {other:?}"
                ),
            }
            assert!(
                physical_entry_file_id_validated(bad).is_none(),
                "physical_entry_file_id_validated must reject interior NUL path '{bad:?}'"
            );
        }

        assert!(
            fs_log.snapshot().is_empty(),
            "interior NUL paths must issue 0 Win32 filesystem probes: {:?}",
            fs_log.snapshot()
        );
    }

    #[cfg(windows)]
    #[test]
    fn win83_offline_root_guard_scopes_junction_leaf_83_names_to_own_parent() {
        let scratch = crate::core::central_repo::Scratch::new();
        let targets_dir = scratch.path().join("targets");
        let links_dir = scratch.path().join("links");
        let alias_links_dir = scratch.path().join("alias-links");

        let canonical_target = targets_dir.join("Canonical-Skills-Folder");
        let target_sub = canonical_target.join("sub");
        let unrelated_sibling = links_dir.join("Canonical-Skills-Sibling");
        let junction_leaf = links_dir.join("Offline-Skills-Junction");

        fs::create_dir_all(&target_sub).unwrap();
        fs::create_dir_all(&unrelated_sibling).unwrap();
        fs::write(target_sub.join("SKILL.md"), "---\nname: offline\n---\n").unwrap();
        fs::write(unrelated_sibling.join("SKILL.md"), "---\nname: sibling\n---\n").unwrap();

        junction::create(&canonical_target, &junction_leaf).unwrap();
        if std::os::windows::fs::symlink_dir(&links_dir, &alias_links_dir).is_err() {
            junction::create(&links_dir, &alias_links_dir).unwrap();
        }

        let Some(junction_short_full) = windows_short_path_for_test(&junction_leaf) else {
            eprintln!(
                "[win83] volume has 8dot3name disabled for {}; skipping junction-leaf guard test",
                junction_leaf.display()
            );
            return;
        };
        let junction_short_leaf = junction_short_full
            .file_name()
            .expect("junction 8.3 short leaf")
            .to_os_string();
        let junction_short_lower = junction_short_leaf.to_string_lossy().to_ascii_lowercase();
        assert!(
            junction_short_lower.contains('~'),
            "expected junction 8.3 short leaf containing '~', got '{}'",
            junction_short_leaf.to_string_lossy()
        );

        let target_short_full = windows_short_path_for_test(&canonical_target)
            .expect("target 8.3 short path");
        let target_short_leaf = target_short_full
            .file_name()
            .expect("target 8.3 short leaf")
            .to_os_string();
        let target_short_lower = target_short_leaf.to_string_lossy().to_ascii_lowercase();

        let sibling_short_full = windows_short_path_for_test(&unrelated_sibling)
            .expect("sibling 8.3 short path");
        let sibling_short_leaf = sibling_short_full
            .file_name()
            .expect("sibling 8.3 short leaf")
            .to_os_string();
        assert!(
            sibling_short_leaf
                .to_string_lossy()
                .eq_ignore_ascii_case(&target_short_leaf.to_string_lossy()),
            "expected sibling short leaf '{}' to match target short leaf '{}' so cross-parent leakage would be caught",
            sibling_short_leaf.to_string_lossy(),
            target_short_leaf.to_string_lossy()
        );

        let _guard = OfflineRootGuard::new(vec![junction_leaf.clone()]);

        // (a) Protected junction leaf, its 8.3 short leaf, target long/short leaves,
        // and descendants under both direct and aliased ancestors must block with 0 probes
        // touching the junction or target.
        let fs_log = FsAccessLogGuard::start();
        let blocked_queries = [
            links_dir.join("Offline-Skills-Junction"),
            links_dir.join(&junction_short_leaf),
            links_dir
                .join(&junction_short_leaf)
                .join("sub")
                .join("SKILL.md"),
            alias_links_dir.join("Offline-Skills-Junction"),
            alias_links_dir.join(&junction_short_leaf),
            alias_links_dir
                .join(&junction_short_leaf)
                .join("sub")
                .join("SKILL.md"),
            targets_dir.join("Canonical-Skills-Folder"),
            targets_dir.join(&target_short_leaf),
            targets_dir
                .join(&target_short_leaf)
                .join("sub")
                .join("SKILL.md"),
        ];
        for q in &blocked_queries {
            assert!(
                is_offline_or_stopped_wsl_path(&q.to_string_lossy()).is_some(),
                "OfflineRootGuard must block '{}'",
                q.display()
            );
            assert!(
                matches!(
                    resolve_path_non_waking(q, false, false),
                    NonWakingPathStatus::UnavailableOffline { .. }
                ),
                "resolve_path_non_waking(follow=false) must block '{}'",
                q.display()
            );
            assert!(
                matches!(
                    resolve_path_non_waking(q, true, false),
                    NonWakingPathStatus::UnavailableOffline { .. }
                ),
                "resolve_path_non_waking(follow=true) must block '{}'",
                q.display()
            );
        }
        let probed = fs_log.snapshot();
        assert!(
            !probed.iter().any(|p| {
                let lower = p.to_string_lossy().to_ascii_lowercase();
                lower.contains("offline-skills-junction")
                    || lower.contains(&junction_short_lower)
                    || lower.contains("canonical-skills-folder")
                    || lower.contains(&target_short_lower)
            }),
            "zero FS accesses may touch protected junction or target under long or 8.3 spellings: {probed:?}"
        );
        drop(fs_log);

        // (b) Unrelated sibling in `links\` (whose 8.3 name collides with `targets\`'s
        // `CANONI~1`) MUST remain accessible by both long and 8.3 short paths.
        let expected_sibling = dunce::canonicalize(&unrelated_sibling).unwrap();
        for accessible in [
            links_dir.join("Canonical-Skills-Sibling"),
            links_dir.join(&sibling_short_leaf),
            alias_links_dir.join(&sibling_short_leaf),
        ] {
            assert!(
                is_offline_or_stopped_wsl_path(&accessible.to_string_lossy()).is_none(),
                "unrelated sibling '{}' must NOT be blocked by OfflineRootGuard",
                accessible.display()
            );
            match resolve_path_non_waking(&accessible, true, false) {
                NonWakingPathStatus::Resolved {
                    resolved_path,
                    is_dir: true,
                    ..
                } => {
                    assert!(
                        target_registry::same_platform_path(
                            &resolved_path.to_string_lossy(),
                            &expected_sibling.to_string_lossy()
                        ),
                        "expected unrelated sibling to resolve to '{}', got '{}'",
                        expected_sibling.display(),
                        resolved_path.display()
                    );
                }
                other => panic!(
                    "unrelated sibling '{}' must resolve cleanly, got {other:?}",
                    accessible.display()
                ),
            }
        }
    }

    #[test]
    fn physical_path_cache_deduplicates_stats_preserves_aliases_and_invalidates_on_mutation() {
        let scratch = tempfile::tempdir().unwrap();
        // Canonicalize base so macOS `/var` -> `/private/var` matches exact
        // `FsAccessLogGuard` keys (`AGY-SMD1J-4`, `CODEX-SMD1J-6`).
        let base = dunce::canonicalize(scratch.path()).unwrap();
        let target_a = base.join("target-a");
        let target_b = base.join("target-b");
        let alias_a = base.join("alias-a");
        fs::create_dir_all(&target_a).unwrap();
        fs::create_dir_all(&target_b).unwrap();

        let make_link = |dest: &Path, link: &Path| {
            #[cfg(windows)]
            {
                if std::os::windows::fs::symlink_dir(dest, link).is_err() {
                    junction::create(dest, link).unwrap();
                }
            }
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(dest, link).unwrap();
            }
        };
        let remove_link = |link: &Path| {
            #[cfg(windows)]
            {
                let _ = fs::remove_dir(link).or_else(|_| fs::remove_file(link));
            }
            #[cfg(unix)]
            {
                let _ = fs::remove_file(link);
            }
        };

        make_link(&target_a, &alias_a);

        let mut slots_a = Vec::new();
        for idx in 0..6 {
            let p = target_a.join(format!("skill-a-{idx}"));
            fs::create_dir_all(&p).unwrap();
            slots_a.push(p);
        }
        let mut slots_b = Vec::new();
        for idx in 0..8 {
            let p = target_b.join(format!("skill-b-{idx}"));
            fs::create_dir_all(&p).unwrap();
            slots_b.push(p);
        }

        with_physical_path_cache(|| {
            // (1) Deduplication across K * N comparisons: each `slots_b[j]` entry
            //     must be probed positively on cold pass (1..=2 calls), NOT K times.
            let fs_log = FsAccessLogGuard::start();
            for a in &slots_a {
                for b in &slots_b {
                    assert!(!same_physical_entry_non_waking(b, a));
                }
            }
            let probed = fs_log.snapshot();
            for b in &slots_b {
                let leaf_hits = probed.iter().filter(|p| *p == b).count();
                assert!(
                    (1..=2).contains(&leaf_hits),
                    "cached physical-entry lookup should probe {} 1..=2 times across all 6 skills, got {leaf_hits}",
                    b.display()
                );
            }

            // (2) Alias preservation: symlink/junction parent alias resolves to the
            //     exact same physical entry as `slots_a[0]`.
            let aliased_slot_0 = alias_a.join("skill-a-0");
            assert!(
                same_physical_entry_non_waking(&aliased_slot_0, &slots_a[0]),
                "aliased parent directory must match physical entry"
            );

            // (3) Distinguishing mutation invalidation (`CODEX-SMD1J-6`): retarget
            //     `alias_a` from `target_a` to `target_b` under the production
            //     `PhysicalPathMutationInvalidator` guard so the expected answer FLIPS
            //     from `true` to `false` (fails if eviction is suppressed!), while
            //     disjoint `slots_b[0]` stays cached (0 rereads).
            {
                let _inv = PhysicalPathMutationInvalidator::new(&alias_a);
                remove_link(&alias_a);
                make_link(&target_b, &alias_a);
            }

            let after_log = FsAccessLogGuard::start();
            assert!(
                !same_physical_entry_non_waking(&aliased_slot_0, &slots_a[0]),
                "retargeted alias_a must no longer match target_a/skill-a-0"
            );
            assert!(!same_physical_entry_non_waking(&slots_b[0], &slots_a[1]));
            let after_probed = after_log.snapshot();
            assert!(
                after_probed.iter().any(|p| p == &alias_a),
                "retargeted alias_a must be re-probed after invalidation: {after_probed:?}"
            );
            assert!(
                !after_probed.iter().any(|p| p == &slots_b[0]),
                "unrelated target-b entry must remain cached after alias_a mutation: {after_probed:?}"
            );
            assert!(
                !after_probed.iter().any(|p| p == &slots_a[0] || p == &slots_a[1]),
                "unrelated target-a entries must remain cached after alias_a mutation: {after_probed:?}"
            );
            assert!(
                same_physical_entry_non_waking(&alias_a.join("skill-b-0"), &slots_b[0]),
                "retargeted alias_a/skill-b-0 must now match target_b/skill-b-0"
            );
        });
    }

    #[test]
    fn physical_path_cache_invalidates_aliased_subtree_replaced_parent_and_local_offline_link() {
        let scratch = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(scratch.path()).unwrap();
        let real_root = base.join("real-root");
        let alias_root = base.join("alias-root");
        let alt_slot = base.join("alt-slot");
        let real_slot = real_root.join("slot");
        let real_child = real_slot.join("child");
        fs::create_dir_all(&real_child).unwrap();
        fs::create_dir_all(alt_slot.join("new-child")).unwrap();

        let make_link = |dest: &Path, link: &Path| {
            #[cfg(windows)]
            {
                if std::os::windows::fs::symlink_dir(dest, link).is_err() {
                    junction::create(dest, link).unwrap();
                }
            }
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(dest, link).unwrap();
            }
        };
        let remove_link = |link: &Path| {
            #[cfg(windows)]
            {
                let _ = fs::remove_dir(link).or_else(|_| fs::remove_file(link));
            }
            #[cfg(unix)]
            {
                let _ = fs::remove_file(link);
            }
        };

        make_link(&real_root, &alias_root);
        let alias_slot = alias_root.join("slot");
        let alias_child = alias_slot.join("child");

        let _wsl_guard = hermes_profiles::scoped_test_running_wsl_probe(Some(
            hermes_profiles::WslRunningProbeResult::Confirmed(Vec::new()),
        ));

        with_physical_path_cache(|| {
            // (1) Warm `real/slot/child` (traversed_link == false) and `real/slot`
            //     in `non_link_dirs`, plus a stopped WSL UNC entry.
            assert!(same_physical_entry_non_waking(&real_child, &real_child));
            let stopped_a = PathBuf::from(r"\\wsl.localhost\distro-a\home\u\.hermes\skills\s1");
            let stopped_b = PathBuf::from(r"\\wsl.localhost\distro-b\home\u\.hermes\skills\s2");
            assert!(same_physical_entry_non_waking(&stopped_a, &stopped_a));
            assert!(same_physical_entry_non_waking(&stopped_b, &stopped_b));

            // (2) Replace `alias/slot` with a brand-new directory containing a new `child`
            //     under `PhysicalPathMutationInvalidator`: cached `real/slot/child` MUST
            //     be evicted so it equals fresh `alias/slot/child` (`CODEX-SMD1J-2`).
            {
                let _inv = PhysicalPathMutationInvalidator::new(&alias_slot);
                let backup = real_root.join("slot-old");
                fs::rename(&alias_slot, &backup).unwrap();
                fs::create_dir_all(alias_slot.join("child")).unwrap();
            }
            assert!(
                same_physical_entry_non_waking(&real_child, &alias_child),
                "warmed real/slot/child must match fresh alias/slot/child after aliased copy swap"
            );

            // (3) Replace `alias/slot` (real dir) with a link pointing to `alt_slot`:
            //     retained `non_link_dirs` MUST NOT skip the new link hop for a newly
            //     encountered descendant `real/slot/new-child` (`CODEX-SMD1J-2`).
            {
                let _inv = PhysicalPathMutationInvalidator::new(&alias_slot);
                fs::remove_dir_all(&alias_slot).unwrap();
                make_link(&alt_slot, &alias_slot);
            }
            let cached_eq =
                same_physical_entry_non_waking(&real_slot.join("new-child"), &alt_slot.join("new-child"));
            let uncached_eq = with_fresh_physical_path_cache(|| {
                same_physical_entry_non_waking(
                    &real_slot.join("new-child"),
                    &alt_slot.join("new-child"),
                )
            });
            assert!(
                cached_eq && uncached_eq,
                "newly encountered child through replaced real/slot link must match uncached walk"
            );

            // (4) Local symlink previously cached as `UnavailableOffline` (pointing to
            //     an offline root) MUST evict when replaced with a local directory
            //     (`AGY-SMD1J-1`, `CODEX-SMD1J-2`), with zero accesses crossing the
            //     stopped boundary.
            let offline_dir = base.join("offline-stop-dir");
            fs::create_dir_all(&offline_dir).unwrap();
            let local_slot = base.join("local-retargeted-slot");
            make_link(&offline_dir, &local_slot);
            let local_target = base.join("local-real-dest");
            fs::create_dir_all(&local_target).unwrap();

            let _offline = OfflineRootGuard::new(vec![offline_dir.clone()]);
            let fs_log = FsAccessLogGuard::start();
            // Warm `local_slot` as `UnavailableOffline` in `dir_roots`.
            assert!(!same_physical_dir_root_non_waking(&local_slot, &local_target));

            // Replace `local_slot` link to point at `local_target`.
            {
                let _inv = PhysicalPathMutationInvalidator::new(&local_slot);
                remove_link(&local_slot);
                make_link(&local_target, &local_slot);
            }
            assert!(
                same_physical_dir_root_non_waking(&local_slot, &local_target),
                "replacing local symlink previously cached as UnavailableOffline must evict stale entry"
            );
            let probed = fs_log.snapshot();
            assert!(
                !probed.iter().any(|p| p.starts_with(&offline_dir)),
                "zero OS accesses may cross stopped offline boundary: {probed:?}"
            );

            // (5) WSL distro-scoped invalidation (`CODEX-SMD1J-4`): mutating `distro-a`
            //     must NOT evict unrelated `distro-b` entries.
            assert!(same_physical_entry_non_waking(&stopped_a, &stopped_a));
            assert!(same_physical_entry_non_waking(&stopped_b, &stopped_b));
            {
                let _inv = PhysicalPathMutationInvalidator::new(&stopped_a);
            }
            let (has_a, has_b) = ACTIVE_PHYSICAL_PATH_CACHE.with(|slot| {
                let g = slot.borrow();
                let c = g.as_ref().unwrap();
                (c.entries.contains_key(&stopped_a), c.entries.contains_key(&stopped_b))
            });
            assert!(!has_a, "distro-a entry must be evicted on distro-a mutation");
            assert!(has_b, "disjoint distro-b entry must survive distro-a mutation");
        });
    }
}
