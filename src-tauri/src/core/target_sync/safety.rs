//! Containment, protected-entry, Hermes bundled/Hub, local-only exposure, and
//! concurrent-write guards for symmetric two-way target sync (`sm-w5y.4`).

use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Component, Path, PathBuf};
use unicode_normalization::UnicodeNormalization;
use walkdir::WalkDir;

use crate::core::baseline::{
    self, folded_sha256, ignore_manifest_of, slash_path, validate_manifest_rel_path, BaselineFile,
    DeploymentTreeData,
};
use crate::core::skill_store::SkillStore;
use crate::core::skill_update_merge::exposure;
use crate::core::target_registry::{self, DeploymentTargetRecord, TargetKind};
use crate::core::{
    central_repo, content_hash, file_watcher, skill_metadata, skill_placement, sync_engine,
    tool_adapters, tool_service,
};

// ── strict containment & path classification ──

/// Strict central-library containment check (`CODEX-1`): `central_path` must be
/// a real directory (never a symlink) strictly inside `central_repo::skills_dir()`.
pub(crate) fn validated_library_dir(skill_name: &str, central_path: &str) -> Result<PathBuf> {
    let path = crate::commands::skills::library_dir(central_path)
        .map_err(|err| anyhow::anyhow!(err.message))?;
    let meta = match std::fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            bail!("library copy of {skill_name} is missing: {}", path.display());
        }
        Err(err) => {
            return Err(err).with_context(|| format!("failed to inspect {}", path.display()));
        }
    };
    if meta.file_type().is_symlink() {
        bail!(
            "library copy of {skill_name} is a symlink ({}); Skills Manager will not modify an aliased skill folder",
            path.display()
        );
    }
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

/// Strict target containment check: ensures `relative_path` is safe,
/// `recorded_target_path` lies strictly inside `target.skills_dir` at that
/// relative path, and no existing intermediate ancestor is a symlink escaping
/// `target.skills_dir`.
pub(crate) fn validated_target_path(
    target: &DeploymentTargetRecord,
    relative_path: &str,
    recorded_target_path: &str,
) -> Result<PathBuf> {
    let rel = validate_relative_path(relative_path)?;
    if recorded_target_path.contains('\0') || target.skills_dir.contains('\0') {
        bail!("deployment target path contains a NUL byte");
    }
    if target.skills_dir.trim().is_empty() {
        bail!("deployment target {} has an empty skills_dir", target.id);
    }

    let stripped = target_registry::strip_lexical_prefix(recorded_target_path, &target.skills_dir)
        .with_context(|| {
            format!(
                "deployment target_path {:?} escapes target skills_dir {:?}",
                recorded_target_path, target.skills_dir
            )
        })?;

    let case_insensitive_rel = !is_wsl_unc_path(&target.skills_dir)
        && (target_registry::is_windows_prefix(&target.skills_dir) || cfg!(windows));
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
            target.skills_dir
        );
    }

    let root = PathBuf::from(&target.skills_dir);
    ensure_no_symlink_ancestors(&root, &rel)?;

    let resolved = join_rel_segments(&root, &rel);
    if let Ok(meta) = std::fs::symlink_metadata(&resolved) {
        if !meta.file_type().is_symlink() && meta.file_type().is_dir() {
            if let (Ok(root_canon), Ok(target_canon)) =
                (root.canonicalize(), resolved.canonicalize())
            {
                if !target_canon.starts_with(&root_canon) || target_canon == root_canon {
                    bail!(
                        "deployment target path {} resolves outside target skills_dir {}",
                        resolved.display(),
                        root.display()
                    );
                }
            }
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

/// Verify that no intermediate parent directory between `root` and `rel`'s leaf
/// is a symlink or non-directory (prevents symlink-ancestor escape).
pub(crate) fn ensure_no_symlink_ancestors(root: &Path, rel: &str) -> Result<()> {
    let mut cursor = root.to_path_buf();
    let parts: Vec<&str> = rel.split('/').collect();
    for seg in &parts[..parts.len().saturating_sub(1)] {
        cursor.push(seg);
        match std::fs::symlink_metadata(&cursor) {
            Ok(meta) if meta.file_type().is_symlink() => {
                bail!(
                    "refusing to access {rel}: parent directory {} is a symlink",
                    cursor.display()
                );
            }
            Ok(meta) if !meta.file_type().is_dir() => {
                bail!(
                    "refusing to access {rel}: parent {} is not a directory",
                    cursor.display()
                );
            }
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => break,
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
    let trimmed = raw.trim();
    let rest = trimmed
        .strip_prefix(r"\\?\UNC\")
        .or_else(|| trimmed.strip_prefix(r"\\?\unc\"))
        .or_else(|| trimmed.strip_prefix("//?/UNC/"))
        .or_else(|| trimmed.strip_prefix("//?/unc/"))
        .or_else(|| trimmed.strip_prefix(r"\\"))
        .or_else(|| trimmed.strip_prefix("//"));
    let Some(rest) = rest else {
        return false;
    };
    let host = rest
        .split(['\\', '/'])
        .find(|segment| !segment.is_empty())
        .unwrap_or_default();
    host.eq_ignore_ascii_case("wsl.localhost") || host.eq_ignore_ascii_case("wsl$")
}

/// Returns `Some(reason)` when `target` must never have copy deployments
/// converted into directory symlinks pointing at the central library.
///
/// Windows Hermes named profiles (`agent_instance`, `sync_mode_override = Some("copy")`)
/// ARE eligible for opt-in symlink conversion per Owner Decision #2; only WSL UNC
/// targets and Antigravity-read `project_dir` targets (`#653`) are refused.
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
                    && target_registry::normalize_relative_path(
                        adapter.project_relative_skills_dir(),
                    ) == rel_dir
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

// ── manifests & diffing ──

/// Canonical comparison manifest of a skill tree (CRLF-folded content hashes,
/// `.gitignore` manifest, and Unix executable bits).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DirManifest {
    pub content: Vec<BaselineFile>,
    pub ignores: Vec<BaselineFile>,
    /// Content file executable bits (`100755` vs `100644`). Compared on Unix only.
    pub executables: BTreeMap<String, bool>,
}

pub(crate) fn capture_dir_manifest(dir: &Path) -> Result<DirManifest> {
    let entries = content_hash::list_content_files_strict(dir)?;
    let mut content = Vec::with_capacity(entries.len());
    let mut executables = BTreeMap::new();
    for entry in &entries {
        validate_manifest_rel_path(&entry.relative_path)?;
        let bytes = std::fs::read(&entry.path)
            .with_context(|| format!("failed to read {}", entry.path.display()))?;
        content.push(BaselineFile {
            path: entry.relative_path.clone(),
            sha256: folded_sha256(&bytes),
        });
        executables.insert(entry.relative_path.clone(), entry.is_executable());
    }
    content.sort_by(|a, b| a.path.cmp(&b.path));
    let mut ignores = ignore_manifest_of(dir)?;
    ignores.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(DirManifest {
        content,
        ignores,
        executables,
    })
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
pub(crate) fn inspect_protected_entries(dir: &Path) -> Result<Vec<String>> {
    let mut protected = Vec::new();
    for entry in WalkDir::new(dir).min_depth(1).follow_links(false) {
        let entry = entry.with_context(|| {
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
            continue;
        }
        // Skip interior files under an already-flagged `.git` folder.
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
            ) || junction::exists(entry.path()).unwrap_or(false);
            if is_junction {
                protected.push(rel);
            }
        }
    }
    protected.sort();
    protected.dedup();
    Ok(protected)
}

pub(crate) fn ensure_no_protected_entries(action: &str, dir: &Path) -> Result<()> {
    let protected = inspect_protected_entries(dir)?;
    if !protected.is_empty() {
        bail!(
            "{action} stopped: {} contains protected or unrepresented entries ({}) that replacement would destroy — move them out first",
            dir.display(),
            protected.join(", ")
        );
    }
    Ok(())
}

/// Owner Decision #2 guard: refuses converting any Hermes bundled skill (listed in
/// `<skills_dir>/.bundled_manifest`) or Hub-installed skill (listed in
/// `<skills_dir>/.hub/lock.json`) into a symlink.
pub(crate) struct TargetProtectionGuard {
    bundled_names: HashSet<String>,
    hub_names: HashSet<String>,
    hub_rel_paths: HashSet<String>,
    hub_abs_keys: HashSet<String>,
}

impl TargetProtectionGuard {
    /// Load `.bundled_manifest` and `.hub/lock.json` under `skills_dir`.
    /// Missing files are normal (`empty`), but an unreadable or malformed file
    /// fails closed so a Hub/bundled skill is never silently symlinked.
    pub(crate) fn load(skills_dir: &Path) -> Result<Self> {
        let mut guard = Self {
            bundled_names: HashSet::new(),
            hub_names: HashSet::new(),
            hub_rel_paths: HashSet::new(),
            hub_abs_keys: HashSet::new(),
        };

        let manifest_path = skills_dir.join(".bundled_manifest");
        match std::fs::read_to_string(&manifest_path) {
            Ok(content) => {
                for line in content.lines() {
                    let trimmed = line.trim();
                    if trimmed.is_empty() || trimmed.starts_with('#') {
                        continue;
                    }
                    let name = trimmed.split(':').next().unwrap_or(trimmed).trim();
                    if !name.is_empty() {
                        guard.bundled_names.insert(fold_name(name));
                    }
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(err).with_context(|| {
                    format!(
                        "refusing symlink conversion: failed to read {}",
                        manifest_path.display()
                    )
                });
            }
        }

        let lock_path = skills_dir.join(".hub").join("lock.json");
        match std::fs::read_to_string(&lock_path) {
            Ok(content) => {
                let value: serde_json::Value =
                    serde_json::from_str(&content).with_context(|| {
                        format!(
                            "refusing symlink conversion: failed to parse {}",
                            lock_path.display()
                        )
                    })?;
                guard.collect_hub_entries(&value, skills_dir);
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(err).with_context(|| {
                    format!(
                        "refusing symlink conversion: failed to read {}",
                        lock_path.display()
                    )
                });
            }
        }

        Ok(guard)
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
                        self.hub_names.insert(fold_name(key));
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

    fn collect_hub_collection(&mut self, value: &serde_json::Value, skills_dir_str: &str) {
        match value {
            serde_json::Value::Object(map) => {
                for (key, entry) in map {
                    self.hub_names.insert(fold_name(key));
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
                        if !name.trim().is_empty() {
                            self.hub_names.insert(fold_name(name));
                        }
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
                self.hub_rel_paths.insert(fold_name(&norm));
                if let Some(leaf) = norm.rsplit('/').next() {
                    self.hub_names.insert(fold_name(leaf));
                }
            }
        } else if !trimmed.starts_with('/')
            && !trimmed.starts_with('\\')
            && !has_windows_drive_prefix(trimmed)
        {
            let norm = target_registry::normalize_relative_path(trimmed);
            if !norm.is_empty() {
                self.hub_rel_paths.insert(fold_name(&norm));
                if let Some(leaf) = norm.rsplit('/').next() {
                    self.hub_names.insert(fold_name(leaf));
                }
            }
        } else {
            let (_, leaf) = target_registry::lexical_parent_and_leaf(trimmed);
            if !leaf.is_empty() {
                self.hub_names.insert(fold_name(&leaf));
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

        let mut candidate_names = vec![fold_name(leaf), fold_name(&norm_rel)];
        if let Some(fm) = frontmatter_name.as_deref() {
            candidate_names.push(fold_name(fm));
        }
        if let Some(sn) = skill_name {
            candidate_names.push(fold_name(sn));
        }

        if candidate_names
            .iter()
            .any(|name| self.bundled_names.contains(name))
        {
            return Some("listed in .bundled_manifest (Hermes bundled skill)");
        }

        let entry_key =
            target_registry::normalize_platform_dir_key(&entry_dir.to_string_lossy());
        if self.hub_rel_paths.contains(&fold_name(&norm_rel))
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

fn fold_name(name: &str) -> String {
    name.trim().nfc().collect::<String>().to_lowercase()
}

// ── staging, file copying, local-only preservation & permissions ──

/// Owns a private staging directory.
/// - `new_private_outside()` creates a `0700` dir under `cache_dir()/target-sync-staging/`
///   so `--dry-run` NEVER writes inside `central_repo::skills_dir()` or `target.skills_dir` (`AGY-1`).
/// - `new_sibling(dest)` mutes `file_watcher` BEFORE creating the sibling staging dir beside `dest`.
pub(crate) struct StagedTargetSync {
    pub(crate) root: PathBuf,
    mute_on_drop: bool,
}

impl StagedTargetSync {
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
        })
    }

    pub(crate) fn contents(&self) -> PathBuf {
        self.root.join("skill")
    }
}

impl Drop for StagedTargetSync {
    fn drop(&mut self) {
        if self.root.symlink_metadata().is_ok() {
            if self.mute_on_drop {
                file_watcher::mute_self_writes(&self.root);
            }
            if let Err(err) = std::fs::remove_dir_all(&self.root) {
                log::warn!("could not remove staging dir {}: {err}", self.root.display());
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

/// Copy every content file and `.gitignore` file from `src` into `dst`,
/// preserving Unix executable bits (`0o755`/`0o644` or source mode).
pub(crate) fn copy_content_and_ignores(src: &Path, dst: &Path) -> Result<()> {
    std::fs::create_dir_all(dst)
        .with_context(|| format!("failed to create {}", dst.display()))?;
    for entry in content_hash::list_content_files_strict(src)? {
        validate_manifest_rel_path(&entry.relative_path)?;
        let out = dst.join(&entry.relative_path);
        copy_single_file(&entry.path, &out)?;
    }
    for rel in baseline::ignore_file_paths(src)? {
        validate_manifest_rel_path(&rel)?;
        let src_file = src.join(&rel);
        let out = dst.join(&rel);
        copy_single_file(&src_file, &out)?;
    }
    Ok(())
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
    baseline_files: Option<&[BaselineFile]>,
) -> Result<Vec<String>> {
    let local_only = exposure::local_only_files(existing_dest, baseline_files)?;
    if local_only.is_empty() {
        return Ok(Vec::new());
    }

    let staged_folded: HashSet<String> = content_hash::list_content_files_strict(staged)?
        .into_iter()
        .map(|entry| fold_name(&entry.relative_path))
        .collect();

    let mut preserved = Vec::new();
    for rel in local_only {
        if staged_folded.contains(&fold_name(&rel)) {
            continue;
        }
        let src = existing_dest.join(&rel);
        if src.symlink_metadata().is_ok_and(|m| m.file_type().is_file()) {
            let dst = staged.join(&rel);
            copy_single_file(&src, &dst)?;
            preserved.push(rel);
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

#[cfg(unix)]
pub(crate) fn apply_file_executable_bit(dest: &Path, executable: bool) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let existing_mode = std::fs::symlink_metadata(dest)
        .ok()
        .map(|m| m.permissions().mode() & 0o777);
    let target_mode = match existing_mode {
        Some(mode) => {
            if executable {
                let exec_mask = (mode & 0o444) >> 2;
                mode | exec_mask | 0o100
            } else {
                mode & !0o111
            }
        }
        None => {
            if executable {
                0o755
            } else {
                0o644
            }
        }
    };
    std::fs::set_permissions(dest, std::fs::Permissions::from_mode(target_mode))?;
    Ok(())
}

#[cfg(not(unix))]
pub(crate) fn apply_file_executable_bit(_dest: &Path, _executable: bool) -> Result<()> {
    Ok(())
}

// ── concurrent-edit detection (CODEX-9) & atomic swaps ──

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
        for entry in WalkDir::new(root).min_depth(1).follow_links(false) {
            let entry = entry.with_context(|| format!("failed to walk {}", root.display()))?;
            let rel = slash_path(entry.path().strip_prefix(root).unwrap_or(entry.path()));
            let ft = entry.file_type();
            let item = if ft.is_symlink() {
                let target = std::fs::read_link(entry.path())
                    .with_context(|| format!("failed to read link {}", entry.path().display()))?;
                InventoryEntry::Symlink { target }
            } else if ft.is_dir() {
                InventoryEntry::Dir {
                    unix_mode: file_unix_mode(entry.path()),
                }
            } else if ft.is_file() {
                let bytes = std::fs::read(entry.path())
                    .with_context(|| format!("failed to read {}", entry.path().display()))?;
                InventoryEntry::File {
                    raw_sha256: hex::encode(Sha256::digest(&bytes)),
                    unix_mode: file_unix_mode(entry.path()),
                }
            } else {
                InventoryEntry::Other
            };
            entries.insert(rel, item);
        }
        Ok(Self { entries })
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

fn backup_sibling(dest: &Path) -> PathBuf {
    let name = dest
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "skill".to_string());
    dest.with_file_name(format!(".{name}.backup-{}", uuid::Uuid::new_v4()))
}

/// Place `staged` at a previously absent `dest` without replacing anything that
/// appeared concurrently.
pub(crate) fn place_new_dir_checked(staged: &Path, dest: &Path, action: &str) -> Result<()> {
    file_watcher::mute_self_writes(dest);
    sync_engine::rename_noreplace(staged, dest).with_context(|| {
        format!(
            "{action} stopped: could not place new directory at {}",
            dest.display()
        )
    })
}

/// Atomic directory replacement with concurrent-write verification (`CODEX-9`)
/// and bounded Windows rename-lock retry (`sm-5qn`).
pub(crate) fn swap_dir_checked(
    staged: &Path,
    dest: &Path,
    pre_inventory: &FullInventory,
    action: &str,
) -> Result<()> {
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
            log::error!(
                "{action} rollback failed (original kept at {}): {rollback_err}",
                backup.display()
            );
        }
        bail!(
            "{action} stopped: {} changed externally while staging; retry after external edits finish",
            dest.display()
        );
    }

    if let Err(err) = sync_engine::rename_with_retry(staged, dest) {
        if backup.symlink_metadata().is_ok() {
            let _ = sync_engine::rename_with_retry(&backup, dest);
        }
        return Err(err).with_context(|| format!("{action}: failed to place {}", dest.display()));
    }

    if let Err(err) = std::fs::remove_dir_all(&backup) {
        log::warn!(
            "{action} succeeded for {}, but backup {} could not be removed: {err}",
            dest.display(),
            backup.display()
        );
    }
    Ok(())
}

/// Two-phase atomic swap for 3-way merge: commits BOTH `central` and `target`,
/// holding `central`'s backup until `target` succeeds so any concurrent edit or
/// swap failure on `target` rolls `central` cleanly back to its pre-merge state.
#[allow(clippy::too_many_arguments)]
pub(crate) fn two_phase_swap_dirs_checked(
    central_staged: &Path,
    central_dest: &Path,
    pre_central: &FullInventory,
    target_staged: &Path,
    target_dest: &Path,
    pre_target: &FullInventory,
    action: &str,
) -> Result<()> {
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
        let _ = sync_engine::rename_with_retry(&central_backup, central_dest);
        bail!(
            "{action} stopped: library directory {} changed externally while staging; retry after external edits finish",
            central_dest.display()
        );
    }

    if let Err(err) = sync_engine::rename_with_retry(central_staged, central_dest) {
        let _ = sync_engine::rename_with_retry(&central_backup, central_dest);
        return Err(err)
            .with_context(|| format!("{action}: failed to place {}", central_dest.display()));
    }

    // Helper to roll back central if Phase 2 (target) fails.
    let rollback_central = || {
        let rollback_scratch = backup_sibling(central_dest);
        file_watcher::mute_self_writes(&rollback_scratch);
        if sync_engine::rename_with_retry(central_dest, &rollback_scratch).is_ok() {
            if let Err(err) = sync_engine::rename_with_retry(&central_backup, central_dest) {
                log::error!(
                    "{action}: central rollback failed (original kept at {}): {err}",
                    central_backup.display()
                );
            } else {
                let _ = std::fs::remove_dir_all(&rollback_scratch);
            }
        }
    };

    // Phase 2: swap target.
    if let Err(err) = sync_engine::rename_with_retry(target_dest, &target_backup) {
        rollback_central();
        return Err(err).with_context(|| {
            format!(
                "{action}: failed to move {} to backup (library rolled back)",
                target_dest.display()
            )
        });
    }

    let target_unchanged = FullInventory::capture(&target_backup)
        .map(|actual| actual == *pre_target)
        .unwrap_or(false);
    if !target_unchanged {
        let _ = sync_engine::rename_with_retry(&target_backup, target_dest);
        rollback_central();
        bail!(
            "{action} stopped: target directory {} changed externally while staging; both library and target were left untouched",
            target_dest.display()
        );
    }

    if let Err(err) = sync_engine::rename_with_retry(target_staged, target_dest) {
        let _ = sync_engine::rename_with_retry(&target_backup, target_dest);
        rollback_central();
        return Err(err).with_context(|| {
            format!(
                "{action}: failed to place {} (library and target rolled back)",
                target_dest.display()
            )
        });
    }

    // Both sides committed: clean up backups best-effort.
    if let Err(err) = std::fs::remove_dir_all(&central_backup) {
        log::warn!(
            "{action}: could not remove central backup {}: {err}",
            central_backup.display()
        );
    }
    if let Err(err) = std::fs::remove_dir_all(&target_backup) {
        log::warn!(
            "{action}: could not remove target backup {}: {err}",
            target_backup.display()
        );
    }
    Ok(())
}

/// Atomically replace an `InSync` real directory `dest` with a directory symlink
/// (or Windows junction when symlink privilege is absent and `fallback` allows it)
/// pointing to `source`, verifying `dest` was not modified concurrently (`CODEX-9`).
pub(crate) fn swap_dir_with_symlink_checked(
    source: &Path,
    dest: &Path,
    pre_inventory: &FullInventory,
    fallback: sync_engine::LinkFallback,
) -> Result<()> {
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
            log::error!(
                "Convert to symlink rollback failed (original kept at {}): {rollback_err}",
                backup.display()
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
            let _ = sync_engine::rename_with_retry(&backup, dest);
        }
        return Err(anyhow::Error::from(err).context(format!(
            "Convert to symlink: failed to move symlink into {}",
            dest.display()
        )));
    }

    if let Err(err) = std::fs::remove_dir_all(&backup) {
        log::warn!(
            "Converted {} to symlink, but previous copy at {} could not be removed: {err}",
            dest.display(),
            backup.display()
        );
    }
    Ok(())
}

// ── deterministic concurrent-write test hook ──

#[cfg(test)]
type BeforePublishHookFn = Box<dyn FnMut(&Path)>;

#[cfg(test)]
thread_local! {
    static BEFORE_PUBLISH_HOOK: std::cell::RefCell<Option<BeforePublishHookFn>> =
        const { std::cell::RefCell::new(None) };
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
