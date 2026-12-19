//! Containment, protected-entry, Hermes bundled/Hub, local-only exposure,
//! single-observation, lock-ordering, and deferred atomic swap guards for
//! symmetric two-way target sync (`sm-w5y.4`) and inbox adoption (`sm-w5y.5`).

use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::{Condvar, Mutex, OnceLock};
use unicode_normalization::UnicodeNormalization;
use walkdir::WalkDir;

use crate::core::baseline::{
    self, folded_sha256, slash_path, validate_manifest_rel_path, BaselineFile, DeploymentTreeData,
    ManagedTreeEntry, GITIGNORE,
};
use crate::core::repo_lock::RepoLock;
use crate::core::skill_store::SkillStore;
use crate::core::skill_update_merge::exposure;
use crate::core::target_registry::hermes_profiles::{self, BundledManifest};
use crate::core::target_registry::{self, DeploymentTargetRecord, TargetKind};
use crate::core::{
    central_repo, content_hash, file_watcher, skill_metadata, skill_placement, sync_engine,
    tool_adapters, tool_service,
};

// ── canonical lock ordering: RepoLock -> per-target locks (CODEX-W2-17) ──

struct TargetLockTable {
    held: Mutex<HashSet<String>>,
    available: Condvar,
}

static TARGET_LOCK_TABLE: OnceLock<TargetLockTable> = OnceLock::new();

fn lock_table() -> &'static TargetLockTable {
    TARGET_LOCK_TABLE.get_or_init(|| TargetLockTable {
        held: Mutex::new(HashSet::new()),
        available: Condvar::new(),
    })
}

/// Held in-process per-target lock lease; released BEFORE `RepoLock` drops.
struct TargetLockLease {
    target_ids: Vec<String>,
}

impl TargetLockLease {
    fn acquire_sorted(mut target_ids: Vec<String>) -> Self {
        target_ids.sort();
        target_ids.dedup();
        if target_ids.is_empty() {
            return Self { target_ids };
        }
        let table = lock_table();
        let mut held = table.held.lock().unwrap_or_else(|e| e.into_inner());
        while target_ids.iter().any(|id| held.contains(id)) {
            held = table.available.wait(held).unwrap_or_else(|e| e.into_inner());
        }
        for id in &target_ids {
            held.insert(id.clone());
        }
        Self { target_ids }
    }
}

impl Drop for TargetLockLease {
    fn drop(&mut self) {
        if self.target_ids.is_empty() {
            return;
        }
        let table = lock_table();
        let mut held = table.held.lock().unwrap_or_else(|e| e.into_inner());
        for id in &self.target_ids {
            held.remove(id);
        }
        table.available.notify_all();
    }
}

/// Exclusive mutation lock acquiring `RepoLock` first and one or more target
/// locks second (sorted by `target_id`), releasing in strict LIFO order.
///
/// Exported `pub(crate)` so `target_sync`, `forget_deployment_locked`,
/// `commands::inbox`, and `cli::targets` share one deadlock-free lock discipline.
pub(crate) struct TargetMutationLock {
    _targets: TargetLockLease,
    _repo_lock: RepoLock,
}

impl TargetMutationLock {
    pub(crate) fn acquire(target_id: &str, reason: &str) -> Result<Self> {
        Self::acquire_many(vec![target_id.to_string()], reason)
    }

    pub(crate) fn acquire_many(target_ids: Vec<String>, reason: &str) -> Result<Self> {
        let repo_lock = RepoLock::acquire_foreground(reason)?;
        let targets = TargetLockLease::acquire_sorted(target_ids);
        Ok(Self {
            _targets: targets,
            _repo_lock: repo_lock,
        })
    }
}

// ── strict containment & path classification ──

/// Strict central-library containment check (`CODEX-1`): `central_path` must be
/// a real directory (never a symlink or Windows junction) strictly inside
/// `central_repo::skills_dir()`.
pub(crate) fn validated_library_dir(skill_name: &str, central_path: &str) -> Result<PathBuf> {
    let path = crate::commands::skills::library_dir(central_path)
        .map_err(|err| anyhow::anyhow!(err.message))?;
    match sync_engine::entry_kind(&path) {
        Ok(sync_engine::EntryKind::Absent) => {
            bail!("library copy of {skill_name} is missing: {}", path.display());
        }
        Ok(sync_engine::EntryKind::Symlink | sync_engine::EntryKind::Junction) => {
            bail!(
                "library copy of {skill_name} is a symlink or junction ({}); Skills Manager will not modify an aliased skill folder",
                path.display()
            );
        }
        Ok(sync_engine::EntryKind::Other) => {}
        Err(err) => {
            return Err(err).with_context(|| format!("failed to inspect {}", path.display()));
        }
    }
    let meta = std::fs::symlink_metadata(&path)
        .with_context(|| format!("failed to inspect {}", path.display()))?;
    if !meta.file_type().is_dir() {
        bail!(
            "library copy of {skill_name} is not a directory: {}",
            path.display()
        );
    }
    if !central_repo::is_strictly_inside(&path, &central_repo::skills_dir()) {
        bail!(
            "skill {skill_name} is recorded outside the library ({central_path}); refusing to modify it"
        );
    }
    Ok(path)
}

/// Validate a POSIX relative skill path beneath a target's `skills_dir`.
pub(crate) fn validate_relative_path(raw: &str) -> Result<String> {
    if raw.is_empty() {
        bail!("deployment relative_path must not be empty");
    }
    if raw.contains('\0') {
        bail!("deployment relative_path contains a NUL byte");
    }
    if raw.contains('\\') {
        bail!("deployment relative_path must use POSIX '/' separators: {raw:?}");
    }
    if raw.starts_with('/')
        || raw.ends_with('/')
        || Path::new(raw).is_absolute()
        || has_windows_drive_prefix(raw)
    {
        bail!("deployment relative_path must be relative to the target skills_dir: {raw:?}");
    }
    for segment in raw.split('/') {
        if segment.is_empty()
            || segment == "."
            || segment == ".."
            || segment.eq_ignore_ascii_case(".git")
        {
            bail!("deployment relative_path contains forbidden segment: {raw:?}");
        }
    }
    for component in Path::new(raw).components() {
        if !matches!(component, Component::Normal(_)) {
            bail!("deployment relative_path contains non-normal component: {raw:?}");
        }
    }
    Ok(raw.to_string())
}

fn has_windows_drive_prefix(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LocalRootNamespace {
    WindowsDrive(u8),
    Posix,
}

/// Parse an absolute, non-WSL, non-UNC local path purely lexically (zero FS I/O)
/// into `(root_namespace, root_prefix, normal_segments)`.
///
/// Rejects WSL UNC paths, network UNC shares (`\\server\share`, `//server/share`,
/// `\\?\UNC\...`), Windows device namespaces (`\\.\...`), relative paths, and any
/// `..` parent traversal segment.
fn parse_local_absolute_path(raw: &str) -> Option<(LocalRootNamespace, PathBuf, Vec<String>)> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || target_registry::is_wsl_unc_path(trimmed)
        || trimmed.split(['/', '\\']).any(|seg| seg == "..")
    {
        return None;
    }

    let cleaned = if let Some(rest) = trimmed
        .strip_prefix(r"\\?\")
        .or_else(|| trimmed.strip_prefix("//?/"))
    {
        let bytes = rest.as_bytes();
        if bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && matches!(bytes[2], b'\\' | b'/')
        {
            rest
        } else {
            return None;
        }
    } else {
        trimmed
    };

    if cleaned.starts_with(r"\\") || cleaned.starts_with("//") {
        return None;
    }

    if Path::new(cleaned)
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return None;
    }

    let bytes = cleaned.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
    {
        let drive_lower = bytes[0].to_ascii_lowercase();
        let drive_upper = bytes[0].to_ascii_uppercase() as char;
        let sep = if cfg!(windows) { '\\' } else { '/' };
        let prefix = PathBuf::from(format!("{drive_upper}:{sep}"));
        let segments = cleaned[3..]
            .split(['/', '\\'])
            .filter(|seg| !seg.is_empty() && *seg != ".")
            .map(str::to_string)
            .collect();
        return Some((LocalRootNamespace::WindowsDrive(drive_lower), prefix, segments));
    }

    if let Some(rest) = cleaned.strip_prefix('/') {
        let segments = rest
            .split('/')
            .filter(|seg| !seg.is_empty() && *seg != ".")
            .map(str::to_string)
            .collect();
        return Some((LocalRootNamespace::Posix, PathBuf::from("/"), segments));
    }

    None
}

fn is_macos_system_root_alias(cursor: &Path) -> bool {
    cfg!(target_os = "macos") && matches!(cursor.to_str(), Some("/var" | "/tmp" | "/etc"))
}

/// Walk a compatible local root path top-down from its root, inspecting each
/// ancestor with `sync_engine::entry_kind` BEFORE descending so redirected
/// symlinks/junctions never trigger descendant metadata or canonicalization I/O
/// (`CODEX-W3-10`).
///
/// Genuine Windows 8.3 short-path aliases (`RUNNER~1` -> `runneradmin`) report
/// `EntryKind::Other` and canonicalize cleanly; missing tails append onto the
/// deepest existing real ancestor.
fn canonicalize_local_root_top_down(prefix: &Path, segments: &[String]) -> Option<String> {
    let mut cursor = prefix.to_path_buf();
    let mut last_existing_real: Option<PathBuf> = None;

    for (idx, seg) in segments.iter().enumerate() {
        cursor.push(seg);
        #[cfg(test)]
        record_fs_probe(&cursor);
        match sync_engine::entry_kind(&cursor) {
            Ok(sync_engine::EntryKind::Other) => {
                last_existing_real = Some(cursor.clone());
            }
            Ok(sync_engine::EntryKind::Symlink | sync_engine::EntryKind::Junction) => {
                if idx == 0 && is_macos_system_root_alias(&cursor) {
                    last_existing_real = Some(cursor.clone());
                } else {
                    return None;
                }
            }
            Ok(sync_engine::EntryKind::Absent) => {
                let base = last_existing_real.as_deref().unwrap_or(prefix);
                #[cfg(test)]
                record_fs_probe(base);
                let mut canon = dunce::canonicalize(base).ok()?;
                for tail_seg in &segments[idx..] {
                    canon.push(tail_seg);
                }
                return Some(canon.to_string_lossy().into_owned());
            }
            Err(_) => return None,
        }
    }

    let base = last_existing_real.as_deref().unwrap_or(prefix);
    #[cfg(test)]
    record_fs_probe(base);
    let canon = dunce::canonicalize(base).ok()?;
    Some(canon.to_string_lossy().into_owned())
}

/// Scoped canonical root-alias fallback when lexical prefix matching fails:
/// requires identical local absolute volume/root namespace and an exact lexical
/// suffix match on `rel` BEFORE issuing any filesystem probe (`CODEX-W3-10`).
fn match_canonical_local_root_alias(
    recorded_target_path: &str,
    target_skills_dir: &str,
    rel: &str,
) -> Option<String> {
    let (rec_ns, rec_prefix, rec_segs) = parse_local_absolute_path(recorded_target_path)?;
    let (root_ns, root_prefix, root_segs) = parse_local_absolute_path(target_skills_dir)?;
    if rec_ns != root_ns {
        return None;
    }

    let rel_segs: Vec<&str> = rel.split('/').collect();
    if rec_segs.len() <= rel_segs.len() {
        return None;
    }

    let case_insensitive_rel = target_registry::path_uses_case_insensitive_segments(target_skills_dir);
    let split_idx = rec_segs.len() - rel_segs.len();
    let suffix_matches = rec_segs[split_idx..]
        .iter()
        .zip(rel_segs.iter())
        .all(|(rec_seg, rel_seg)| {
            if case_insensitive_rel {
                rec_seg.eq_ignore_ascii_case(rel_seg)
            } else {
                rec_seg == rel_seg
            }
        });
    if !suffix_matches {
        return None;
    }

    let canon_rec_root = canonicalize_local_root_top_down(&rec_prefix, &rec_segs[..split_idx])?;
    let canon_target_root = canonicalize_local_root_top_down(&root_prefix, &root_segs)?;
    target_registry::same_platform_path(&canon_rec_root, &canon_target_root)
        .then(|| rel.to_string())
}

/// Strict target containment check:
/// 1. Runs purely lexical checks (including the non-waking WSL running-distro
///    guard) BEFORE issuing any filesystem syscall (`AGY-W2-2`, `CODEX-W2-8`).
/// 2. Checks `target.skills_dir` and every existing intermediate ancestor via
///    `sync_engine::entry_kind` (catching symlinks AND Windows junctions, even
///    when the leaf does not exist yet — `CODEX-W2-18`).
/// 3. Requires confirmed canonical containment inside `target.skills_dir`.
pub(crate) fn validated_target_path(
    target: &DeploymentTargetRecord,
    relative_path: &str,
    recorded_target_path: &str,
) -> Result<PathBuf> {
    validated_target_path_under_root(
        &target.id,
        "skills_dir",
        &target.skills_dir,
        relative_path,
        recorded_target_path,
    )
}

/// Root-parameterized variant of [`validated_target_path`] so `ProjectDir` /
/// `LinkedWorkspace` deployments stored in `target.disabled_dir` receive the
/// exact same lexical, non-waking WSL, symlink-ancestor, and canonical checks.
pub(crate) fn validated_target_path_under_root(
    target_id: &str,
    root_label: &str,
    root_dir: &str,
    relative_path: &str,
    recorded_target_path: &str,
) -> Result<PathBuf> {
    let rel = validate_relative_path(relative_path)?;
    if recorded_target_path.contains('\0') || root_dir.contains('\0') {
        bail!("deployment target path contains a NUL byte");
    }
    if root_dir.trim().is_empty() {
        bail!("deployment target {target_id} has an empty {root_label}");
    }

    let stripped = match target_registry::strip_lexical_prefix(recorded_target_path, root_dir) {
        Some(rel_part) => Some(rel_part),
        None => match_canonical_local_root_alias(recorded_target_path, root_dir, &rel),
    }
    .with_context(|| {
        format!(
            "deployment target_path {:?} escapes target {} {:?}",
            recorded_target_path, root_label, root_dir
        )
    })?;

    let case_insensitive_rel = target_registry::path_uses_case_insensitive_segments(root_dir);
    let rel_matches = if case_insensitive_rel {
        stripped.eq_ignore_ascii_case(&rel)
    } else {
        stripped == rel
    };
    if !rel_matches {
        bail!(
            "deployment target_path {:?} does not match relative_path {:?} under {:?}",
            recorded_target_path,
            rel,
            root_dir
        );
    }

    // Lexical non-waking WSL pre-check BEFORE any filesystem syscall.
    hermes_profiles::ensure_wsl_path_running(root_dir)?;
    hermes_profiles::ensure_wsl_path_running(recorded_target_path)?;

    let root = PathBuf::from(root_dir);
    #[cfg(test)]
    record_fs_probe(&root);

    ensure_no_symlink_ancestors(&root, &rel)?;

    let resolved = join_rel_segments(&root, &rel);
    let root_kind = sync_engine::entry_kind(&root)
        .with_context(|| format!("failed to inspect {}", root.display()))?;
    if root_kind == sync_engine::EntryKind::Absent {
        return Ok(resolved);
    }

    let root_canon = root.canonicalize().with_context(|| {
        format!(
            "failed to canonicalize target {root_label} {}",
            root.display()
        )
    })?;

    let leaf_kind = sync_engine::entry_kind(&resolved)
        .with_context(|| format!("failed to inspect {}", resolved.display()))?;
    match leaf_kind {
        sync_engine::EntryKind::Other => {
            let meta = std::fs::symlink_metadata(&resolved)
                .with_context(|| format!("failed to inspect {}", resolved.display()))?;
            if meta.file_type().is_dir() {
                let target_canon = resolved.canonicalize().with_context(|| {
                    format!(
                        "failed to canonicalize deployment target path {}",
                        resolved.display()
                    )
                })?;
                if !target_canon.starts_with(&root_canon) || target_canon == root_canon {
                    bail!(
                        "deployment target path {} resolves outside target {} {}",
                        resolved.display(),
                        root_label,
                        root.display()
                    );
                }
            }
        }
        sync_engine::EntryKind::Absent => {
            // Confirm deepest existing ancestor between `root` and `resolved`
            // canonicalizes inside `root_canon` (`CODEX-W2-18`).
            let mut cursor = root.clone();
            let parts: Vec<&str> = rel.split('/').collect();
            let mut deepest = None;
            for seg in &parts[..parts.len().saturating_sub(1)] {
                cursor.push(seg);
                if sync_engine::entry_kind(&cursor)? == sync_engine::EntryKind::Absent {
                    break;
                }
                deepest = Some(cursor.clone());
            }
            if let Some(ancestor) = deepest {
                let anc_canon = ancestor.canonicalize().with_context(|| {
                    format!(
                        "failed to canonicalize parent directory {}",
                        ancestor.display()
                    )
                })?;
                if !anc_canon.starts_with(&root_canon) || anc_canon == root_canon {
                    bail!(
                        "parent directory {} resolves outside target {} {}",
                        ancestor.display(),
                        root_label,
                        root.display()
                    );
                }
            }
        }
        sync_engine::EntryKind::Symlink | sync_engine::EntryKind::Junction => {
            // Leaf itself may legitimately be a managed symlink/junction; its
            // parent containment was already proved by `ensure_no_symlink_ancestors`.
        }
    }

    Ok(resolved)
}

pub(crate) fn join_rel_segments(root: &Path, rel: &str) -> PathBuf {
    let mut path = root.to_path_buf();
    for seg in rel.split('/') {
        if !seg.is_empty() {
            path.push(seg);
        }
    }
    path
}

/// Verify that `root` and every existing intermediate parent directory between
/// `root` and `rel`'s leaf is a real directory — never a symlink, Windows
/// junction, or non-directory (`CODEX-W2-18`).
pub(crate) fn ensure_no_symlink_ancestors(root: &Path, rel: &str) -> Result<()> {
    match sync_engine::entry_kind(root) {
        Ok(sync_engine::EntryKind::Symlink | sync_engine::EntryKind::Junction) => {
            bail!(
                "refusing to access {rel}: target root {} is a symlink or junction",
                root.display()
            );
        }
        Ok(sync_engine::EntryKind::Absent) => return Ok(()),
        Ok(sync_engine::EntryKind::Other) => {
            let meta = std::fs::symlink_metadata(root)
                .with_context(|| format!("failed to inspect {}", root.display()))?;
            if !meta.file_type().is_dir() {
                bail!(
                    "refusing to access {rel}: target root {} is not a directory",
                    root.display()
                );
            }
        }
        Err(err) => {
            return Err(err).with_context(|| format!("failed to inspect {}", root.display()));
        }
    }

    let mut cursor = root.to_path_buf();
    let parts: Vec<&str> = rel.split('/').collect();
    for seg in &parts[..parts.len().saturating_sub(1)] {
        cursor.push(seg);
        match sync_engine::entry_kind(&cursor) {
            Ok(sync_engine::EntryKind::Symlink | sync_engine::EntryKind::Junction) => {
                bail!(
                    "refusing to access {rel}: parent directory {} is a symlink or junction",
                    cursor.display()
                );
            }
            Ok(sync_engine::EntryKind::Absent) => break,
            Ok(sync_engine::EntryKind::Other) => {
                let meta = std::fs::symlink_metadata(&cursor)
                    .with_context(|| format!("failed to inspect {}", cursor.display()))?;
                if !meta.file_type().is_dir() {
                    bail!(
                        "refusing to access {rel}: parent {} is not a directory",
                        cursor.display()
                    );
                }
            }
            Err(err) => {
                return Err(err).with_context(|| format!("failed to inspect {}", cursor.display()));
            }
        }
    }
    Ok(())
}

/// True for WSL UNC roots (`\\wsl.localhost\...`, `\\wsl$\...`, `//wsl.localhost/...`,
/// `//wsl$/...`, or their `\\?\UNC\` verbatim forms).
pub(crate) fn is_wsl_unc_path(raw: &str) -> bool {
    target_registry::is_wsl_unc_path(raw)
}

/// Returns `Some(reason)` when `target` must never have copy deployments
/// converted into directory symlinks pointing at the central library.
///
/// Purely lexical / DB-only: makes ZERO filesystem syscalls against `target.skills_dir`.
pub(crate) fn unsupported_symlink_target_reason(
    store: &SkillStore,
    target: &DeploymentTargetRecord,
) -> Option<String> {
    if is_wsl_unc_path(&target.skills_dir) {
        return Some(
            "WSL UNC targets cannot use Windows directory symlinks into the central library"
                .to_string(),
        );
    }

    if target.kind == TargetKind::ProjectDir {
        if target.agent_key == sync_engine::ANTIGRAVITY {
            return Some(
                "Antigravity project directories do not load symlinks pointing outside the workspace (#653)"
                    .to_string(),
            );
        }
        let rel_dir = target
            .instance_key
            .as_deref()
            .map(target_registry::normalize_relative_path)
            .unwrap_or_default();
        if !rel_dir.is_empty() {
            let adapters = tool_adapters::all_tool_adapters(store);
            let disabled = tool_service::get_disabled_tools(store);
            let antigravity_reads_dir = adapters.iter().any(|adapter| {
                adapter.key == sync_engine::ANTIGRAVITY
                    && adapter.is_installed()
                    && !disabled.contains(&adapter.key)
                    && adapter.reads_project_relative_dir(&rel_dir)
            });
            if antigravity_reads_dir {
                return Some(
                    "this project skills directory is read by Antigravity, which cannot load symlinks pointing outside the workspace (#653)"
                        .to_string(),
                );
            }
        }
    }

    None
}

// ── manifests, single immutable observation & diffing ──

/// Canonical comparison manifest of a skill tree (CRLF-folded content hashes,
/// `.gitignore` manifest, and Unix executable bits).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DirManifest {
    pub content: Vec<BaselineFile>,
    pub ignores: Vec<BaselineFile>,
    /// Content file executable bits (`100755` vs `100644`). Compared on Unix only.
    pub executables: BTreeMap<String, bool>,
}

/// Disposable runtime/OS filenames excluded from skill content scope (matches
/// `content_hash::IGNORED` + `*.pyc`).
fn is_content_excluded_name(name: &str) -> bool {
    matches!(
        name,
        ".git" | ".DS_Store" | "Thumbs.db" | "__pycache__"
    ) || name.ends_with(".pyc")
}

/// Single immutable observation of a skill directory (`CODEX-W2-2`, `CODEX-W2-6`,
/// `CODEX-W2-18`, `CODEX-W2-16`, `CODEX-W2-27`).
///
/// Captures the raw filesystem inventory, protected entries, local-only ignored
/// files, canonical managed manifest (excluding local-only files while keeping
/// `.gitignore` files and Unix exec bits), and exact file bytes in ONE pass.
#[derive(Debug, Clone)]
pub(crate) struct ObservedSkillDir {
    pub(crate) inventory: FullInventory,
    pub(crate) protected_entries: Vec<String>,
    pub(crate) local_only_files: Vec<String>,
    pub(crate) managed_manifest: DirManifest,
    #[allow(dead_code)]
    pub(crate) full_manifest: DirManifest,
    pub(crate) raw_files: BTreeMap<String, Vec<u8>>,
    /// Observed Unix permission bits (`mode & 0o777`) for regular files so
    /// staging preserves restrictive permissions (`0600`, `0700`, etc., `R2-12`).
    pub(crate) file_modes: BTreeMap<String, u32>,
}

impl ObservedSkillDir {
    pub(crate) fn capture(
        dir: &Path,
        baseline_files: Option<&[BaselineFile]>,
    ) -> Result<Self> {
        let mut inv_entries = BTreeMap::new();
        let mut protected = Vec::new();
        let mut all_content = Vec::new();
        let mut ignores = Vec::new();
        let mut all_executables = BTreeMap::new();
        let mut raw_files = BTreeMap::new();
        let mut file_modes = BTreeMap::new();

        let mut iter = WalkDir::new(dir).min_depth(1).follow_links(false).into_iter();
        while let Some(entry_res) = iter.next() {
            let entry = entry_res.with_context(|| {
                format!(
                    "failed to inspect directory entry under {}",
                    dir.display()
                )
            })?;
            let path = entry.path();
            let rel = slash_path(path.strip_prefix(dir).unwrap_or(path));
            let file_name = entry.file_name().to_string_lossy();
            let is_git_entry = file_name.eq_ignore_ascii_case(".git");
            let inside_git = is_git_entry
                || rel
                    .split('/')
                    .any(|segment| segment.eq_ignore_ascii_case(".git"));

            if is_git_entry {
                protected.push(rel.clone());
            }

            let ft = entry.file_type();
            if ft.is_symlink() {
                if !inside_git {
                    protected.push(rel.clone());
                }
                let target = std::fs::read_link(path)
                    .with_context(|| format!("failed to read link {}", path.display()))?;
                inv_entries.insert(rel, InventoryEntry::Symlink { target });
                continue;
            }

            if ft.is_dir() {
                #[cfg(windows)]
                {
                    let is_junction = matches!(
                        sync_engine::entry_kind(path),
                        Ok(sync_engine::EntryKind::Junction | sync_engine::EntryKind::Symlink)
                    );
                    if is_junction {
                        if !inside_git {
                            protected.push(rel.clone());
                        }
                        let target = std::fs::read_link(path).unwrap_or_default();
                        inv_entries.insert(rel, InventoryEntry::Symlink { target });
                        // Never descend through a directory junction.
                        iter.skip_current_dir();
                        continue;
                    }
                }
                inv_entries.insert(
                    rel,
                    InventoryEntry::Dir {
                        unix_mode: file_unix_mode(path),
                    },
                );
                continue;
            }

            if !ft.is_file() {
                if !inside_git {
                    protected.push(rel.clone());
                }
                inv_entries.insert(rel, InventoryEntry::Other);
                continue;
            }

            // Regular file: read bytes once for both inventory and manifests.
            let bytes = std::fs::read(path)
                .with_context(|| format!("failed to read {}", path.display()))?;
            let unix_mode = file_unix_mode(path);
            let is_exec = unix_mode.is_some_and(|m| (m & 0o111) != 0);
            inv_entries.insert(
                rel.clone(),
                InventoryEntry::File {
                    raw_sha256: hex::encode(Sha256::digest(&bytes)),
                    unix_mode,
                },
            );

            if inside_git {
                continue;
            }

            let excluded_by_ancestor = rel
                .split('/')
                .any(is_content_excluded_name);
            if excluded_by_ancestor {
                continue;
            }

            if let Some(mode) = unix_mode {
                file_modes.insert(rel.clone(), mode);
            }
            if file_name == GITIGNORE {
                ignores.push(BaselineFile {
                    path: rel.clone(),
                    sha256: folded_sha256(&bytes),
                });
                raw_files.insert(rel, bytes);
            } else {
                validate_manifest_rel_path(&rel)?;
                all_content.push(BaselineFile {
                    path: rel.clone(),
                    sha256: folded_sha256(&bytes),
                });
                all_executables.insert(rel.clone(), is_exec);
                raw_files.insert(rel, bytes);
            }
        }

        protected.sort();
        protected.dedup();
        all_content.sort_by(|a, b| a.path.cmp(&b.path));
        ignores.sort_by(|a, b| a.path.cmp(&b.path));

        let local_only_files = exposure::local_only_files_for_observed(
            dir,
            &all_content,
            !ignores.is_empty(),
            baseline_files,
        )?;
        let local_only_set: HashSet<&str> =
            local_only_files.iter().map(String::as_str).collect();

        let managed_content: Vec<BaselineFile> = all_content
            .iter()
            .filter(|f| !local_only_set.contains(f.path.as_str()))
            .cloned()
            .collect();
        let managed_executables: BTreeMap<String, bool> = all_executables
            .iter()
            .filter(|(k, _)| !local_only_set.contains(k.as_str()))
            .map(|(k, &v)| (k.clone(), v))
            .collect();

        let managed_manifest = DirManifest {
            content: managed_content,
            ignores: ignores.clone(),
            executables: managed_executables,
        };
        let full_manifest = DirManifest {
            content: all_content,
            ignores,
            executables: all_executables,
        };

        Ok(Self {
            inventory: FullInventory {
                entries: inv_entries,
            },
            protected_entries: protected,
            local_only_files,
            managed_manifest,
            full_manifest,
            raw_files,
            file_modes,
        })
    }

    pub(crate) fn ensure_no_protected(&self, action: &str, dir: &Path) -> Result<()> {
        if !self.protected_entries.is_empty() {
            bail!(
                "{action} stopped: {} contains protected or unrepresented entries ({}) that replacement would destroy — move them out first",
                dir.display(),
                self.protected_entries.join(", ")
            );
        }
        Ok(())
    }

    pub(crate) fn has_local_only_files(&self) -> bool {
        !self.local_only_files.is_empty()
    }

    /// Build in-memory `ManagedTreeEntry` records (tracked content + `.gitignore`,
    /// excluding local-only ignored files) for direct snapshotting into `baselines.git`.
    pub(crate) fn managed_tree_entries(&self) -> Vec<ManagedTreeEntry> {
        let mut entries =
            Vec::with_capacity(self.managed_manifest.content.len() + self.managed_manifest.ignores.len());
        for file in &self.managed_manifest.content {
            if let Some(bytes) = self.raw_files.get(&file.path) {
                entries.push(ManagedTreeEntry {
                    path: file.path.clone(),
                    bytes: bytes.clone(),
                    executable: self
                        .managed_manifest
                        .executables
                        .get(&file.path)
                        .copied()
                        .unwrap_or(false),
                });
            }
        }
        for file in &self.managed_manifest.ignores {
            if let Some(bytes) = self.raw_files.get(&file.path) {
                entries.push(ManagedTreeEntry {
                    path: file.path.clone(),
                    bytes: bytes.clone(),
                    executable: false,
                });
            }
        }
        entries
    }

    /// Materialize ONLY the observed managed files (regular tracked content +
    /// `.gitignore`, NEVER local-only ignored files) into `dst`, preserving full
    /// Unix file modes (`0600`, `0700`, etc.) without re-reading the live source
    /// directory (`R2-12`).
    pub(crate) fn write_managed_to(&self, dst: &Path) -> Result<()> {
        std::fs::create_dir_all(dst)
            .with_context(|| format!("failed to create {}", dst.display()))?;
        for entry in self.managed_tree_entries() {
            let out = dst.join(&entry.path);
            if let Some(parent) = out.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let unix_mode = self.file_modes.get(&entry.path).copied();
            write_file_preserving_mode(&out, &entry.bytes, unix_mode, entry.executable)?;
        }
        Ok(())
    }
}

/// Capture the canonical managed manifest of `dir` (excluding local-only ignored
/// files while keeping `.gitignore` files and Unix exec bits). Exported `pub(crate)`
/// so Stage 1B (`commands::inbox`) reuses the exact same view as `target_sync`.
#[allow(dead_code)]
pub(crate) fn capture_managed_manifest(
    dir: &Path,
    baseline_files: Option<&[BaselineFile]>,
) -> Result<DirManifest> {
    Ok(ObservedSkillDir::capture(dir, baseline_files)?.managed_manifest)
}

pub(crate) fn manifest_from_tree_data(data: &DeploymentTreeData) -> DirManifest {
    let mut executables = BTreeMap::new();
    for file in &data.content_manifest {
        let is_exec = data
            .blobs
            .get(&file.path)
            .is_some_and(|blob| blob.executable);
        executables.insert(file.path.clone(), is_exec);
    }
    DirManifest {
        content: data.content_manifest.clone(),
        ignores: data.ignore_manifest.clone(),
        executables,
    }
}

pub(crate) fn manifests_equal(a: &DirManifest, b: &DirManifest) -> bool {
    a.content == b.content
        && a.ignores == b.ignores
        && (!cfg!(unix) || a.executables == b.executables)
}

/// Sorted list of all content, `.gitignore`, or (on Unix) executable-bit paths
/// that differ between `left` and `right`.
pub(crate) fn diff_manifests(left: &DirManifest, right: &DirManifest) -> Vec<String> {
    let mut paths: BTreeSet<String> = baseline::differing_paths(&left.content, &right.content)
        .into_iter()
        .chain(baseline::differing_paths(&left.ignores, &right.ignores))
        .collect();
    if cfg!(unix) {
        for path in left.executables.keys().chain(right.executables.keys()) {
            if left.executables.get(path) != right.executables.get(path) {
                paths.insert(path.clone());
            }
        }
    }
    paths.into_iter().collect()
}

// ── protected metadata & Hermes bundled/Hub guard ──

/// Inspect `dir` for unrepresented entries that a directory replacement would
/// destroy: `.git` (case-insensitive, root or nested), symlinks, Windows
/// junctions, or special files (FIFOs/sockets/devices). Fails closed on walk error.
#[allow(dead_code)]
pub(crate) fn inspect_protected_entries(dir: &Path) -> Result<Vec<String>> {
    let mut protected = Vec::new();
    let mut iter = WalkDir::new(dir).min_depth(1).follow_links(false).into_iter();
    while let Some(entry_res) = iter.next() {
        let entry = entry_res.with_context(|| {
            format!(
                "refusing to replace {}: failed to inspect directory entry",
                dir.display()
            )
        })?;
        let rel = slash_path(entry.path().strip_prefix(dir).unwrap_or(entry.path()));
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.eq_ignore_ascii_case(".git"))
        {
            protected.push(rel);
            iter.skip_current_dir();
            continue;
        }
        if rel
            .split('/')
            .any(|segment| segment.eq_ignore_ascii_case(".git"))
        {
            continue;
        }
        let ft = entry.file_type();
        if ft.is_symlink() || (!ft.is_file() && !ft.is_dir()) {
            protected.push(rel);
            continue;
        }
        #[cfg(windows)]
        if ft.is_dir() {
            let is_junction = matches!(
                sync_engine::entry_kind(entry.path()),
                Ok(sync_engine::EntryKind::Junction | sync_engine::EntryKind::Symlink)
            );
            if is_junction {
                protected.push(rel);
                iter.skip_current_dir();
            }
        }
    }
    protected.sort();
    protected.dedup();
    Ok(protected)
}

/// Owner Decision #2 guard: refuses converting any Hermes bundled skill (listed in
/// `<skills_dir>/.bundled_manifest`) or Hub-installed skill (listed in
/// `<skills_dir>/.hub/lock.json`) into a symlink.
///
/// Exported `pub(crate)` so Stage 1B (`commands::inbox`) shares the exact same
/// BOM-stripping, FIFO-safe, platform-case-aware protection check.
pub(crate) struct TargetProtectionGuard {
    case_insensitive: bool,
    bundled_names: HashSet<String>,
    hub_names: HashSet<String>,
    hub_rel_paths: HashSet<String>,
    hub_abs_keys: HashSet<String>,
}

impl TargetProtectionGuard {
    /// Load `.bundled_manifest` and `.hub/lock.json` under `skills_dir`.
    /// Missing files are normal (`empty`), but an unreadable, non-regular
    /// (symlink/FIFO), oversized, or malformed file fails closed so a Hub/bundled
    /// skill is never silently symlinked (`AGY-W2-3`, `CODEX-W2-9`).
    pub(crate) fn load(skills_dir: &Path) -> Result<Self> {
        let case_insensitive =
            target_registry::dir_uses_case_insensitive_fs(&skills_dir.to_string_lossy());
        let mut guard = Self {
            case_insensitive,
            bundled_names: HashSet::new(),
            hub_names: HashSet::new(),
            hub_rel_paths: HashSet::new(),
            hub_abs_keys: HashSet::new(),
        };

        let manifest_path = skills_dir.join(".bundled_manifest");
        if let Some(bytes) = hermes_profiles::read_target_metadata_file_non_waking(
            skills_dir,
            &[".bundled_manifest"],
            hermes_profiles::MAX_METADATA_FILE_BYTES,
        )
        .with_context(|| {
            format!(
                "refusing symlink conversion: failed to read {}",
                manifest_path.display()
            )
        })? {
            let content = String::from_utf8(bytes).with_context(|| {
                format!(
                    "refusing symlink conversion: {} is not valid UTF-8",
                    manifest_path.display()
                )
            })?;
            let parsed = BundledManifest::parse(&content);
            for name in parsed.entries.keys() {
                guard
                    .bundled_names
                    .insert(fold_for_platform(name, case_insensitive));
            }
        }

        let lock_path = skills_dir.join(".hub").join("lock.json");
        if let Some(bytes) = hermes_profiles::read_target_metadata_file_non_waking(
            skills_dir,
            &[".hub", "lock.json"],
            hermes_profiles::MAX_METADATA_FILE_BYTES,
        )
        .with_context(|| {
            format!(
                "refusing symlink conversion: failed to read {}",
                lock_path.display()
            )
        })? {
            let content = String::from_utf8(bytes).with_context(|| {
                format!(
                    "refusing symlink conversion: {} is not valid UTF-8",
                    lock_path.display()
                )
            })?;
            let trimmed_bom = content.trim_start_matches('\u{feff}');
            let value: serde_json::Value = serde_json::from_str(trimmed_bom).with_context(|| {
                format!(
                    "refusing symlink conversion: failed to parse {}",
                    lock_path.display()
                )
            })?;
            guard.collect_hub_entries(&value, skills_dir);
        }

        Ok(guard)
    }

    fn key(&self, raw: &str) -> String {
        fold_for_platform(raw, self.case_insensitive)
    }

    fn collect_hub_entries(&mut self, value: &serde_json::Value, skills_dir: &Path) {
        const META_KEYS: &[&str] = &[
            "version",
            "schema_version",
            "lockfile_version",
            "updated_at",
            "created_at",
            "format",
        ];
        const CONTAINER_KEYS: &[&str] = &["skills", "installed", "packages", "entries", "items"];

        let skills_dir_str = skills_dir.to_string_lossy();
        match value {
            serde_json::Value::Object(map) => {
                let mut found_container = false;
                for key in CONTAINER_KEYS {
                    if let Some(child) = map.get(*key) {
                        found_container = true;
                        self.collect_hub_collection(child, &skills_dir_str);
                    }
                }
                if !found_container {
                    for (key, entry) in map {
                        if META_KEYS.contains(&key.as_str()) {
                            continue;
                        }
                        self.record_hub_key(key);
                        self.collect_hub_item(entry, &skills_dir_str);
                    }
                }
            }
            serde_json::Value::Array(_) => {
                self.collect_hub_collection(value, &skills_dir_str);
            }
            _ => {}
        }
    }

    fn record_hub_key(&mut self, key: &str) {
        let trimmed = key.trim();
        if trimmed.is_empty() {
            return;
        }
        self.hub_names.insert(self.key(trimmed));
        if let Some(leaf) = trimmed.rsplit('/').next().filter(|s| !s.is_empty()) {
            self.hub_names.insert(self.key(leaf));
        }
    }

    fn collect_hub_collection(&mut self, value: &serde_json::Value, skills_dir_str: &str) {
        match value {
            serde_json::Value::Object(map) => {
                for (key, entry) in map {
                    self.record_hub_key(key);
                    self.collect_hub_item(entry, skills_dir_str);
                }
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    self.collect_hub_item(item, skills_dir_str);
                }
            }
            _ => {}
        }
    }

    fn collect_hub_item(&mut self, item: &serde_json::Value, skills_dir_str: &str) {
        match item {
            serde_json::Value::String(s) => {
                self.record_hub_path_or_name(s, skills_dir_str);
            }
            serde_json::Value::Object(map) => {
                for field in ["name", "skill", "skill_name", "slug", "id"] {
                    if let Some(name) = map.get(field).and_then(|v| v.as_str()) {
                        self.record_hub_key(name);
                    }
                }
                for field in ["install_path", "path", "relative_path", "target_path"] {
                    if let Some(raw_path) = map.get(field).and_then(|v| v.as_str()) {
                        self.record_hub_path_or_name(raw_path, skills_dir_str);
                    }
                }
            }
            _ => {}
        }
    }

    fn record_hub_path_or_name(&mut self, raw: &str, skills_dir_str: &str) {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return;
        }
        let abs_key = target_registry::normalize_platform_dir_key(trimmed);
        if !abs_key.is_empty() {
            self.hub_abs_keys.insert(abs_key);
        }
        if let Some(rel) = target_registry::strip_lexical_prefix(trimmed, skills_dir_str) {
            let norm = target_registry::normalize_relative_path(&rel);
            if !norm.is_empty() {
                self.hub_rel_paths.insert(self.key(&norm));
                if let Some(leaf) = norm.rsplit('/').next() {
                    self.hub_names.insert(self.key(leaf));
                }
            }
        } else if !trimmed.starts_with('/')
            && !trimmed.starts_with('\\')
            && !has_windows_drive_prefix(trimmed)
        {
            let norm = target_registry::normalize_relative_path(trimmed);
            if !norm.is_empty() {
                self.hub_rel_paths.insert(self.key(&norm));
                if let Some(leaf) = norm.rsplit('/').next() {
                    self.hub_names.insert(self.key(leaf));
                }
            }
        } else {
            let (_, leaf) = target_registry::lexical_parent_and_leaf(trimmed);
            if !leaf.is_empty() {
                self.hub_names.insert(self.key(&leaf));
            }
        }
    }

    /// Returns `Some(reason)` if the skill at `(relative_path, entry_dir)` is
    /// protected by `.bundled_manifest` or `.hub/lock.json`.
    pub(crate) fn protected_reason(
        &self,
        relative_path: &str,
        entry_dir: &Path,
        skill_name: Option<&str>,
    ) -> Option<&'static str> {
        let norm_rel = target_registry::normalize_relative_path(relative_path);
        let leaf = norm_rel.rsplit('/').next().unwrap_or(&norm_rel);
        let frontmatter_name = skill_metadata::parse_skill_md(entry_dir).name;

        let mut candidate_names = vec![self.key(leaf), self.key(&norm_rel)];
        if let Some(fm) = frontmatter_name.as_deref() {
            candidate_names.push(self.key(fm));
        }
        if let Some(sn) = skill_name {
            candidate_names.push(self.key(sn));
        }

        if candidate_names
            .iter()
            .any(|name| self.bundled_names.contains(name))
        {
            return Some("listed in .bundled_manifest (Hermes bundled skill)");
        }

        let entry_key =
            target_registry::normalize_platform_dir_key(&entry_dir.to_string_lossy());
        if self.hub_rel_paths.contains(&self.key(&norm_rel))
            || (!entry_key.is_empty() && self.hub_abs_keys.contains(&entry_key))
            || candidate_names
                .iter()
                .any(|name| self.hub_names.contains(name))
        {
            return Some("listed in .hub/lock.json (Hermes Hub-installed skill)");
        }

        None
    }
}

pub(crate) fn fold_for_platform(name: &str, case_insensitive: bool) -> String {
    let nfc: String = name.trim().nfc().collect();
    if case_insensitive {
        nfc.to_lowercase()
    } else {
        nfc
    }
}

pub(crate) fn fold_name(name: &str) -> String {
    fold_for_platform(name, true)
}

// ── staging, file copying, local-only preservation & permissions ──

/// Owns a private staging directory.
/// - `new_preview_temp()` creates an OS temp directory completely outside
///   `--skills-root` / `cache_dir()` so `--dry-run` adds zero files or folders
///   to the library (`R2-14`).
/// - `new_private_outside()` creates a `0700` dir under `cache_dir()/target-sync-staging/`
///   and removes the parent directory on drop when empty.
/// - `new_sibling(dest)` mutes `file_watcher` BEFORE creating the sibling staging dir beside `dest`.
pub(crate) struct StagedTargetSync {
    pub(crate) root: PathBuf,
    mute_on_drop: bool,
    remove_empty_parent: bool,
    _temp_dir: Option<tempfile::TempDir>,
}

impl StagedTargetSync {
    pub(crate) fn new_preview_temp() -> Result<Self> {
        let temp_dir =
            crate::core::skill_store::create_private_tempdir("skills-manager-preview-")
                .context("failed to create temporary preview staging directory")?;
        let root = temp_dir.path().to_path_buf();
        Ok(Self {
            root,
            mute_on_drop: false,
            remove_empty_parent: false,
            _temp_dir: Some(temp_dir),
        })
    }

    pub(crate) fn new_private_outside() -> Result<Self> {
        let parent = central_repo::cache_dir().join("target-sync-staging");
        std::fs::create_dir_all(&parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
        let root = parent.join(format!("stage-{}", uuid::Uuid::new_v4()));
        create_owner_only_dir(&root)
            .with_context(|| format!("failed to create staging folder {}", root.display()))?;
        Ok(Self {
            root,
            mute_on_drop: false,
            remove_empty_parent: true,
            _temp_dir: None,
        })
    }

    pub(crate) fn new_sibling(dest: &Path) -> Result<Self> {
        let root = skill_placement::staged_sibling(dest);
        if let Some(parent) = root.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create {}", parent.display()))?;
        }
        file_watcher::mute_self_writes(&root);
        create_owner_only_dir(&root)
            .with_context(|| format!("failed to create staging folder {}", root.display()))?;
        Ok(Self {
            root,
            mute_on_drop: true,
            remove_empty_parent: false,
            _temp_dir: None,
        })
    }

    pub(crate) fn contents(&self) -> PathBuf {
        self.root.join("skill")
    }
}

impl Drop for StagedTargetSync {
    fn drop(&mut self) {
        if self._temp_dir.is_some() {
            return;
        }
        if self.root.symlink_metadata().is_ok() {
            if self.mute_on_drop {
                file_watcher::mute_self_writes(&self.root);
            }
            if let Err(err) = std::fs::remove_dir_all(&self.root) {
                log::warn!("could not remove staging dir {}: {err}", self.root.display());
            }
        }
        if self.remove_empty_parent {
            if let Some(parent) = self.root.parent() {
                let _ = std::fs::remove_dir(parent);
            }
        }
    }
}

#[cfg(unix)]
fn create_owner_only_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new().mode(0o700).create(dir)
}

#[cfg(not(unix))]
fn create_owner_only_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir(dir)
}

pub(crate) fn copy_single_file(src: &Path, dst: &Path) -> Result<()> {
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::copy(src, dst)
        .with_context(|| format!("failed to copy {} to {}", src.display(), dst.display()))?;
    #[cfg(unix)]
    {
        let perms = std::fs::metadata(src)?.permissions();
        std::fs::set_permissions(dst, perms)?;
    }
    Ok(())
}

/// Carry over ignored local-only files from `existing_dest` into `staged` when
/// `staged` does not already contain a file at that path (case-folded).
/// Colliding paths stay at `staged`'s bytes so `ensure_replacement_keeps_local_only`
/// detects and refuses clobbering them.
pub(crate) fn carry_over_local_only_files(
    existing_dest: &Path,
    staged: &Path,
    local_only: &[String],
) -> Result<Vec<String>> {
    if local_only.is_empty() {
        return Ok(Vec::new());
    }

    let staged_folded: HashSet<String> = content_hash::list_content_files_strict(staged)?
        .into_iter()
        .map(|entry| fold_name(&entry.relative_path))
        .collect();

    let mut preserved = Vec::new();
    for rel in local_only {
        if staged_folded.contains(&fold_name(rel)) {
            continue;
        }
        let src = existing_dest.join(rel);
        if src.symlink_metadata().is_ok_and(|m| m.file_type().is_file()) {
            let dst = staged.join(rel);
            copy_single_file(&src, &dst)?;
            preserved.push(rel.clone());
        }
    }
    preserved.sort();
    Ok(preserved)
}

#[cfg(unix)]
pub(crate) fn preserve_shared_dir_modes(existing: &Path, staged: &Path) -> Result<()> {
    if let Ok(meta) = std::fs::symlink_metadata(existing) {
        if meta.file_type().is_dir() {
            std::fs::set_permissions(staged, meta.permissions())?;
        }
    }
    for entry in WalkDir::new(staged).min_depth(1).follow_links(false) {
        let entry = entry?;
        if !entry.file_type().is_dir() {
            continue;
        }
        let rel = entry.path().strip_prefix(staged).unwrap_or(entry.path());
        let src = existing.join(rel);
        if let Ok(meta) = std::fs::symlink_metadata(&src) {
            if meta.file_type().is_dir() {
                std::fs::set_permissions(entry.path(), meta.permissions())?;
            }
        }
    }
    Ok(())
}

#[cfg(not(unix))]
pub(crate) fn preserve_shared_dir_modes(_existing: &Path, _staged: &Path) -> Result<()> {
    Ok(())
}

/// Compute the intended Unix permission bits (`0o777` mask) for a staged file
/// from an optional observed `source_mode` and target `executable` flag (`R2-12`).
///
/// Preserves observed permissions verbatim whenever executable status is
/// unchanged (`0600`, `0700`, `0744`, `0750`, `0640`), and only toggles execute
/// bits when `executable` differs from `(source_mode & 0o111) != 0`.
pub(crate) fn compute_file_unix_mode(source_mode: Option<u32>, executable: bool) -> u32 {
    match source_mode {
        Some(mode) => {
            let perms = mode & 0o777;
            let was_exec = (perms & 0o111) != 0;
            if was_exec == executable {
                perms
            } else if executable {
                perms | ((perms & 0o444) >> 2) | 0o100
            } else {
                perms & !0o111
            }
        }
        None => {
            if executable {
                0o755
            } else {
                0o644
            }
        }
    }
}

/// Write `bytes` to `dest` preserving observed Unix permissions (`0600`, `0700`,
/// etc.) regardless of process `umask` (`R2-12`).
#[cfg(unix)]
pub(crate) fn write_file_preserving_mode(
    dest: &Path,
    bytes: &[u8],
    unix_mode: Option<u32>,
    executable: bool,
) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let target_mode = compute_file_unix_mode(unix_mode, executable);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(target_mode)
        .open(dest)
        .with_context(|| format!("failed to create {}", dest.display()))?;
    file.write_all(bytes)
        .with_context(|| format!("failed to write {}", dest.display()))?;
    drop(file);
    std::fs::set_permissions(dest, std::fs::Permissions::from_mode(target_mode))
        .with_context(|| format!("failed to set permissions on {}", dest.display()))?;
    Ok(())
}

#[cfg(not(unix))]
pub(crate) fn write_file_preserving_mode(
    dest: &Path,
    bytes: &[u8],
    _unix_mode: Option<u32>,
    _executable: bool,
) -> Result<()> {
    std::fs::write(dest, bytes).with_context(|| format!("failed to write {}", dest.display()))?;
    Ok(())
}

// ── concurrent-edit detection (CODEX-9) & deferred atomic swaps (CODEX-W2-14, CODEX-W2-20) ──

#[derive(Debug, Clone, PartialEq, Eq)]
enum InventoryEntry {
    File {
        raw_sha256: String,
        unix_mode: Option<u32>,
    },
    Dir {
        unix_mode: Option<u32>,
    },
    Symlink {
        target: PathBuf,
    },
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FullInventory {
    entries: BTreeMap<String, InventoryEntry>,
}

impl FullInventory {
    pub(crate) fn capture(root: &Path) -> Result<Self> {
        let mut entries = BTreeMap::new();
        let mut iter = WalkDir::new(root).min_depth(1).follow_links(false).into_iter();
        while let Some(entry_res) = iter.next() {
            let entry = entry_res.with_context(|| format!("failed to walk {}", root.display()))?;
            let path = entry.path();
            let rel = slash_path(path.strip_prefix(root).unwrap_or(path));
            let ft = entry.file_type();
            let item = if ft.is_symlink() {
                let target = std::fs::read_link(path)
                    .with_context(|| format!("failed to read link {}", path.display()))?;
                InventoryEntry::Symlink { target }
            } else if ft.is_dir() {
                #[cfg(windows)]
                {
                    let is_junction = matches!(
                        sync_engine::entry_kind(path),
                        Ok(sync_engine::EntryKind::Junction | sync_engine::EntryKind::Symlink)
                    );
                    if is_junction {
                        let target = std::fs::read_link(path).unwrap_or_default();
                        entries.insert(rel, InventoryEntry::Symlink { target });
                        iter.skip_current_dir();
                        continue;
                    }
                }
                InventoryEntry::Dir {
                    unix_mode: file_unix_mode(path),
                }
            } else if ft.is_file() {
                let bytes = std::fs::read(path)
                    .with_context(|| format!("failed to read {}", path.display()))?;
                InventoryEntry::File {
                    raw_sha256: hex::encode(Sha256::digest(&bytes)),
                    unix_mode: file_unix_mode(path),
                }
            } else {
                InventoryEntry::Other
            };
            entries.insert(rel, item);
        }
        Ok(Self { entries })
    }

    /// Deterministically hash every observed entry (paths, kinds, content
    /// digests, link targets, and Unix permission bits) into `hasher` so merge
    /// witnesses detect any on-disk drift between preview and apply (`CODEX-W3-6`).
    pub(crate) fn update_hash(&self, hasher: &mut Sha256) {
        hasher.update((self.entries.len() as u64).to_le_bytes());
        for (rel, entry) in &self.entries {
            hasher.update((rel.len() as u64).to_le_bytes());
            hasher.update(rel.as_bytes());
            match entry {
                InventoryEntry::File {
                    raw_sha256,
                    unix_mode,
                } => {
                    hasher.update([1u8]);
                    hasher.update((raw_sha256.len() as u64).to_le_bytes());
                    hasher.update(raw_sha256.as_bytes());
                    hasher.update(unix_mode.unwrap_or(0).to_le_bytes());
                    hasher.update([u8::from(unix_mode.is_some())]);
                }
                InventoryEntry::Dir { unix_mode } => {
                    hasher.update([2u8]);
                    hasher.update(unix_mode.unwrap_or(0).to_le_bytes());
                    hasher.update([u8::from(unix_mode.is_some())]);
                }
                InventoryEntry::Symlink { target } => {
                    hasher.update([3u8]);
                    let target_bytes = target.to_string_lossy();
                    hasher.update((target_bytes.len() as u64).to_le_bytes());
                    hasher.update(target_bytes.as_bytes());
                }
                InventoryEntry::Other => {
                    hasher.update([4u8]);
                }
            }
        }
    }
}

#[cfg(unix)]
fn file_unix_mode(path: &Path) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::symlink_metadata(path)
        .ok()
        .map(|m| m.permissions().mode() & 0o777)
}

#[cfg(not(unix))]
fn file_unix_mode(_path: &Path) -> Option<u32> {
    None
}

pub(crate) fn backup_sibling(dest: &Path) -> PathBuf {
    let name = dest
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "skill".to_string());
    dest.with_file_name(format!(".{name}.backup-{}", uuid::Uuid::new_v4()))
}

/// Move `source` into a durable non-clobbering recovery directory under
/// `cache_dir()/<subdir>/` so a partial rollback never discards user edits or
/// backups (`CODEX-W2-14`, `R2-01`, `R2-02`). Falls back to keeping `source`
/// in place if moving fails.
pub(crate) fn park_recovery_dir(
    name_hint: &str,
    source: &Path,
    subdir: &str,
    label: &str,
) -> PathBuf {
    let ts = chrono::Utc::now().timestamp_millis();
    let nonce = uuid::Uuid::new_v4();
    let recovery_root = central_repo::cache_dir().join(subdir);
    if std::fs::create_dir_all(&recovery_root).is_ok() {
        let candidate = recovery_root.join(format!("{name_hint}-{label}-{ts}-{nonce}"));
        if sync_engine::rename_with_retry(source, &candidate).is_ok() {
            return candidate;
        }
        if copy_dir_recursive_for_recovery(source, &candidate).is_ok() {
            let _ = std::fs::remove_dir_all(source);
            return candidate;
        }
    }
    source.to_path_buf()
}

fn park_recovery_backup(dest: &Path, backup: &Path) -> PathBuf {
    let name = dest
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "skill".to_string());
    park_recovery_dir(&name, backup, "merge-recovery", "pre-merge")
}

fn park_recovery_modified(dest: &Path, aside: &Path) -> PathBuf {
    let name = dest
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "skill".to_string());
    park_recovery_dir(&name, aside, "merge-recovery", "post-publish-edits")
}

fn copy_dir_recursive_for_recovery(src: &Path, dst: &Path) -> Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in WalkDir::new(src).min_depth(1).follow_links(false) {
        let entry = entry?;
        let rel = entry.path().strip_prefix(src).unwrap_or(entry.path());
        let out = dst.join(rel);
        let ft = entry.file_type();
        if ft.is_dir() {
            std::fs::create_dir_all(&out)?;
        } else if ft.is_file() {
            copy_single_file(entry.path(), &out)?;
        }
    }
    Ok(())
}

/// Safe rollback helper for a directory that has already been published
/// (`CODEX-W2-14`, `R2-02`):
/// 1. Fast pre-check: if `dest` was already modified externally, preserve `dest`
///    in place and park `backup` in `cache_dir()/merge-recovery/`.
/// 2. Otherwise, move `dest` to a sibling aside path FIRST, restore `backup -> dest`,
///    and THEN verify `FullInventory::capture(&aside) == *published_inv` BEFORE
///    deleting `aside`. Any edit landing between pre-check and move-aside is
///    parked durably in `cache_dir()/merge-recovery/` and reported in the error!
fn rollback_published_dir(
    dest: &Path,
    backup: Option<&Path>,
    published_inv: &FullInventory,
    action: &str,
) -> std::result::Result<(), String> {
    let live_matches = FullInventory::capture(dest)
        .map(|live| live == *published_inv)
        .unwrap_or(false);
    if !live_matches {
        return match backup {
            Some(backup_path) => {
                let preserved = park_recovery_backup(dest, backup_path);
                Err(format!(
                    "{action} partial rollback: {} was modified externally after phase 1; \
                     your live edits were preserved in place and the pre-operation backup was \
                     preserved at {}",
                    dest.display(),
                    preserved.display()
                ))
            }
            None => Err(format!(
                "{action} partial rollback: newly placed directory {} was modified externally; \
                 your live edits were preserved in place",
                dest.display()
            )),
        };
    }

    #[cfg(test)]
    invoke_before_rollback_set_aside_hook(dest);

    let rollback_aside = backup_sibling(dest);
    file_watcher::mute_self_writes(&rollback_aside);
    file_watcher::mute_self_writes(dest);

    match backup {
        Some(backup_path) => {
            if let Err(err) = sync_engine::rename_with_retry(dest, &rollback_aside) {
                let preserved = park_recovery_backup(dest, backup_path);
                return Err(format!(
                    "{action} rollback failed while moving {} aside ({err}); \
                     pre-operation backup preserved at {}",
                    dest.display(),
                    preserved.display()
                ));
            }
            if let Err(err) = sync_engine::rename_with_retry(backup_path, dest) {
                let _ = sync_engine::rename_with_retry(&rollback_aside, dest);
                let preserved = park_recovery_backup(dest, backup_path);
                return Err(format!(
                    "{action} rollback failed while restoring {} ({err}); \
                     pre-operation backup preserved at {}",
                    dest.display(),
                    preserved.display()
                ));
            }

            // Race-free check on the set-aside directory BEFORE deleting it (`R2-02`).
            let aside_unchanged = FullInventory::capture(&rollback_aside)
                .map(|aside_inv| aside_inv == *published_inv)
                .unwrap_or(false);
            if !aside_unchanged {
                let preserved = park_recovery_modified(dest, &rollback_aside);
                return Err(format!(
                    "{action} partial rollback: {} was restored to its pre-operation state, \
                     but edits written after publication were detected and preserved at {}",
                    dest.display(),
                    preserved.display()
                ));
            }

            if let Err(err) = std::fs::remove_dir_all(&rollback_aside) {
                log::warn!(
                    "{action}: restored {}, but scratch {} could not be removed: {err}",
                    dest.display(),
                    rollback_aside.display()
                );
            }
            Ok(())
        }
        None => {
            if let Err(err) = sync_engine::rename_with_retry(dest, &rollback_aside) {
                return Err(format!(
                    "{action} rollback failed while moving newly placed {} aside ({err})",
                    dest.display()
                ));
            }
            let aside_unchanged = FullInventory::capture(&rollback_aside)
                .map(|aside_inv| aside_inv == *published_inv)
                .unwrap_or(false);
            if !aside_unchanged {
                let preserved = park_recovery_modified(dest, &rollback_aside);
                return Err(format!(
                    "{action} partial rollback: newly placed {} received edits before rollback; \
                     edits preserved at {}",
                    dest.display(),
                    preserved.display()
                ));
            }
            std::fs::remove_dir_all(&rollback_aside).map_err(|err| {
                format!(
                    "{action} rollback failed while removing set-aside {}: {err}",
                    rollback_aside.display()
                )
            })
        }
    }
}

/// RAII handle for a committed single-directory swap (or new placement).
///
/// Retains `backup` until `finalize()` is called AFTER SQLite commits
/// (`CODEX-W2-20`). Dropping without `finalize()` rolls disk back safely.
pub(crate) struct CommittedDirSwap {
    dest: PathBuf,
    backup: Option<PathBuf>,
    published_inv: FullInventory,
    action: String,
    finalized: bool,
}

impl CommittedDirSwap {
    pub(crate) fn finalize(mut self) {
        self.finalized = true;
        if let Some(backup) = self.backup.take() {
            if let Err(err) = std::fs::remove_dir_all(&backup) {
                log::warn!(
                    "{} succeeded for {}, but backup {} could not be removed: {err}",
                    self.action,
                    self.dest.display(),
                    backup.display()
                );
            }
        }
    }

    pub(crate) fn rollback(mut self) -> Result<()> {
        self.finalized = true;
        let res = rollback_published_dir(
            &self.dest,
            self.backup.as_deref(),
            &self.published_inv,
            &self.action,
        );
        self.backup = None;
        res.map_err(anyhow::Error::msg)
    }
}

impl Drop for CommittedDirSwap {
    fn drop(&mut self) {
        if !self.finalized {
            self.finalized = true;
            if let Err(msg) = rollback_published_dir(
                &self.dest,
                self.backup.as_deref(),
                &self.published_inv,
                &self.action,
            ) {
                log::error!("{msg}");
            }
        }
    }
}

/// Place `staged` at a previously absent `dest`, returning a deferred commit
/// guard that removes `dest` if SQLite commit subsequently fails (`CODEX-W2-20`).
pub(crate) fn place_new_dir_checked_deferred(
    staged: &Path,
    dest: &Path,
    action: &str,
) -> Result<CommittedDirSwap> {
    let published_inv = FullInventory::capture(staged)?;
    file_watcher::mute_self_writes(dest);
    sync_engine::rename_noreplace(staged, dest).with_context(|| {
        format!(
            "{action} stopped: could not place new directory at {}",
            dest.display()
        )
    })?;
    Ok(CommittedDirSwap {
        dest: dest.to_path_buf(),
        backup: None,
        published_inv,
        action: action.to_string(),
        finalized: false,
    })
}

/// Atomic directory replacement with concurrent-write verification (`CODEX-9`)
/// and retained backup until `finalize()` (`CODEX-W2-20`).
pub(crate) fn swap_dir_checked_deferred(
    staged: &Path,
    dest: &Path,
    pre_inventory: &FullInventory,
    action: &str,
) -> Result<CommittedDirSwap> {
    let published_inv = FullInventory::capture(staged)?;
    let backup = backup_sibling(dest);
    file_watcher::mute_self_writes(&backup);
    file_watcher::mute_self_writes(dest);

    sync_engine::rename_with_retry(dest, &backup)
        .with_context(|| format!("{action}: failed to move {} to backup", dest.display()))?;

    let backup_matches = FullInventory::capture(&backup)
        .map(|actual| actual == *pre_inventory)
        .unwrap_or(false);
    if !backup_matches {
        if let Err(rollback_err) = sync_engine::rename_with_retry(&backup, dest) {
            let preserved = park_recovery_backup(dest, &backup);
            bail!(
                "{action} stopped: {} changed externally while staging, and restoring it failed ({rollback_err}); backup preserved at {}",
                dest.display(),
                preserved.display()
            );
        }
        bail!(
            "{action} stopped: {} changed externally while staging; retry after external edits finish",
            dest.display()
        );
    }

    if let Err(err) = sync_engine::rename_with_retry(staged, dest) {
        if backup.symlink_metadata().is_ok() {
            if let Err(rb_err) = sync_engine::rename_with_retry(&backup, dest) {
                let preserved = park_recovery_backup(dest, &backup);
                return Err(err).with_context(|| {
                    format!(
                        "{action}: failed to place {} AND rollback failed ({rb_err}); backup preserved at {}",
                        dest.display(),
                        preserved.display()
                    )
                });
            }
        }
        return Err(err).with_context(|| format!("{action}: failed to place {}", dest.display()));
    }

    Ok(CommittedDirSwap {
        dest: dest.to_path_buf(),
        backup: Some(backup),
        published_inv,
        action: action.to_string(),
        finalized: false,
    })
}

/// RAII handle for a committed two-phase merge swap (`central` + `target`).
/// Retains both backups until `finalize()` is called after SQLite commits
/// (`CODEX-W2-14`, `CODEX-W2-20`).
pub(crate) struct CommittedTwoPhaseSwap {
    central_dest: PathBuf,
    central_backup: Option<PathBuf>,
    published_central_inv: FullInventory,
    target_dest: PathBuf,
    target_backup: Option<PathBuf>,
    published_target_inv: FullInventory,
    action: String,
    finalized: bool,
}

impl CommittedTwoPhaseSwap {
    pub(crate) fn finalize(mut self) {
        self.finalized = true;
        if let Some(backup) = self.central_backup.take() {
            if let Err(err) = std::fs::remove_dir_all(&backup) {
                log::warn!(
                    "{}: could not remove central backup {}: {err}",
                    self.action,
                    backup.display()
                );
            }
        }
        if let Some(backup) = self.target_backup.take() {
            if let Err(err) = std::fs::remove_dir_all(&backup) {
                log::warn!(
                    "{}: could not remove target backup {}: {err}",
                    self.action,
                    backup.display()
                );
            }
        }
    }

    pub(crate) fn rollback(mut self) -> Result<()> {
        self.finalized = true;
        let mut errors = Vec::new();
        if let Err(msg) = rollback_published_dir(
            &self.target_dest,
            self.target_backup.as_deref(),
            &self.published_target_inv,
            &self.action,
        ) {
            errors.push(msg);
        }
        if let Err(msg) = rollback_published_dir(
            &self.central_dest,
            self.central_backup.as_deref(),
            &self.published_central_inv,
            &self.action,
        ) {
            errors.push(msg);
        }
        self.central_backup = None;
        self.target_backup = None;
        if errors.is_empty() {
            Ok(())
        } else {
            bail!("{}", errors.join("; "))
        }
    }
}

impl Drop for CommittedTwoPhaseSwap {
    fn drop(&mut self) {
        if !self.finalized {
            self.finalized = true;
            if let Err(msg) = rollback_published_dir(
                &self.target_dest,
                self.target_backup.as_deref(),
                &self.published_target_inv,
                &self.action,
            ) {
                log::error!("{msg}");
            }
            if let Err(msg) = rollback_published_dir(
                &self.central_dest,
                self.central_backup.as_deref(),
                &self.published_central_inv,
                &self.action,
            ) {
                log::error!("{msg}");
            }
        }
    }
}

/// Two-phase atomic swap for 3-way merge: commits BOTH `central` and `target`,
/// verifying post-publish central inventory before rolling back (`CODEX-W2-14`)
/// and retaining both backups until `finalize()` (`CODEX-W2-20`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn two_phase_swap_dirs_deferred(
    central_staged: &Path,
    central_dest: &Path,
    pre_central: &FullInventory,
    target_staged: &Path,
    target_dest: &Path,
    pre_target: &FullInventory,
    action: &str,
) -> Result<CommittedTwoPhaseSwap> {
    let published_central_inv = FullInventory::capture(central_staged)?;
    let published_target_inv = FullInventory::capture(target_staged)?;

    // Fast pre-check both sides before moving either.
    if FullInventory::capture(central_dest)? != *pre_central {
        bail!(
            "{action} stopped: library directory {} changed externally while staging; retry after external edits finish",
            central_dest.display()
        );
    }
    if FullInventory::capture(target_dest)? != *pre_target {
        bail!(
            "{action} stopped: target directory {} changed externally while staging; retry after external edits finish",
            target_dest.display()
        );
    }

    let central_backup = backup_sibling(central_dest);
    let target_backup = backup_sibling(target_dest);
    file_watcher::mute_self_writes(&central_backup);
    file_watcher::mute_self_writes(central_dest);
    file_watcher::mute_self_writes(&target_backup);
    file_watcher::mute_self_writes(target_dest);

    // Phase 1: swap central, retaining central_backup.
    sync_engine::rename_with_retry(central_dest, &central_backup)
        .with_context(|| format!("{action}: failed to move {} to backup", central_dest.display()))?;

    let central_unchanged = FullInventory::capture(&central_backup)
        .map(|actual| actual == *pre_central)
        .unwrap_or(false);
    if !central_unchanged {
        if let Err(rb_err) = sync_engine::rename_with_retry(&central_backup, central_dest) {
            let preserved = park_recovery_backup(central_dest, &central_backup);
            bail!(
                "{action} stopped: library directory {} changed externally while staging, and restore failed ({rb_err}); backup preserved at {}",
                central_dest.display(),
                preserved.display()
            );
        }
        bail!(
            "{action} stopped: library directory {} changed externally while staging; retry after external edits finish",
            central_dest.display()
        );
    }

    if let Err(err) = sync_engine::rename_with_retry(central_staged, central_dest) {
        if let Err(rb_err) = sync_engine::rename_with_retry(&central_backup, central_dest) {
            let preserved = park_recovery_backup(central_dest, &central_backup);
            return Err(err).with_context(|| {
                format!(
                    "{action}: failed to place {} AND restore failed ({rb_err}); backup preserved at {}",
                    central_dest.display(),
                    preserved.display()
                )
            });
        }
        return Err(err)
            .with_context(|| format!("{action}: failed to place {}", central_dest.display()));
    }

    #[cfg(test)]
    invoke_after_central_publish_hook(central_dest, target_dest);

    // Phase 2: swap target. Any failure runs safe inventory-checked rollback of central.
    if let Err(err) = sync_engine::rename_with_retry(target_dest, &target_backup) {
        return match rollback_published_dir(
            central_dest,
            Some(&central_backup),
            &published_central_inv,
            action,
        ) {
            Ok(()) => Err(err).with_context(|| {
                format!(
                    "{action}: failed to move {} to backup (library rolled back)",
                    target_dest.display()
                )
            }),
            Err(partial_msg) => Err(err).with_context(|| {
                format!(
                    "{action}: failed to move {} to backup; {partial_msg}",
                    target_dest.display()
                )
            }),
        };
    }

    let target_unchanged = FullInventory::capture(&target_backup)
        .map(|actual| actual == *pre_target)
        .unwrap_or(false);
    if !target_unchanged {
        let target_restore = sync_engine::rename_with_retry(&target_backup, target_dest);
        let central_rb = rollback_published_dir(
            central_dest,
            Some(&central_backup),
            &published_central_inv,
            action,
        );
        match (target_restore, central_rb) {
            (Ok(()), Ok(())) => bail!(
                "{action} stopped: target directory {} changed externally while staging; both library and target were left untouched",
                target_dest.display()
            ),
            (Ok(()), Err(partial_msg)) => bail!(
                "{action} stopped: target directory {} changed externally while staging; {partial_msg}",
                target_dest.display()
            ),
            (Err(t_err), Ok(())) => {
                let preserved = park_recovery_backup(target_dest, &target_backup);
                bail!(
                    "{action} stopped: target directory {} changed externally while staging, and target restore failed ({t_err}); target backup preserved at {}",
                    target_dest.display(),
                    preserved.display()
                );
            }
            (Err(t_err), Err(partial_msg)) => {
                let preserved = park_recovery_backup(target_dest, &target_backup);
                bail!(
                    "{action} stopped: target directory {} changed externally while staging (target restore failed: {t_err}, target backup at {}); {partial_msg}",
                    target_dest.display(),
                    preserved.display()
                );
            }
        }
    }

    #[cfg(test)]
    invoke_before_target_place_hook(target_staged, target_dest, &target_backup);

    if let Err(err) = sync_engine::rename_with_retry(target_staged, target_dest) {
        let target_restore = sync_engine::rename_with_retry(&target_backup, target_dest);
        let central_rb = rollback_published_dir(
            central_dest,
            Some(&central_backup),
            &published_central_inv,
            action,
        );
        return match (target_restore, central_rb) {
            (Ok(()), Ok(())) => Err(err).with_context(|| {
                format!(
                    "{action}: failed to place {} (library and target rolled back)",
                    target_dest.display()
                )
            }),
            (Ok(()), Err(partial_msg)) => Err(err).with_context(|| {
                format!(
                    "{action}: failed to place {} (target restored); {partial_msg}",
                    target_dest.display()
                )
            }),
            (Err(t_err), Ok(())) => {
                let preserved = park_recovery_backup(target_dest, &target_backup);
                Err(err).with_context(|| {
                    format!(
                        "{action}: failed to place {} (library rolled back, but target restore failed: {t_err}; target backup preserved at {})",
                        target_dest.display(),
                        preserved.display()
                    )
                })
            }
            (Err(t_err), Err(partial_msg)) => {
                let preserved = park_recovery_backup(target_dest, &target_backup);
                Err(err).with_context(|| {
                    format!(
                        "{action}: failed to place {} (target restore failed: {t_err}, target backup preserved at {}); {partial_msg}",
                        target_dest.display(),
                        preserved.display()
                    )
                })
            }
        };
    }

    Ok(CommittedTwoPhaseSwap {
        central_dest: central_dest.to_path_buf(),
        central_backup: Some(central_backup),
        published_central_inv,
        target_dest: target_dest.to_path_buf(),
        target_backup: Some(target_backup),
        published_target_inv,
        action: action.to_string(),
        finalized: false,
    })
}

/// RAII handle for a committed directory-to-symlink replacement (`AGY-W2-1`,
/// `CODEX-W2-1`, `CODEX-W2-17`, `CODEX-W2-20`).
///
/// Retains the set-aside real directory backup until `finalize()` is called
/// after SQLite commits. Exported `pub(crate)` for Stage 1B's `commands::inbox`.
pub(crate) struct CommittedSymlinkSwap {
    dest: PathBuf,
    backup: Option<PathBuf>,
    link_mode: &'static str,
    published_link_kind: sync_engine::EntryKind,
    published_link_target: Option<PathBuf>,
    finalized: bool,
}

impl CommittedSymlinkSwap {
    pub(crate) fn link_mode(&self) -> &'static str {
        self.link_mode
    }

    pub(crate) fn finalize(mut self) {
        self.finalized = true;
        if let Some(backup) = self.backup.take() {
            if let Err(err) = std::fs::remove_dir_all(&backup) {
                log::warn!(
                    "Converted {} to symlink, but previous copy at {} could not be removed: {err}",
                    self.dest.display(),
                    backup.display()
                );
            }
        }
    }

    pub(crate) fn rollback(mut self) -> Result<()> {
        self.finalized = true;
        self.rollback_inner()
    }

    fn rollback_inner(&mut self) -> Result<()> {
        let Some(backup) = self.backup.take() else {
            return Ok(());
        };
        file_watcher::mute_self_writes(&self.dest);
        file_watcher::mute_self_writes(&backup);
        let kind = sync_engine::entry_kind(&self.dest)
            .with_context(|| format!("failed to inspect {} during symlink rollback", self.dest.display()))?;
        match kind {
            sync_engine::EntryKind::Symlink | sync_engine::EntryKind::Junction => {
                let current_target = std::fs::read_link(&self.dest).ok();
                let matches_published = kind == self.published_link_kind
                    && self
                        .published_link_target
                        .as_ref()
                        .is_some_and(|expected| current_target.as_ref() == Some(expected));
                if !matches_published {
                    let preserved = park_recovery_backup(&self.dest, &backup);
                    bail!(
                        "symlink rollback preserved externally changed link at {}; original copy preserved at {}",
                        self.dest.display(),
                        preserved.display()
                    );
                }
                sync_engine::remove_target(&self.dest).with_context(|| {
                    let preserved = park_recovery_backup(&self.dest, &backup);
                    format!(
                        "symlink rollback failed: could not unlink {} (original copy preserved at {})",
                        self.dest.display(),
                        preserved.display()
                    )
                })?;
            }
            sync_engine::EntryKind::Absent => {}
            sync_engine::EntryKind::Other => {
                let preserved = park_recovery_backup(&self.dest, &backup);
                bail!(
                    "symlink rollback refused to remove non-link entry at {}; original copy preserved at {}",
                    self.dest.display(),
                    preserved.display()
                );
            }
        }
        if let Err(err) = sync_engine::rename_noreplace(&backup, &self.dest) {
            let preserved = park_recovery_backup(&self.dest, &backup);
            return Err(anyhow::Error::from(err).context(format!(
                "symlink rollback failed while restoring {} into vacant slot; original copy preserved at {}",
                self.dest.display(),
                preserved.display()
            )));
        }
        Ok(())
    }
}

impl Drop for CommittedSymlinkSwap {
    fn drop(&mut self) {
        if !self.finalized {
            self.finalized = true;
            if let Err(err) = self.rollback_inner() {
                log::error!("CommittedSymlinkSwap auto-rollback failed: {err:#}");
            }
        }
    }
}

/// Atomically replace a real directory `dest` with a directory symlink (or
/// Windows junction when allowed by `fallback`) pointing to `source`, verifying
/// `FullInventory::capture(&backup) == *pre_inventory` AFTER setting `dest`
/// aside, and retaining `backup` inside [`CommittedSymlinkSwap`] until
/// `finalize()` is called after SQLite commits (`AGY-W2-1`, `CODEX-W2-20`).
pub(crate) fn swap_dir_with_symlink_deferred(
    source: &Path,
    dest: &Path,
    pre_inventory: &FullInventory,
    fallback: sync_engine::LinkFallback,
) -> Result<CommittedSymlinkSwap> {
    sync_engine::ensure_dst_not_inside_src(source, dest)?;
    let staged_link = skill_placement::staged_sibling(dest);
    let backup = backup_sibling(dest);

    file_watcher::mute_self_writes(&staged_link);
    file_watcher::mute_self_writes(&backup);
    file_watcher::mute_self_writes(dest);

    if let Err(err) = sync_engine::create_dir_link_only(source, &staged_link, fallback) {
        let _ = sync_engine::remove_target(&staged_link);
        return Err(err);
    }

    if let Err(err) = sync_engine::rename_with_retry(dest, &backup) {
        let _ = sync_engine::remove_target(&staged_link);
        return Err(err).with_context(|| {
            format!(
                "Convert to symlink: failed to set aside {}",
                dest.display()
            )
        });
    }

    let backup_matches = FullInventory::capture(&backup)
        .map(|actual| actual == *pre_inventory)
        .unwrap_or(false);
    if !backup_matches {
        let _ = sync_engine::remove_target(&staged_link);
        if let Err(rollback_err) = sync_engine::rename_with_retry(&backup, dest) {
            let preserved = park_recovery_backup(dest, &backup);
            bail!(
                "Convert to symlink stopped: {} changed externally while converting, and restore failed ({rollback_err}); original preserved at {}",
                dest.display(),
                preserved.display()
            );
        }
        bail!(
            "Convert to symlink stopped: {} changed externally while converting; retry after external edits finish",
            dest.display()
        );
    }

    if let Err(err) = sync_engine::rename_noreplace(&staged_link, dest) {
        let _ = sync_engine::remove_target(&staged_link);
        if backup.symlink_metadata().is_ok() {
            if let Err(rb_err) = sync_engine::rename_with_retry(&backup, dest) {
                let preserved = park_recovery_backup(dest, &backup);
                return Err(anyhow::Error::from(err).context(format!(
                    "Convert to symlink: failed to move symlink into {} AND restore failed ({rb_err}); original preserved at {}",
                    dest.display(),
                    preserved.display()
                )));
            }
        }
        return Err(anyhow::Error::from(err).context(format!(
            "Convert to symlink: failed to move symlink into {}",
            dest.display()
        )));
    }

    let published_link_kind = sync_engine::entry_kind(dest)
        .unwrap_or(sync_engine::EntryKind::Symlink);
    let published_link_target = std::fs::read_link(dest).ok();
    let link_mode = match published_link_kind {
        sync_engine::EntryKind::Junction => "junction",
        _ => "symlink",
    };

    Ok(CommittedSymlinkSwap {
        dest: dest.to_path_buf(),
        backup: Some(backup),
        link_mode,
        published_link_kind,
        published_link_target,
        finalized: false,
    })
}

// ── deterministic concurrent-write & filesystem-probe test hooks ──

#[cfg(test)]
type BeforePublishHookFn = Box<dyn FnMut(&Path)>;
#[cfg(test)]
type AfterCentralPublishHookFn = Box<dyn FnMut(&Path, &Path)>;
#[cfg(test)]
type AfterAuthHookFn = Box<dyn FnMut(&Path, &Path)>;
#[cfg(test)]
type BeforeDbCommitHookFn = Box<dyn FnMut() -> Result<()>>;
#[cfg(test)]
type BeforeRollbackSetAsideHookFn = Box<dyn FnMut(&Path)>;
#[cfg(test)]
type BeforeTargetPlaceHookFn = Box<dyn FnMut(&Path, &Path, &Path)>;

#[cfg(test)]
thread_local! {
    static BEFORE_PUBLISH_HOOK: std::cell::RefCell<Option<BeforePublishHookFn>> =
        const { std::cell::RefCell::new(None) };
    static AFTER_CENTRAL_PUBLISH_HOOK: std::cell::RefCell<Option<AfterCentralPublishHookFn>> =
        const { std::cell::RefCell::new(None) };
    static AFTER_AUTH_HOOK: std::cell::RefCell<Option<AfterAuthHookFn>> =
        const { std::cell::RefCell::new(None) };
    static BEFORE_DB_COMMIT_HOOK: std::cell::RefCell<Option<BeforeDbCommitHookFn>> =
        const { std::cell::RefCell::new(None) };
    static BEFORE_ROLLBACK_SET_ASIDE_HOOK: std::cell::RefCell<Option<BeforeRollbackSetAsideHookFn>> =
        const { std::cell::RefCell::new(None) };
    static BEFORE_TARGET_PLACE_HOOK: std::cell::RefCell<Option<BeforeTargetPlaceHookFn>> =
        const { std::cell::RefCell::new(None) };
    static FS_PROBES: std::cell::RefCell<Vec<PathBuf>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
pub(crate) struct BeforePublishHook(());

#[cfg(test)]
pub(crate) fn on_before_publish(hook: impl FnMut(&Path) + 'static) -> BeforePublishHook {
    BEFORE_PUBLISH_HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    BeforePublishHook(())
}

#[cfg(test)]
impl Drop for BeforePublishHook {
    fn drop(&mut self) {
        BEFORE_PUBLISH_HOOK.with(|slot| *slot.borrow_mut() = None);
    }
}

#[cfg(test)]
pub(crate) fn invoke_before_publish_hook(path: &Path) {
    BEFORE_PUBLISH_HOOK.with(|slot| {
        if let Some(hook) = slot.borrow_mut().as_mut() {
            hook(path);
        }
    });
}

#[cfg(test)]
pub(crate) struct AfterCentralPublishHook(());

#[cfg(test)]
pub(crate) fn on_after_central_publish(
    hook: impl FnMut(&Path, &Path) + 'static,
) -> AfterCentralPublishHook {
    AFTER_CENTRAL_PUBLISH_HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    AfterCentralPublishHook(())
}

#[cfg(test)]
impl Drop for AfterCentralPublishHook {
    fn drop(&mut self) {
        AFTER_CENTRAL_PUBLISH_HOOK.with(|slot| *slot.borrow_mut() = None);
    }
}

#[cfg(test)]
pub(crate) fn invoke_after_central_publish_hook(central_dest: &Path, target_dest: &Path) {
    AFTER_CENTRAL_PUBLISH_HOOK.with(|slot| {
        if let Some(hook) = slot.borrow_mut().as_mut() {
            hook(central_dest, target_dest);
        }
    });
}

#[cfg(test)]
pub(crate) struct AfterAuthHook(());

#[cfg(test)]
pub(crate) fn on_after_authorization(hook: impl FnMut(&Path, &Path) + 'static) -> AfterAuthHook {
    AFTER_AUTH_HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    AfterAuthHook(())
}

#[cfg(test)]
impl Drop for AfterAuthHook {
    fn drop(&mut self) {
        AFTER_AUTH_HOOK.with(|slot| *slot.borrow_mut() = None);
    }
}

#[cfg(test)]
pub(crate) fn invoke_after_authorization_hook(central_dir: &Path, target_dir: &Path) {
    AFTER_AUTH_HOOK.with(|slot| {
        if let Some(hook) = slot.borrow_mut().as_mut() {
            hook(central_dir, target_dir);
        }
    });
}

#[cfg(test)]
pub(crate) struct BeforeDbCommitHook(());

#[cfg(test)]
pub(crate) fn on_before_db_commit(
    hook: impl FnMut() -> Result<()> + 'static,
) -> BeforeDbCommitHook {
    BEFORE_DB_COMMIT_HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    BeforeDbCommitHook(())
}

#[cfg(test)]
impl Drop for BeforeDbCommitHook {
    fn drop(&mut self) {
        BEFORE_DB_COMMIT_HOOK.with(|slot| *slot.borrow_mut() = None);
    }
}

#[cfg(test)]
pub(crate) fn invoke_before_db_commit_hook() -> Result<()> {
    BEFORE_DB_COMMIT_HOOK.with(|slot| {
        if let Some(hook) = slot.borrow_mut().as_mut() {
            hook()
        } else {
            Ok(())
        }
    })
}

#[cfg(test)]
pub(crate) struct BeforeRollbackSetAsideHook(());

#[cfg(test)]
pub(crate) fn on_before_rollback_set_aside(
    hook: impl FnMut(&Path) + 'static,
) -> BeforeRollbackSetAsideHook {
    BEFORE_ROLLBACK_SET_ASIDE_HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    BeforeRollbackSetAsideHook(())
}

#[cfg(test)]
impl Drop for BeforeRollbackSetAsideHook {
    fn drop(&mut self) {
        BEFORE_ROLLBACK_SET_ASIDE_HOOK.with(|slot| *slot.borrow_mut() = None);
    }
}

#[cfg(test)]
fn invoke_before_rollback_set_aside_hook(dest: &Path) {
    BEFORE_ROLLBACK_SET_ASIDE_HOOK.with(|slot| {
        if let Some(hook) = slot.borrow_mut().as_mut() {
            hook(dest);
        }
    });
}

#[cfg(test)]
pub(crate) struct BeforeTargetPlaceHook(());

#[cfg(test)]
pub(crate) fn on_before_target_place(
    hook: impl FnMut(&Path, &Path, &Path) + 'static,
) -> BeforeTargetPlaceHook {
    BEFORE_TARGET_PLACE_HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    BeforeTargetPlaceHook(())
}

#[cfg(test)]
impl Drop for BeforeTargetPlaceHook {
    fn drop(&mut self) {
        BEFORE_TARGET_PLACE_HOOK.with(|slot| *slot.borrow_mut() = None);
    }
}

#[cfg(test)]
fn invoke_before_target_place_hook(target_staged: &Path, target_dest: &Path, target_backup: &Path) {
    BEFORE_TARGET_PLACE_HOOK.with(|slot| {
        if let Some(hook) = slot.borrow_mut().as_mut() {
            hook(target_staged, target_dest, target_backup);
        }
    });
}

#[cfg(test)]
pub(crate) fn record_fs_probe(path: &Path) {
    FS_PROBES.with(|probes| probes.borrow_mut().push(path.to_path_buf()));
}

#[cfg(test)]
pub(crate) fn take_fs_probes() -> Vec<PathBuf> {
    FS_PROBES.with(|probes| std::mem::take(&mut *probes.borrow_mut()))
}
