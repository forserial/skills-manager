//! Opt-in, strictly non-waking discovery of coding-agent skill directories
//! inside currently running WSL distributions (`B-6` / `F16`).
//!
//! Never starts dormant WSL distributions: production calls enumerate running
//! distros via `hermes_profiles::running_wsl_distros()` (`wsl.exe -l --running -q`)
//! and inspect only those roots, skipping Docker infrastructure distros and any
//! path already registered as a `GlobalAgent` custom tool.

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::core::error::AppError;
use crate::core::skill_store::SkillStore;
use crate::core::target_registry::hermes_profiles;
use crate::core::target_registry::{self, DeploymentTargetRecord, TargetKind};

const INFRA_WSL_DISTROS: &[&str] = &["docker-desktop", "docker-desktop-data"];

struct WslAgentRootSpec {
    rel_segments: &'static [&'static str],
    agent_key: &'static str,
    display_label: &'static str,
    recursive_scan: bool,
}

const KNOWN_WSL_AGENT_ROOTS: &[WslAgentRootSpec] = &[
    WslAgentRootSpec {
        rel_segments: &[".hermes", "skills"],
        agent_key: "hermes",
        display_label: "Hermes",
        recursive_scan: true,
    },
    WslAgentRootSpec {
        rel_segments: &[".claude", "skills"],
        agent_key: "claude_code",
        display_label: "Claude Code",
        recursive_scan: false,
    },
    WslAgentRootSpec {
        rel_segments: &[".codex", "skills"],
        agent_key: "codex",
        display_label: "Codex",
        recursive_scan: true,
    },
    WslAgentRootSpec {
        rel_segments: &[".gemini", "skills"],
        agent_key: "gemini_cli",
        display_label: "Gemini CLI",
        recursive_scan: false,
    },
    WslAgentRootSpec {
        rel_segments: &[".agents", "skills"],
        agent_key: "agents_shared",
        display_label: "Shared (~/.agents/skills)",
        recursive_scan: false,
    },
    WslAgentRootSpec {
        rel_segments: &[".freehand", "skills"],
        agent_key: "freehand",
        display_label: "Freehand",
        recursive_scan: false,
    },
    WslAgentRootSpec {
        rel_segments: &[".config", "opencode", "skills"],
        agent_key: "opencode",
        display_label: "OpenCode",
        recursive_scan: false,
    },
];

/// Options controlling a running-WSL discovery pass.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WslDiscoveryOptions {
    /// When `true`, inspects running distros and returns the full discovery
    /// report without writing any rows to SQLite.
    pub dry_run: bool,
}

/// One discovered WSL agent or Hermes profile target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WslDiscoveredTargetDto {
    pub target: DeploymentTargetRecord,
    pub distro: String,
    pub linux_user: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile_name: Option<String>,
    /// `"created"`, `"updated"`, `"would_create"`, or `"would_update"`.
    pub status: String,
}

/// One candidate WSL skill root intentionally skipped during discovery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WslSkippedTargetDto {
    pub distro: String,
    pub linux_user: String,
    pub agent_key: String,
    pub skills_dir: String,
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub existing_target_id: Option<String>,
}

/// Summary report returned by `discover_running_wsl_targets`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WslDiscoveryReportDto {
    pub dry_run: bool,
    pub running_distros: Vec<String>,
    pub skipped_infra_distros: Vec<String>,
    pub discovered: Vec<WslDiscoveredTargetDto>,
    pub skipped_existing: Vec<WslSkippedTargetDto>,
}

/// True for WSL infrastructure distributions (such as Docker Desktop) that
/// should never be probed for user agent skill directories.
pub fn is_infra_wsl_distro(distro: &str) -> bool {
    let trimmed = distro.trim();
    INFRA_WSL_DISTROS
        .iter()
        .any(|infra| trimmed.eq_ignore_ascii_case(infra))
}

/// Opt-in, strictly non-waking probe discovering coding-agent skill roots
/// inside all currently running WSL distributions.
///
/// On non-Windows hosts this returns an empty report without spawning external
/// commands.
pub fn discover_running_wsl_targets(
    store: &SkillStore,
    opts: WslDiscoveryOptions,
) -> Result<WslDiscoveryReportDto, AppError> {
    let running = hermes_profiles::running_wsl_distros();
    discover_wsl_targets_with_provider(
        store,
        &running,
        |distro| PathBuf::from(format!(r"\\wsl.localhost\{distro}")),
        opts,
    )
}

/// Injectable-provider discovery entrypoint used by both `discover_running_wsl_targets`
/// and cross-platform unit tests (Windows, macOS, Linux) with synthetic distro roots.
pub fn discover_wsl_targets_with_provider<F>(
    store: &SkillStore,
    running_distros: &[String],
    distro_root_resolver: F,
    opts: WslDiscoveryOptions,
) -> Result<WslDiscoveryReportDto, AppError>
where
    F: Fn(&str) -> PathBuf,
{
    let mut probed_distros = Vec::new();
    let mut skipped_infra_distros = Vec::new();
    let mut seen_distros = HashSet::new();

    for raw_distro in running_distros {
        let distro = raw_distro.trim();
        if distro.is_empty() {
            continue;
        }
        let distro_key = distro.to_ascii_lowercase();
        if !seen_distros.insert(distro_key) {
            continue;
        }
        if is_infra_wsl_distro(distro) {
            skipped_infra_distros.push(distro.to_string());
        } else {
            probed_distros.push(distro.to_string());
        }
    }

    let existing_targets = store.list_deployment_targets().map_err(AppError::db)?;
    let mut global_by_norm_dir: HashMap<String, String> = HashMap::new();
    let mut existing_by_id: HashMap<String, DeploymentTargetRecord> = HashMap::new();

    for target in existing_targets {
        if target.kind == TargetKind::GlobalAgent {
            let norm = target_registry::normalize_platform_dir_key(&target.skills_dir);
            if !norm.is_empty() {
                global_by_norm_dir
                    .entry(norm)
                    .or_insert_with(|| target.id.clone());
            }
            if !target_registry::is_wsl_unc_path(&target.skills_dir) {
                if let Ok(canon) = dunce::canonicalize(&target.skills_dir) {
                    let canon_norm =
                        target_registry::normalize_platform_dir_key(&canon.to_string_lossy());
                    if !canon_norm.is_empty() {
                        global_by_norm_dir
                            .entry(canon_norm)
                            .or_insert_with(|| target.id.clone());
                    }
                }
            }
        }
        existing_by_id.insert(target.id.clone(), target);
    }

    let now = chrono::Utc::now().timestamp_millis();
    let mut discovered = Vec::new();
    let mut skipped_existing = Vec::new();
    let mut seen_candidate_dirs: HashSet<String> = HashSet::new();

    for distro in &probed_distros {
        let distro_root = distro_root_resolver(distro);
        let Ok(canon_distro_root) = dunce::canonicalize(&distro_root) else {
            continue;
        };
        if !canon_distro_root.is_dir() {
            continue;
        }

        let user_homes = collect_distro_user_homes(&distro_root, &canon_distro_root);
        for (linux_user, user_home) in user_homes {
            let candidates =
                collect_user_agent_candidates(distro, &linux_user, &user_home, &canon_distro_root, now);

            for candidate in candidates {
                let norm_raw =
                    target_registry::normalize_platform_dir_key(&candidate.record.skills_dir);
                let norm_canon = candidate
                    .canon_skills_dir
                    .as_ref()
                    .map(|p| target_registry::normalize_platform_dir_key(&p.to_string_lossy()))
                    .unwrap_or_default();

                let global_match = global_by_norm_dir
                    .get(&norm_raw)
                    .or_else(|| global_by_norm_dir.get(&norm_canon))
                    .cloned();
                if let Some(existing_id) = global_match {
                    skipped_existing.push(WslSkippedTargetDto {
                        distro: distro.clone(),
                        linux_user: linux_user.clone(),
                        agent_key: candidate.record.agent_key.clone(),
                        skills_dir: candidate.record.skills_dir.clone(),
                        reason: "already_registered_as_global_agent".to_string(),
                        existing_target_id: Some(existing_id),
                    });
                    continue;
                }

                let dedup_key = if norm_canon.is_empty() {
                    norm_raw.clone()
                } else {
                    norm_canon
                };
                if !dedup_key.is_empty() && !seen_candidate_dirs.insert(dedup_key) {
                    continue;
                }

                let existing = existing_by_id.get(&candidate.record.id);
                let (saved_target, status) = if opts.dry_run {
                    match existing {
                        Some(prev) => {
                            let mut preview = prev.clone();
                            preview.display_name = candidate.record.display_name.clone();
                            preview.skills_dir = candidate.record.skills_dir.clone();
                            preview.recursive_scan = candidate.record.recursive_scan;
                            preview.updated_at = now;
                            (preview, "would_update".to_string())
                        }
                        None => (candidate.record.clone(), "would_create".to_string()),
                    }
                } else {
                    let saved = store
                        .upsert_discovered_target_preserving_prefs(&candidate.record)
                        .map_err(AppError::db)?;
                    let status = if existing.is_some() {
                        "updated"
                    } else {
                        "created"
                    };
                    (saved, status.to_string())
                };

                discovered.push(WslDiscoveredTargetDto {
                    target: saved_target,
                    distro: distro.clone(),
                    linux_user: linux_user.clone(),
                    profile_name: candidate.profile_name,
                    status,
                });
            }
        }
    }

    Ok(WslDiscoveryReportDto {
        dry_run: opts.dry_run,
        running_distros: probed_distros,
        skipped_infra_distros,
        discovered,
        skipped_existing,
    })
}

struct DiscoveredCandidate {
    record: DeploymentTargetRecord,
    canon_skills_dir: Option<PathBuf>,
    profile_name: Option<String>,
}

/// Resolve `path` as an existing directory strictly contained inside
/// `canon_distro_root` (rejecting symlinks that escape the distro root).
fn verified_contained_dir(path: &Path, canon_distro_root: &Path) -> Option<PathBuf> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_dir() && !meta.file_type().is_symlink() {
        return None;
    }
    let canon = dunce::canonicalize(path).ok()?;
    if !canon.is_dir() || !canon.starts_with(canon_distro_root) || canon == canon_distro_root {
        return None;
    }
    Some(canon)
}

/// Enumerate one level of Linux user directories under `<distro_root>/home/*`
/// plus `<distro_root>/root` when accessible and contained within the distro.
fn collect_distro_user_homes(
    distro_root: &Path,
    canon_distro_root: &Path,
) -> Vec<(String, PathBuf)> {
    let mut users = Vec::new();

    let home_dir = distro_root.join("home");
    if verified_contained_dir(&home_dir, canon_distro_root).is_some() {
        if let Ok(entries) = std::fs::read_dir(&home_dir) {
            for entry in entries.flatten() {
                let user_name = entry.file_name().to_string_lossy().to_string();
                if user_name.is_empty() || user_name.starts_with('.') {
                    continue;
                }
                let path = entry.path();
                if verified_contained_dir(&path, canon_distro_root).is_some() {
                    users.push((user_name, path));
                }
            }
        }
    }

    let root_home = distro_root.join("root");
    if verified_contained_dir(&root_home, canon_distro_root).is_some() {
        users.push(("root".to_string(), root_home));
    }

    users.sort_by(|a, b| a.0.cmp(&b.0));
    users
}

fn collect_user_agent_candidates(
    distro: &str,
    linux_user: &str,
    user_home: &Path,
    canon_distro_root: &Path,
    now: i64,
) -> Vec<DiscoveredCandidate> {
    let mut out = Vec::new();

    for spec in KNOWN_WSL_AGENT_ROOTS {
        let mut candidate_path = user_home.to_path_buf();
        for seg in spec.rel_segments {
            candidate_path.push(seg);
        }

        let Some(canon_dir) = verified_contained_dir(&candidate_path, canon_distro_root) else {
            continue;
        };

        let instance_key = format!("wsl:{distro}:{linux_user}");
        let id = target_registry::agent_instance_target_id(spec.agent_key, &instance_key);
        let display_name = format!("{} (WSL {distro}:{linux_user})", spec.display_label);

        out.push(DiscoveredCandidate {
            record: DeploymentTargetRecord {
                id,
                kind: TargetKind::AgentInstance,
                agent_key: spec.agent_key.to_string(),
                instance_key: Some(instance_key),
                project_id: None,
                display_name,
                skills_dir: candidate_path.to_string_lossy().to_string(),
                disabled_dir: None,
                recursive_scan: spec.recursive_scan,
                sync_mode_override: Some("copy".to_string()),
                auto_link_identical: false,
                discovery_source: "wsl_probe".to_string(),
                enabled: true,
                hidden: false,
                created_at: now,
                updated_at: now,
            },
            canon_skills_dir: Some(canon_dir),
            profile_name: None,
        });
    }

    // Discover named Hermes profiles under `<user_home>/.hermes/profiles/<profile>/skills`.
    let hermes_root = user_home.join(".hermes");
    if verified_contained_dir(&hermes_root, canon_distro_root).is_some() {
        if let Ok(profiles) = hermes_profiles::discover_hermes_profiles_in_root(&hermes_root) {
            for profile in profiles {
                let Some(canon_skills) =
                    verified_contained_dir(&profile.skills_dir, canon_distro_root)
                else {
                    continue;
                };
                let instance_key = format!("wsl:{distro}:{linux_user}:{}", profile.name);
                let id = target_registry::agent_instance_target_id("hermes", &instance_key);
                let profile_label = profile
                    .display_name
                    .strip_prefix("Hermes (")
                    .and_then(|s| s.strip_suffix(')'))
                    .unwrap_or(&profile.name);
                let display_name = format!("Hermes ({profile_label} · WSL {distro}:{linux_user})");

                out.push(DiscoveredCandidate {
                    record: DeploymentTargetRecord {
                        id,
                        kind: TargetKind::AgentInstance,
                        agent_key: "hermes".to_string(),
                        instance_key: Some(instance_key),
                        project_id: None,
                        display_name,
                        skills_dir: profile.skills_dir.to_string_lossy().to_string(),
                        disabled_dir: None,
                        recursive_scan: true,
                        sync_mode_override: Some("copy".to_string()),
                        auto_link_identical: false,
                        discovery_source: "wsl_probe".to_string(),
                        enabled: true,
                        hidden: profile.hidden,
                        created_at: now,
                        updated_at: now,
                    },
                    canon_skills_dir: Some(canon_skills),
                    profile_name: Some(profile.name),
                });
            }
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::central_repo;
    use std::fs;

    fn mk(path: &Path) {
        fs::create_dir_all(path).unwrap();
    }

    #[test]
    fn discovers_multi_distro_agents_profiles_filters_infra_dedups_global_and_preserves_prefs() {
        let scratch = central_repo::Scratch::new();
        let store = SkillStore::new(&scratch.path().join("db.sqlite")).unwrap();

        let wsl_sim = scratch.path().join("wsl-sim");

        // Running distro #1: openclaw -> hermes default + named profile + claude + codex + opencode
        let openclaw_home = wsl_sim.join("openclaw").join("home").join("openclaw");
        mk(&openclaw_home.join(".hermes").join("skills"));
        let dev_profile = openclaw_home.join(".hermes").join("profiles").join("acumatica-dev");
        mk(&dev_profile.join("skills"));
        fs::write(
            dev_profile.join("profile.yaml"),
            "display_name: Acumatica Dev\n",
        )
        .unwrap();
        mk(&openclaw_home.join(".claude").join("skills"));
        mk(&openclaw_home.join(".codex").join("skills"));
        mk(&openclaw_home.join(".config").join("opencode").join("skills"));

        // Running distro #2: freehand -> .freehand/skills (already registered as global:freehand!) + .agents/skills
        let freehand_home = wsl_sim.join("freehand").join("home").join("freehand");
        let freehand_skills = freehand_home.join(".freehand").join("skills");
        mk(&freehand_skills);
        mk(&freehand_home.join(".agents").join("skills"));
        mk(&wsl_sim.join("freehand").join("root").join(".gemini").join("skills"));

        // Stopped distro: dormant-hermes -> MUST NOT be probed!
        mk(&wsl_sim
            .join("dormant-hermes")
            .join("home")
            .join("alice")
            .join(".hermes")
            .join("skills"));

        // Infra distro: docker-desktop -> MUST be skipped!
        mk(&wsl_sim
            .join("docker-desktop")
            .join("home")
            .join("docker")
            .join(".claude")
            .join("skills"));

        // Pre-register global:freehand pointing at the exact same skills_dir so discovery deduplicates it.
        store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: target_registry::global_target_id("freehand"),
                kind: TargetKind::GlobalAgent,
                agent_key: "freehand".to_string(),
                instance_key: None,
                project_id: None,
                display_name: "Freehand".to_string(),
                skills_dir: freehand_skills.to_string_lossy().to_string(),
                disabled_dir: None,
                recursive_scan: false,
                sync_mode_override: None,
                auto_link_identical: false,
                discovery_source: "custom_tool".to_string(),
                enabled: true,
                hidden: false,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();

        let running = vec![
            "openclaw".to_string(),
            "docker-desktop".to_string(),
            "docker-desktop-data".to_string(),
            "freehand".to_string(),
        ];

        // 1. Dry-run produces full preview with ZERO DB writes.
        let dry = discover_wsl_targets_with_provider(
            &store,
            &running,
            |d| wsl_sim.join(d),
            WslDiscoveryOptions { dry_run: true },
        )
        .unwrap();
        assert!(dry.dry_run);
        assert_eq!(dry.running_distros, vec!["openclaw", "freehand"]);
        assert_eq!(
            dry.skipped_infra_distros,
            vec!["docker-desktop", "docker-desktop-data"]
        );
        assert_eq!(dry.skipped_existing.len(), 1);
        assert_eq!(
            dry.skipped_existing[0].existing_target_id.as_deref(),
            Some("global:freehand")
        );
        assert_eq!(dry.discovered.len(), 7);
        assert!(dry.discovered.iter().all(|d| d.status == "would_create"));
        // Verify zero agent_instance rows were written during dry_run.
        assert!(store
            .list_deployment_targets_by_kind(TargetKind::AgentInstance)
            .unwrap()
            .is_empty());

        // 2. Live run registers all 7 targets with copy mode override and wsl_probe source.
        let live = discover_wsl_targets_with_provider(
            &store,
            &running,
            |d| wsl_sim.join(d),
            WslDiscoveryOptions { dry_run: false },
        )
        .unwrap();
        assert_eq!(live.discovered.len(), 7);
        assert!(live.discovered.iter().all(|d| d.status == "created"));
        assert!(live.discovered.iter().all(|d| {
            d.target.kind == TargetKind::AgentInstance
                && d.target.sync_mode_override.as_deref() == Some("copy")
                && d.target.discovery_source == "wsl_probe"
        }));

        // Confirm dormant-hermes was never discovered.
        assert!(!live
            .discovered
            .iter()
            .any(|d| d.distro == "dormant-hermes"));

        // Confirm Hermes profile instance key format `wsl:<distro>:<user>:<profile>`.
        let profile_target = live
            .discovered
            .iter()
            .find(|d| d.profile_name.as_deref() == Some("acumatica-dev"))
            .unwrap();
        assert_eq!(
            profile_target.target.id,
            "instance:hermes:wsl:openclaw:openclaw:acumatica-dev"
        );
        assert_eq!(
            profile_target.target.instance_key.as_deref(),
            Some("wsl:openclaw:openclaw:acumatica-dev")
        );
        assert!(profile_target
            .target
            .display_name
            .contains("Acumatica Dev"));

        // 3. Re-run preserves user toggles (`enabled = false`, `auto_link_identical = true`).
        let claude_id = "instance:claude_code:wsl:openclaw:openclaw";
        assert!(store.set_deployment_target_enabled(claude_id, false).unwrap());
        assert!(store.set_target_auto_link_identical(claude_id, true).unwrap());

        let rerun = discover_wsl_targets_with_provider(
            &store,
            &running,
            |d| wsl_sim.join(d),
            WslDiscoveryOptions { dry_run: false },
        )
        .unwrap();
        assert!(rerun.discovered.iter().all(|d| d.status == "updated"));

        let saved_claude = store.get_deployment_target(claude_id).unwrap().unwrap();
        assert!(!saved_claude.enabled);
        assert!(saved_claude.auto_link_identical);
    }

    #[test]
    fn infra_distro_filter_is_case_insensitive() {
        assert!(is_infra_wsl_distro("docker-desktop"));
        assert!(is_infra_wsl_distro("Docker-Desktop-Data"));
        assert!(!is_infra_wsl_distro("openclaw"));
        assert!(!is_infra_wsl_distro("Ubuntu-24.04"));
    }
}
