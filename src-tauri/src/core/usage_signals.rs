//! Strictly read-only, non-waking reader for Hermes Agent `.usage.json` files (`F19`).
//!
//! Safety guarantees:
//! 1. Validates every candidate Hermes `skills_dir` via component-aware
//!    `skill_identity::resolve_path_non_waking` BEFORE any filesystem probe,
//!    ensuring zero OS calls touch stopped WSL distributions directly or via
//!    local symlinks/junctions (`CODEX-W10-W1-5`).
//! 2. Never opens Hermes `state.db` and never acquires `.usage.json.lock`.
//! 3. Opens `.usage.json` no-follow (`O_NOFOLLOW` / `FILE_FLAG_OPEN_REPARSE_POINT`)
//!    and reads from that single handle via `Read::take(MAX_USAGE_FILE_BYTES + 1)`
//!    (4 MiB ceiling), evicting stale cache entries on missing, invalid, or
//!    oversized files (`AGY-W10-W1-4`, `CODEX-W10-W1-6`).
//! 4. Attributes nested `category/slug` entries via Hermes deployment
//!    `relative_path` first and unambiguous leaf-slug fallback second, using
//!    platform-correct path deduplication (`CODEX-W10-W1-7`).
//! 5. Parses numeric timestamps with checked math and sane year bounds so
//!    `i64::MIN`/`i64::MAX` never panic or win comparisons (`CODEX-W10-W1-15`).

use chrono::{DateTime, Datelike, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use super::curation_notes::open_regular_file_no_follow_io;
use super::skill_identity::{self, NonWakingPathStatus, PhysicalEntryId};
use super::skill_store::{SkillRecord, SkillStore};
use super::target_registry::{self, TargetKind};

/// Maximum bytes read from a single `.usage.json` file.
const MAX_USAGE_FILE_BYTES: u64 = 4 * 1024 * 1024;
const USAGE_FILE_NAME: &str = ".usage.json";
const MIN_VALID_TIMESTAMP_YEAR: i32 = 2000;
const MAX_VALID_TIMESTAMP_YEAR: i32 = 2200;

/// Aggregated read-only Hermes usage metrics for one skill across all online
/// Hermes targets (default + named profiles / online WSL instances).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HermesUsageSummary {
    pub use_count: u64,
    pub view_count: u64,
    pub last_used_at: Option<String>,
    pub last_used_at_ms: Option<i64>,
    pub profile_count: usize,
    pub sources: Vec<String>,
}

#[derive(Debug, Clone)]
struct ParsedUsageEntry {
    /// Normalized forward-slash relative key (e.g. `"creative/tool"` or `"tool"`).
    norm_key: String,
    /// Lowercase leaf slug (e.g. `"tool"`).
    leaf_slug: String,
    use_count: u64,
    view_count: u64,
    last_used_at: Option<String>,
    last_used_at_ms: Option<i64>,
}

#[derive(Debug, Clone)]
struct CachedUsageFile {
    physical_id: PhysicalEntryId,
    len: u64,
    content_sha256: [u8; 32],
    entries: Vec<ParsedUsageEntry>,
}

fn usage_cache() -> &'static Mutex<HashMap<PathBuf, CachedUsageFile>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, CachedUsageFile>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

#[cfg(test)]
pub(crate) fn clear_cache_for_tests() {
    if let Ok(mut guard) = usage_cache().lock() {
        guard.clear();
    }
}

fn evict_cache_entry(path: &Path) {
    if let Ok(mut cache) = usage_cache().lock() {
        cache.remove(path);
    }
}

fn normalize_usage_key(raw: &str) -> Option<(String, String)> {
    let norm = raw
        .trim()
        .replace('\\', "/")
        .split('/')
        .map(str::trim)
        .filter(|seg| !seg.is_empty() && *seg != ".")
        .collect::<Vec<_>>()
        .join("/");
    if norm.is_empty() {
        return None;
    }
    let leaf = norm.rsplit('/').next().unwrap_or(&norm).to_ascii_lowercase();
    if leaf.is_empty() {
        return None;
    }
    Some((norm, leaf))
}

fn normalize_slug_key(slug: &str) -> String {
    slug.trim().to_ascii_lowercase()
}

fn platform_path_key(raw: &str) -> String {
    let trimmed = raw.trim().replace('\\', "/");
    let stripped = trimmed.trim_end_matches('/');
    #[cfg(windows)]
    {
        stripped.to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        stripped.to_string()
    }
}

fn platform_relative_key(rel: &str) -> String {
    let norm = rel
        .trim()
        .replace('\\', "/")
        .split('/')
        .map(str::trim)
        .filter(|seg| !seg.is_empty() && *seg != ".")
        .collect::<Vec<_>>()
        .join("/");
    #[cfg(windows)]
    {
        norm.to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        norm
    }
}

fn parse_u64_field(obj: &serde_json::Map<String, Value>, key: &str) -> u64 {
    match obj.get(key) {
        Some(Value::Number(n)) => n
            .as_u64()
            .or_else(|| n.as_f64().filter(|f| f.is_finite() && *f >= 0.0).map(|f| f as u64))
            .unwrap_or(0),
        _ => 0,
    }
}

fn is_sane_timestamp(dt: &DateTime<Utc>) -> bool {
    let year = dt.year();
    (MIN_VALID_TIMESTAMP_YEAR..=MAX_VALID_TIMESTAMP_YEAR).contains(&year)
}

fn parse_timestamp_field(
    obj: &serde_json::Map<String, Value>,
    key: &str,
) -> (Option<String>, Option<i64>) {
    match obj.get(key) {
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return (None, None);
            }
            match DateTime::parse_from_rfc3339(trimmed) {
                Ok(dt) => {
                    let utc = dt.with_timezone(&Utc);
                    if is_sane_timestamp(&utc) {
                        (Some(trimmed.to_string()), Some(utc.timestamp_millis()))
                    } else {
                        (None, None)
                    }
                }
                Err(_) => (None, None),
            }
        }
        Some(Value::Number(n)) => {
            let Some(val) = n.as_i64() else {
                return (None, None);
            };
            if val <= 0 {
                return (None, None);
            }
            let dt = if val >= 1_000_000_000_000 {
                Utc.timestamp_millis_opt(val).single()
            } else {
                Utc.timestamp_opt(val, 0).single()
            };
            match dt.filter(is_sane_timestamp) {
                Some(valid) => (Some(valid.to_rfc3339()), Some(valid.timestamp_millis())),
                None => (None, None),
            }
        }
        _ => (None, None),
    }
}

fn parse_usage_json_bytes(bytes: &[u8]) -> Result<Vec<ParsedUsageEntry>, String> {
    let root: Value = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    let Some(map) = root.as_object() else {
        return Err("root JSON value is not an object".to_string());
    };

    let mut entries = Vec::with_capacity(map.len());
    for (raw_key, val) in map {
        let Some(obj) = val.as_object() else {
            continue;
        };
        let Some((norm_key, leaf_slug)) = normalize_usage_key(raw_key) else {
            continue;
        };
        let use_count = parse_u64_field(obj, "use_count");
        let view_count = parse_u64_field(obj, "view_count");
        let (last_used_at, last_used_at_ms) = parse_timestamp_field(obj, "last_used_at");

        entries.push(ParsedUsageEntry {
            norm_key,
            leaf_slug,
            use_count,
            view_count,
            last_used_at,
            last_used_at_ms,
        });
    }
    Ok(entries)
}

/// Read one Hermes skills directory's `.usage.json` strictly read-only,
/// non-waking (including aliased/symlinked ancestors), no-follow, and bounded
/// to `MAX_USAGE_FILE_BYTES`.
fn read_hermes_dir_usage(skills_dir: &str) -> Option<Vec<ParsedUsageEntry>> {
    let trimmed = skills_dir.trim();
    if trimmed.is_empty() {
        return None;
    }

    // Component-aware non-waking resolution catches both direct stopped-WSL
    // paths AND local symlinks/junctions pointing into an offline root.
    let resolved_dir = match skill_identity::resolve_path_non_waking(Path::new(trimmed), true, false)
    {
        NonWakingPathStatus::Resolved {
            resolved_path,
            is_dir: true,
            ..
        } => resolved_path,
        NonWakingPathStatus::UnavailableOffline { reason } => {
            log::debug!("usage_signals: skipping offline/stopped path {trimmed:?}: {reason}");
            return None;
        }
        _ => return None,
    };

    let usage_path = resolved_dir.join(USAGE_FILE_NAME);
    let (file, meta) = match open_regular_file_no_follow_io(&usage_path) {
        Ok(Some(pair)) => pair,
        Ok(None) => {
            evict_cache_entry(&usage_path);
            return None;
        }
        Err(err) => {
            log::debug!(
                "usage_signals: skipping unreadable usage file {}: {err}",
                usage_path.display()
            );
            evict_cache_entry(&usage_path);
            return None;
        }
    };

    let initial_len = meta.len();
    if initial_len > MAX_USAGE_FILE_BYTES {
        log::warn!(
            "usage_signals: skipping oversized usage file {} ({initial_len} bytes > {MAX_USAGE_FILE_BYTES})",
            usage_path.display()
        );
        evict_cache_entry(&usage_path);
        return None;
    }

    // Derive physical file identity directly from the opened handle so pathname
    // swaps cannot associate old bytes with a replacement file (`CODEX-W10-W1-6`).
    let physical_id = skill_identity::physical_entry_id_from_file(&file);

    let mut bytes = Vec::with_capacity((initial_len as usize).min(MAX_USAGE_FILE_BYTES as usize));
    if let Err(err) = (&file)
        .take(MAX_USAGE_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
    {
        log::debug!("usage_signals: could not read {}: {err}", usage_path.display());
        evict_cache_entry(&usage_path);
        return None;
    }
    let byte_len = bytes.len() as u64;
    if byte_len > MAX_USAGE_FILE_BYTES {
        log::warn!(
            "usage_signals: skipping usage file {} that grew past {MAX_USAGE_FILE_BYTES} bytes",
            usage_path.display()
        );
        evict_cache_entry(&usage_path);
        return None;
    }

    let content_sha256: [u8; 32] = Sha256::digest(&bytes).into();
    if let Some(pid) = physical_id {
        if let Ok(cache) = usage_cache().lock() {
            if let Some(cached) = cache.get(&usage_path) {
                if cached.physical_id == pid
                    && cached.len == byte_len
                    && cached.content_sha256 == content_sha256
                {
                    return Some(cached.entries.clone());
                }
            }
        }
    }

    match parse_usage_json_bytes(&bytes) {
        Ok(entries) => {
            if let Some(pid) = physical_id {
                if let Ok(mut cache) = usage_cache().lock() {
                    cache.insert(
                        usage_path,
                        CachedUsageFile {
                            physical_id: pid,
                            len: byte_len,
                            content_sha256,
                            entries: entries.clone(),
                        },
                    );
                }
            } else {
                evict_cache_entry(&usage_path);
            }
            Some(entries)
        }
        Err(err) => {
            log::warn!(
                "usage_signals: ignoring malformed {}: {err}",
                usage_path.display()
            );
            evict_cache_entry(&usage_path);
            None
        }
    }
}

/// Enumerate candidate `(source_target_id, skills_dir)` pairs for Hermes targets.
fn collect_hermes_candidate_dirs(store: &SkillStore) -> Vec<(String, String)> {
    let mut candidates: Vec<(String, String)> = Vec::new();
    let mut seen_dirs: HashSet<String> = HashSet::new();
    let mut has_global_hermes = false;

    let mut push_unique = |target_id: String, dir: String| {
        let trimmed = dir.trim();
        if trimmed.is_empty() {
            return;
        }
        let dedup_key = platform_path_key(trimmed);
        if seen_dirs.insert(dedup_key) {
            candidates.push((target_id, trimmed.to_string()));
        }
    };

    if let Ok(targets) = store.list_deployment_targets() {
        for target in targets {
            if target.agent_key != "hermes" {
                continue;
            }
            if !matches!(target.kind, TargetKind::GlobalAgent | TargetKind::AgentInstance) {
                continue;
            }
            if target.kind == TargetKind::GlobalAgent {
                has_global_hermes = true;
            }
            let effective_dir = skill_identity::effective_target_skills_dir(store, &target);
            push_unique(target.id, effective_dir);
        }
    }

    if !has_global_hermes {
        if let Some(home) = target_registry::effective_home_dir() {
            let default_dir = home.join(".hermes").join("skills");
            push_unique(
                "global:hermes".to_string(),
                default_dir.to_string_lossy().to_string(),
            );
        }
    }

    candidates
}

fn merge_usage_entry(
    target: &mut HermesUsageSummary,
    source_id: &str,
    entry: &ParsedUsageEntry,
) {
    target.use_count = target.use_count.saturating_add(entry.use_count);
    target.view_count = target.view_count.saturating_add(entry.view_count);

    let is_newer = match (target.last_used_at_ms, entry.last_used_at_ms) {
        (Some(cur), Some(cand)) => cand > cur,
        (None, Some(_)) => true,
        (None, None) => target.last_used_at.is_none() && entry.last_used_at.is_some(),
        (Some(_), None) => false,
    };
    if is_newer {
        target.last_used_at = entry.last_used_at.clone();
        target.last_used_at_ms = entry.last_used_at_ms;
    }

    if !target.sources.iter().any(|s| s == source_id) {
        target.sources.push(source_id.to_string());
        target.sources.sort();
        target.profile_count = target.sources.len();
    }
}

/// Collect aggregated Hermes usage keyed by normalized lowercase leaf slug.
pub fn collect_hermes_usage_by_slug(store: &SkillStore) -> HashMap<String, HermesUsageSummary> {
    let mut aggregated: HashMap<String, HermesUsageSummary> = HashMap::new();
    for (source_id, skills_dir) in collect_hermes_candidate_dirs(store) {
        let Some(entries) = read_hermes_dir_usage(&skills_dir) else {
            continue;
        };
        for entry in entries {
            let summary = aggregated
                .entry(entry.leaf_slug.clone())
                .or_insert_with(|| HermesUsageSummary {
                    use_count: 0,
                    view_count: 0,
                    last_used_at: None,
                    last_used_at_ms: None,
                    profile_count: 0,
                    sources: Vec::new(),
                });
            merge_usage_entry(summary, &source_id, &entry);
        }
    }
    aggregated
}

/// Collect aggregated Hermes usage mapped to library `skill.id`s (`CODEX-W10-W1-7`).
///
/// Resolution priority for each `.usage.json` entry on a Hermes target:
/// 1. Exact deployment `(target_id, relative_path)` match on that Hermes target
///    (resolves nested `category/tool` and disambiguates duplicate slugs!).
/// 2. Unambiguous library folder-slug match (exactly 1 library skill has that leaf slug).
/// 3. Unambiguous library skill-name match (exactly 1 library skill has that name).
/// Ambiguous unqualified entries are skipped rather than double-attributed.
pub fn collect_hermes_usage_for_skills(
    store: &SkillStore,
    skills: &[SkillRecord],
) -> HashMap<String, HermesUsageSummary> {
    if skills.is_empty() {
        return HashMap::new();
    }

    // Index Hermes deployments by `(target_id, platform_relative_path) -> skill_id`.
    let mut deployed_rel_to_skill: HashMap<(String, String), String> = HashMap::new();
    if let Ok(projections) = store.list_all_skill_deployment_projections() {
        for proj in projections {
            if proj.agent_key != "hermes" {
                continue;
            }
            let rel_key = platform_relative_key(&proj.relative_path);
            if !rel_key.is_empty() {
                deployed_rel_to_skill
                    .entry((proj.target_id, rel_key))
                    .or_insert(proj.skill_id);
            }
        }
    }

    // Build uniqueness indices for unambiguous leaf-slug / name fallback.
    let mut folder_slug_owners: HashMap<String, Vec<String>> = HashMap::new();
    let mut name_owners: HashMap<String, Vec<String>> = HashMap::new();
    for skill in skills {
        let folder_slug =
            normalize_slug_key(&skill_identity::folder_slug_from_path(&skill.central_path, &skill.name));
        if !folder_slug.is_empty() {
            folder_slug_owners
                .entry(folder_slug)
                .or_default()
                .push(skill.id.clone());
        }
        let name_slug = normalize_slug_key(&skill.name);
        if !name_slug.is_empty() {
            name_owners
                .entry(name_slug)
                .or_default()
                .push(skill.id.clone());
        }
    }

    let mut by_skill_id: HashMap<String, HermesUsageSummary> = HashMap::new();
    for (source_id, skills_dir) in collect_hermes_candidate_dirs(store) {
        let Some(entries) = read_hermes_dir_usage(&skills_dir) else {
            continue;
        };
        for entry in entries {
            let rel_lookup = (source_id.clone(), platform_relative_key(&entry.norm_key));
            let matched_skill_id = deployed_rel_to_skill
                .get(&rel_lookup)
                .cloned()
                .or_else(|| {
                    folder_slug_owners
                        .get(&entry.leaf_slug)
                        .filter(|ids| ids.len() == 1)
                        .map(|ids| ids[0].clone())
                })
                .or_else(|| {
                    name_owners
                        .get(&entry.leaf_slug)
                        .filter(|ids| ids.len() == 1)
                        .map(|ids| ids[0].clone())
                });

            let Some(skill_id) = matched_skill_id else {
                continue;
            };

            let summary = by_skill_id
                .entry(skill_id)
                .or_insert_with(|| HermesUsageSummary {
                    use_count: 0,
                    view_count: 0,
                    last_used_at: None,
                    last_used_at_ms: None,
                    profile_count: 0,
                    sources: Vec::new(),
                });
            merge_usage_entry(summary, &source_id, &entry);
        }
    }

    by_skill_id
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::central_repo;
    use crate::core::target_registry::{DeploymentRecord, DeploymentTargetRecord};
    use std::fs;
    use std::sync::MutexGuard;
    use tempfile::{tempdir, TempDir};

    struct TestEnv {
        _lock: MutexGuard<'static, ()>,
        _tmp: TempDir,
        home: PathBuf,
        store: SkillStore,
    }

    impl Drop for TestEnv {
        fn drop(&mut self) {
            central_repo::set_test_base_dir_override(None);
            central_repo::set_test_home_dir_override(None);
            clear_cache_for_tests();
        }
    }

    fn test_env() -> TestEnv {
        let lock = central_repo::test_base_dir_lock();
        clear_cache_for_tests();
        let tmp = tempdir().unwrap();
        let base = tmp.path().join("repo");
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        central_repo::set_test_base_dir_override(Some(base.clone()));
        central_repo::set_test_home_dir_override(Some(home.clone()));
        fs::create_dir_all(central_repo::skills_dir()).unwrap();
        let store = SkillStore::new(&base.join("test.db")).unwrap();
        TestEnv {
            _lock: lock,
            _tmp: tmp,
            home,
            store,
        }
    }

    fn create_dir_link_for_test(target: &Path, link: &Path) {
        #[cfg(windows)]
        {
            junction::create(target, link).unwrap();
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).unwrap();
        }
    }

    fn insert_hermes_target(store: &SkillStore, id: &str, kind: TargetKind, skills_dir: &Path) {
        let now = Utc::now().timestamp_millis();
        store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: id.to_string(),
                kind,
                agent_key: "hermes".to_string(),
                instance_key: (kind == TargetKind::AgentInstance)
                    .then(|| id.trim_start_matches("instance:hermes:").to_string()),
                project_id: None,
                display_name: id.to_string(),
                skills_dir: skills_dir.to_string_lossy().to_string(),
                disabled_dir: None,
                recursive_scan: true,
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

    fn make_skill(id: &str, name: &str, folder_slug: &str) -> SkillRecord {
        SkillRecord {
            id: id.to_string(),
            name: name.to_string(),
            description: None,
            source_type: "git".to_string(),
            source_ref: Some("https://github.com/acme/repo.git".to_string()),
            source_ref_resolved: None,
            source_subpath: None,
            source_branch: None,
            source_revision: None,
            remote_revision: None,
            central_path: central_repo::skills_dir()
                .join(folder_slug)
                .to_string_lossy()
                .to_string(),
            content_hash: None,
            enabled: true,
            created_at: 0,
            updated_at: 0,
            status: "ok".to_string(),
            update_status: "up_to_date".to_string(),
            last_checked_at: None,
            last_check_error: None,
        }
    }

    #[test]
    fn aggregates_usage_across_multiple_hermes_profiles_and_tolerates_malformed_json() {
        let env = test_env();
        let default_dir = env.home.join(".hermes").join("skills");
        let profile_dir = env.home.join(".hermes").join("profiles").join("dev").join("skills");
        let broken_dir = env.home.join(".hermes").join("profiles").join("broken").join("skills");
        fs::create_dir_all(&default_dir).unwrap();
        fs::create_dir_all(&profile_dir).unwrap();
        fs::create_dir_all(&broken_dir).unwrap();

        fs::write(
            default_dir.join(".usage.json"),
            r#"{
                "systematic-debugging": {
                    "use_count": 10,
                    "view_count": 12,
                    "last_used_at": "2026-07-18T18:46:10.674070+00:00"
                }
            }"#,
        )
        .unwrap();
        fs::write(
            profile_dir.join(".usage.json"),
            r#"{
                "software-development/systematic-debugging": {
                    "use_count": 5,
                    "view_count": 7,
                    "last_used_at": "2026-09-05T19:16:48.913142+00:00"
                },
                "only-in-dev": {
                    "use_count": 2,
                    "view_count": 3,
                    "last_used_at": null
                }
            }"#,
        )
        .unwrap();
        fs::write(broken_dir.join(".usage.json"), "{ invalid json").unwrap();

        insert_hermes_target(&env.store, "global:hermes", TargetKind::GlobalAgent, &default_dir);
        insert_hermes_target(
            &env.store,
            "instance:hermes:profile:dev",
            TargetKind::AgentInstance,
            &profile_dir,
        );
        insert_hermes_target(
            &env.store,
            "instance:hermes:profile:broken",
            TargetKind::AgentInstance,
            &broken_dir,
        );

        let by_slug = collect_hermes_usage_by_slug(&env.store);
        let dbg = by_slug.get("systematic-debugging").unwrap();
        assert_eq!(dbg.use_count, 15);
        assert_eq!(dbg.view_count, 19);
        assert_eq!(
            dbg.last_used_at.as_deref(),
            Some("2026-09-05T19:16:48.913142+00:00")
        );
        assert_eq!(dbg.profile_count, 2);
        assert_eq!(
            dbg.sources,
            vec![
                "global:hermes".to_string(),
                "instance:hermes:profile:dev".to_string()
            ]
        );
        assert_eq!(by_slug.get("only-in-dev").unwrap().use_count, 2);
    }

    #[test]
    fn skips_direct_and_aliased_offline_roots_with_zero_filesystem_probes() {
        let env = test_env();
        let offline_dir = env.home.join("stopped-wsl-hermes");
        fs::create_dir_all(&offline_dir).unwrap();
        fs::write(
            offline_dir.join(".usage.json"),
            r#"{"secret-skill":{"use_count":99,"view_count":99}}"#,
        )
        .unwrap();

        let alias_dir = env.home.join("aliased-hermes-link");
        create_dir_link_for_test(&offline_dir, &alias_dir);

        insert_hermes_target(
            &env.store,
            "instance:hermes:wsl:stopped",
            TargetKind::AgentInstance,
            &offline_dir,
        );
        insert_hermes_target(
            &env.store,
            "instance:hermes:profile:aliased",
            TargetKind::AgentInstance,
            &alias_dir,
        );

        let _offline_guard = skill_identity::OfflineRootGuard::new(vec![offline_dir.clone()]);
        let fs_log = skill_identity::FsAccessLogGuard::start();
        let by_slug = collect_hermes_usage_by_slug(&env.store);
        assert!(!by_slug.contains_key("secret-skill"));

        let canonical_offline = dunce::canonicalize(&offline_dir)
            .unwrap_or_else(|_| offline_dir.clone())
            .to_string_lossy()
            .to_ascii_lowercase();
        for probed in fs_log.snapshot() {
            let p = probed.to_string_lossy().to_ascii_lowercase();
            assert!(
                !p.starts_with(&canonical_offline),
                "usage_signals must never probe inside offline root; probed: {}",
                probed.display()
            );
        }
    }

    #[test]
    fn nested_keys_and_ambiguous_slug_protection_attribute_accurately() {
        let env = test_env();
        let hermes_dir = env.home.join(".hermes").join("skills");
        fs::create_dir_all(&hermes_dir).unwrap();
        insert_hermes_target(&env.store, "global:hermes", TargetKind::GlobalAgent, &hermes_dir);

        // Unique nested skill `creative/ascii-video` -> matches library skill `s-ascii`.
        let s_ascii = make_skill("s-ascii", "ascii-video", "ascii-video");
        // Colliding library skills sharing name `"tool"` (different folders `tool-a`, `tool-b`).
        let s_tool_a = make_skill("s-tool-a", "tool", "tool-a");
        let s_tool_b = make_skill("s-tool-b", "tool", "tool-b");
        for s in [&s_ascii, &s_tool_a, &s_tool_b] {
            env.store.insert_skill(s).unwrap();
        }
        // Only `s-tool-a` is deployed at `creative/tool`; `tool` alone is ambiguous!
        env.store
            .upsert_deployment(&DeploymentRecord {
                id: "dep-tool-a".to_string(),
                skill_id: "s-tool-a".to_string(),
                target_id: "global:hermes".to_string(),
                relative_path: "creative/tool".to_string(),
                target_path: hermes_dir.join("creative/tool").to_string_lossy().to_string(),
                mode: "symlink".to_string(),
                enabled: true,
                status: "ok".to_string(),
                synced_at: Some(1),
                last_error: None,
                source_hash: None,
                deployed_tree_oid: None,
            })
            .unwrap();

        fs::write(
            hermes_dir.join(".usage.json"),
            r#"{
                "creative/ascii-video": { "use_count": 7, "view_count": 9 },
                "creative/tool": { "use_count": 4, "view_count": 5 },
                "tool": { "use_count": 99, "view_count": 99 }
            }"#,
        )
        .unwrap();

        let skills = vec![s_ascii, s_tool_a, s_tool_b];
        let by_skill = collect_hermes_usage_for_skills(&env.store, &skills);
        assert_eq!(by_skill.get("s-ascii").unwrap().use_count, 7);
        // `creative/tool` attributed directly via deployment relative_path to s-tool-a.
        assert_eq!(by_skill.get("s-tool-a").unwrap().use_count, 4);
        // Unqualified `"tool"` is ambiguous across s-tool-a/s-tool-b so neither gets 99.
        assert!(!by_skill.contains_key("s-tool-b"));
    }

    #[test]
    fn cache_evicts_on_deletion_truncation_and_parse_failure() {
        let env = test_env();
        let dir = env.home.join(".hermes").join("skills");
        fs::create_dir_all(&dir).unwrap();
        let usage = dir.join(".usage.json");

        // 1. Initial read populates cache.
        fs::write(&usage, r#"{"alpha":{"use_count":10,"view_count":10}}"#).unwrap();
        assert_eq!(
            collect_hermes_usage_by_slug(&env.store)
                .get("alpha")
                .unwrap()
                .use_count,
            10
        );

        // 2. Delete file -> cache evicted, returns empty.
        fs::remove_file(&usage).unwrap();
        assert!(collect_hermes_usage_by_slug(&env.store).is_empty());

        // 3. Restore same-length content with different count -> must NOT return stale 10.
        fs::write(&usage, r#"{"alpha":{"use_count":25,"view_count":25}}"#).unwrap();
        assert_eq!(
            collect_hermes_usage_by_slug(&env.store)
                .get("alpha")
                .unwrap()
                .use_count,
            25
        );

        // 4. Corrupt JSON -> evicts cache and returns empty.
        fs::write(&usage, "{ broken").unwrap();
        assert!(collect_hermes_usage_by_slug(&env.store).is_empty());

        // 5. Truncate to empty valid object -> returns empty.
        fs::write(&usage, "{}").unwrap();
        assert!(collect_hermes_usage_by_slug(&env.store).is_empty());
    }

    #[test]
    fn cache_detects_atomic_replacement_without_absence_and_equal_size_preserved_mtime_edit() {
        let env = test_env();
        let dir = env.home.join(".hermes").join("skills");
        fs::create_dir_all(&dir).unwrap();
        let usage = dir.join(".usage.json");

        // 1. Seed initial ledger and populate cache.
        let payload_v1 = r#"{"alpha":{"use_count":11,"view_count":11}}"#;
        let payload_v2 = r#"{"alpha":{"use_count":22,"view_count":22}}"#;
        let payload_v3 = r#"{"alpha":{"use_count":33,"view_count":33}}"#;
        assert_eq!(payload_v1.len(), payload_v2.len());
        assert_eq!(payload_v2.len(), payload_v3.len());

        fs::write(&usage, payload_v1).unwrap();
        let orig_mtime = fs::metadata(&usage).unwrap().modified().unwrap();
        assert_eq!(
            collect_hermes_usage_by_slug(&env.store)
                .get("alpha")
                .unwrap()
                .use_count,
            11
        );

        // 2. Atomic replacement via temp file + rename with NO intermediate missing-file read.
        let tmp_usage = dir.join(".usage.json.tmp");
        fs::write(&tmp_usage, payload_v2).unwrap();
        fs::File::options()
            .write(true)
            .open(&tmp_usage)
            .unwrap()
            .set_modified(orig_mtime)
            .unwrap();
        fs::rename(&tmp_usage, &usage).unwrap();
        assert_eq!(
            collect_hermes_usage_by_slug(&env.store)
                .get("alpha")
                .unwrap()
                .use_count,
            22
        );

        // 3. In-place equal-byte-length overwrite preserving the exact mtime and inode/file-index.
        {
            use std::io::{Seek, SeekFrom, Write};
            let mut f = fs::File::options().write(true).open(&usage).unwrap();
            f.seek(SeekFrom::Start(0)).unwrap();
            f.write_all(payload_v3.as_bytes()).unwrap();
            f.sync_all().unwrap();
            f.set_modified(orig_mtime).unwrap();
        }
        assert_eq!(
            collect_hermes_usage_by_slug(&env.store)
                .get("alpha")
                .unwrap()
                .use_count,
            33
        );
    }

    #[test]
    fn extreme_numeric_timestamps_do_not_panic_and_preserve_sibling_entries() {
        let env = test_env();
        let dir = env.home.join(".hermes").join("skills");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join(".usage.json"),
            format!(
                r#"{{
                    "min-ts": {{ "use_count": 3, "view_count": 4, "last_used_at": {} }},
                    "max-ts": {{ "use_count": 2, "view_count": 2, "last_used_at": {} }},
                    "neg-ts": {{ "use_count": 1, "view_count": 1, "last_used_at": -500 }},
                    "good-sec": {{ "use_count": 8, "view_count": 9, "last_used_at": 1760000000 }}
                }}"#,
                i64::MIN,
                i64::MAX
            ),
        )
        .unwrap();

        let by_slug = collect_hermes_usage_by_slug(&env.store);
        assert_eq!(by_slug.get("min-ts").unwrap().use_count, 3);
        assert_eq!(by_slug.get("min-ts").unwrap().last_used_at, None);
        assert_eq!(by_slug.get("min-ts").unwrap().last_used_at_ms, None);
        assert_eq!(by_slug.get("max-ts").unwrap().last_used_at, None);
        assert_eq!(by_slug.get("neg-ts").unwrap().last_used_at, None);
        assert_eq!(by_slug.get("good-sec").unwrap().use_count, 8);
        assert_eq!(
            by_slug.get("good-sec").unwrap().last_used_at_ms,
            Some(1_760_000_000_000)
        );
    }

    #[test]
    fn skips_oversized_usage_files_without_failing() {
        let env = test_env();
        let dir = env.home.join(".hermes").join("skills");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join(".usage.json"),
            vec![b' '; (MAX_USAGE_FILE_BYTES as usize) + 1],
        )
        .unwrap();

        let by_slug = collect_hermes_usage_by_slug(&env.store);
        assert!(by_slug.is_empty());
    }
}
