//! Strictly read-only, non-waking reader for Hermes Agent `.usage.json` files (`F19`).
//!
//! Safety guarantees:
//! 1. Always checks `skill_identity::is_offline_or_stopped_wsl_path(&skills_dir)`
//!    BEFORE any `symlink_metadata()` / `File::open()` call, ensuring zero OS
//!    probes touch stopped WSL distributions.
//! 2. Never opens Hermes `state.db` and never acquires `.usage.json.lock`.
//! 3. Verifies regular-file metadata and enforces a 4 MiB ceiling before reading
//!    bytes; missing, unreadable, or malformed files are logged and skipped so
//!    library queries never fail.
//! 4. Caches parsed files in memory by `(path, modified, len)` so repeated reads
//!    complete in under 1 ms.

use chrono::{DateTime, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

use super::skill_identity;
use super::skill_store::{SkillRecord, SkillStore};
use super::target_registry::{self, TargetKind};

/// Maximum bytes read from a single `.usage.json` file.
const MAX_USAGE_FILE_BYTES: u64 = 4 * 1024 * 1024;
const USAGE_FILE_NAME: &str = ".usage.json";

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
    use_count: u64,
    view_count: u64,
    last_used_at: Option<String>,
    last_used_at_ms: Option<i64>,
}

#[derive(Debug, Clone)]
struct CachedUsageFile {
    modified: Option<SystemTime>,
    len: u64,
    entries: HashMap<String, ParsedUsageEntry>,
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

fn normalize_slug_key(slug: &str) -> String {
    slug.trim().to_ascii_lowercase()
}

fn parse_u64_field(obj: &serde_json::Map<String, Value>, key: &str) -> u64 {
    match obj.get(key) {
        Some(Value::Number(n)) => n
            .as_u64()
            .or_else(|| n.as_f64().filter(|f| *f >= 0.0).map(|f| f as u64))
            .unwrap_or(0),
        _ => 0,
    }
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
            let ms = DateTime::parse_from_rfc3339(trimmed)
                .ok()
                .map(|dt| dt.timestamp_millis());
            (Some(trimmed.to_string()), ms)
        }
        Some(Value::Number(n)) => {
            let Some(val) = n.as_i64() else {
                return (None, None);
            };
            // Heuristic: values >= 10^12 are epoch milliseconds; smaller positive values are epoch seconds.
            let ms = if val.abs() >= 1_000_000_000_000 {
                val
            } else {
                val.saturating_mul(1000)
            };
            let iso = Utc.timestamp_millis_opt(ms).single().map(|dt| dt.to_rfc3339());
            (iso, Some(ms))
        }
        _ => (None, None),
    }
}

fn parse_usage_json_bytes(bytes: &[u8]) -> Result<HashMap<String, ParsedUsageEntry>, String> {
    let root: Value = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    let Some(map) = root.as_object() else {
        return Err("root JSON value is not an object".to_string());
    };

    let mut entries = HashMap::with_capacity(map.len());
    for (raw_slug, val) in map {
        let Some(obj) = val.as_object() else {
            continue;
        };
        let key = normalize_slug_key(raw_slug);
        if key.is_empty() {
            continue;
        }
        let use_count = parse_u64_field(obj, "use_count");
        let view_count = parse_u64_field(obj, "view_count");
        let (last_used_at, last_used_at_ms) = parse_timestamp_field(obj, "last_used_at");

        entries.insert(
            key,
            ParsedUsageEntry {
                use_count,
                view_count,
                last_used_at,
                last_used_at_ms,
            },
        );
    }
    Ok(entries)
}

/// Read one Hermes skills directory's `.usage.json` strictly read-only and
/// non-waking, reusing the in-memory `(path, mtime, len)` cache.
fn read_hermes_dir_usage(skills_dir: &str) -> Option<HashMap<String, ParsedUsageEntry>> {
    let trimmed = skills_dir.trim();
    if trimmed.is_empty() {
        return None;
    }

    // Hard safety invariant: NEVER probe offline or stopped WSL paths.
    if let Some(reason) = skill_identity::is_offline_or_stopped_wsl_path(trimmed) {
        log::debug!("usage_signals: skipping offline/stopped path {trimmed:?}: {reason}");
        return None;
    }

    let usage_path = Path::new(trimmed).join(USAGE_FILE_NAME);
    let meta = match fs::symlink_metadata(&usage_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return None,
        Err(err) => {
            log::debug!("usage_signals: could not stat {}: {err}", usage_path.display());
            return None;
        }
    };

    if meta.file_type().is_symlink() || !meta.is_file() {
        log::debug!(
            "usage_signals: skipping non-regular usage file {}",
            usage_path.display()
        );
        return None;
    }

    let len = meta.len();
    if len > MAX_USAGE_FILE_BYTES {
        log::warn!(
            "usage_signals: skipping oversized usage file {} ({len} bytes > {MAX_USAGE_FILE_BYTES})",
            usage_path.display()
        );
        return None;
    }

    let modified = meta.modified().ok();
    if let Ok(cache) = usage_cache().lock() {
        if let Some(cached) = cache.get(&usage_path) {
            if cached.len == len && cached.modified == modified {
                return Some(cached.entries.clone());
            }
        }
    }

    let bytes = match fs::read(&usage_path) {
        Ok(bytes) => bytes,
        Err(err) => {
            log::debug!("usage_signals: could not read {}: {err}", usage_path.display());
            return None;
        }
    };

    match parse_usage_json_bytes(&bytes) {
        Ok(entries) => {
            if let Ok(mut cache) = usage_cache().lock() {
                cache.insert(
                    usage_path,
                    CachedUsageFile {
                        modified,
                        len,
                        entries: entries.clone(),
                    },
                );
            }
            Some(entries)
        }
        Err(err) => {
            log::warn!(
                "usage_signals: ignoring malformed {}: {err}",
                usage_path.display()
            );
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
        let dedup_key = trimmed.replace('\\', "/").trim_end_matches('/').to_ascii_lowercase();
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

/// Collect aggregated Hermes usage keyed by normalized lowercase skill slug.
pub fn collect_hermes_usage_by_slug(store: &SkillStore) -> HashMap<String, HermesUsageSummary> {
    let mut aggregated: HashMap<String, HermesUsageSummary> = HashMap::new();
    for (source_id, skills_dir) in collect_hermes_candidate_dirs(store) {
        let Some(entries) = read_hermes_dir_usage(&skills_dir) else {
            continue;
        };
        for (slug, entry) in entries {
            let summary = aggregated.entry(slug).or_insert_with(|| HermesUsageSummary {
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

/// Collect aggregated Hermes usage mapped to library `skill.id`s.
/// Matches by library folder slug first, falling back to normalized `skill.name`.
pub fn collect_hermes_usage_for_skills(
    store: &SkillStore,
    skills: &[SkillRecord],
) -> HashMap<String, HermesUsageSummary> {
    let by_slug = collect_hermes_usage_by_slug(store);
    if by_slug.is_empty() {
        return HashMap::new();
    }

    let mut by_skill_id = HashMap::new();
    for skill in skills {
        let folder_slug =
            normalize_slug_key(&skill_identity::folder_slug_from_path(&skill.central_path, &skill.name));
        let name_slug = normalize_slug_key(&skill.name);
        if let Some(usage) = by_slug.get(&folder_slug).or_else(|| by_slug.get(&name_slug)) {
            by_skill_id.insert(skill.id.clone(), usage.clone());
        }
    }
    by_skill_id
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::central_repo;
    use crate::core::target_registry::DeploymentTargetRecord;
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
                "systematic-debugging": {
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
    fn skips_offline_or_stopped_paths_with_zero_filesystem_probes() {
        let env = test_env();
        let offline_dir = env.home.join("stopped-wsl-hermes");
        fs::create_dir_all(&offline_dir).unwrap();
        fs::write(
            offline_dir.join(".usage.json"),
            r#"{"secret-skill":{"use_count":99,"view_count":99}}"#,
        )
        .unwrap();
        insert_hermes_target(
            &env.store,
            "instance:hermes:wsl:stopped",
            TargetKind::AgentInstance,
            &offline_dir,
        );

        let _guard = skill_identity::OfflineRootGuard::new(vec![offline_dir.clone()]);
        let by_slug = collect_hermes_usage_by_slug(&env.store);
        assert!(!by_slug.contains_key("secret-skill"));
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
