//! Opt-in, strictly non-waking discovery of coding-agent skill directories
//! inside currently running WSL distributions (`B-6` / `F16`).
//!
//! Never starts dormant WSL distributions: production calls enumerate running
//! distros via `hermes_profiles::running_wsl_distros()` (`wsl.exe -l --running -q`)
//! and inspect only those roots, skipping Docker infrastructure distros and any
//! path already registered as a `GlobalAgent` custom tool.

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

use crate::core::error::AppError;
use crate::core::ownership_classifier::clean_link_target_display;
use crate::core::skill_store::SkillStore;
use crate::core::sync_engine::{self, EntryKind};
use crate::core::target_registry::hermes_profiles;
use crate::core::target_registry::{self, DeploymentTargetRecord, TargetKind};

const MAX_WSL_SYMLINK_HOPS: usize = 16;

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

/// True for WSL infrastructure distributions (such as Docker Desktop variants)
/// that should never be probed for user agent skill directories.
pub fn is_infra_wsl_distro(distro: &str) -> bool {
    distro
        .trim()
        .to_ascii_lowercase()
        .starts_with("docker-desktop")
}

/// Derive a canonical deduplication key for a target `skills_dir` that treats
/// Windows `\\wsl$\<distro>` and `\\wsl.localhost\<distro>` host aliases and
/// distro casing equivalently while preserving exact Linux subpath case.
///
/// Falls back to `target_registry::normalize_platform_dir_key` for non-WSL
/// paths (including synthetic local test roots).
pub(crate) fn canonical_wsl_dedup_key(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }

    let mut slash = trimmed.replace('\\', "/");
    // Strip optional Windows verbatim UNC prefix (`//?/UNC/...`).
    let lower_prefix = slash.to_ascii_lowercase();
    if let Some(rest_idx) = lower_prefix
        .strip_prefix("//?/unc/")
        .map(|_| "//?/unc/".len())
    {
        slash = format!("//{}", &slash[rest_idx..]);
    }

    let trimmed_slash = slash.trim_end_matches('/');
    let lower = trimmed_slash.to_ascii_lowercase();
    let wsl_rest = if lower.starts_with("//wsl.localhost/") {
        Some(&trimmed_slash["//wsl.localhost/".len()..])
    } else if lower.starts_with("//wsl$/") {
        Some(&trimmed_slash["//wsl$/".len()..])
    } else {
        None
    };

    if let Some(rest) = wsl_rest {
        let mut parts = rest.split('/').filter(|seg| !seg.is_empty());
        if let Some(distro) = parts.next() {
            let distro_lower = distro.to_ascii_lowercase();
            let linux_tail: Vec<&str> = parts.collect();
            return if linux_tail.is_empty() {
                format!("//wsl.localhost/{distro_lower}")
            } else {
                format!("//wsl.localhost/{distro_lower}/{}", linux_tail.join("/"))
            };
        }
    }

    target_registry::normalize_platform_dir_key(raw)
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
    hermes_profiles::with_wsl_probe_pass(|| {
        let running = match hermes_profiles::probe_running_wsl_distros() {
            hermes_profiles::WslRunningProbeResult::Confirmed(distros) => distros,
            hermes_profiles::WslRunningProbeResult::TimedOut(timeout) => {
                return Err(AppError::io(format!(
                    "WSL status probe timed out after {}ms; could not list running WSL distributions",
                    timeout.as_millis()
                )));
            }
            hermes_profiles::WslRunningProbeResult::Unavailable(detail) => {
                return Err(AppError::io(format!(
                    "Could not query running WSL distributions: {detail}"
                )));
            }
        };
        discover_wsl_targets_with_provider(
            store,
            &running,
            |distro| PathBuf::from(format!(r"\\wsl.localhost\{distro}")),
            opts,
        )
    })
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
    let mut existing_by_dir_key: HashMap<String, (String, TargetKind)> = HashMap::new();
    let mut existing_by_id: HashMap<String, DeploymentTargetRecord> = HashMap::new();

    for target in existing_targets {
        if target.kind != TargetKind::ProjectDir {
            let norm = canonical_wsl_dedup_key(&target.skills_dir);
            if !norm.is_empty() {
                existing_by_dir_key
                    .entry(norm)
                    .or_insert_with(|| (target.id.clone(), target.kind));
            }
            if !target_registry::is_wsl_unc_path(&target.skills_dir) {
                if let Some(canon) = crate::core::skill_identity::canonicalize_dir_non_waking(
                    Path::new(&target.skills_dir),
                ) {
                    let canon_norm = canonical_wsl_dedup_key(&canon.to_string_lossy());
                    if !canon_norm.is_empty() {
                        existing_by_dir_key
                            .entry(canon_norm)
                            .or_insert_with(|| (target.id.clone(), target.kind));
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
        let Some(canon_distro_root) =
            crate::core::skill_identity::canonicalize_dir_non_waking(&distro_root)
        else {
            continue;
        };

        let user_homes = collect_distro_user_homes(&distro_root, &canon_distro_root);
        for (linux_user, user_home) in user_homes {
            let candidates = collect_user_agent_candidates(
                distro,
                &linux_user,
                &user_home,
                &distro_root,
                &canon_distro_root,
                now,
            );

            for candidate in candidates {
                let norm_raw = canonical_wsl_dedup_key(&candidate.record.skills_dir);
                let norm_canon = candidate
                    .canon_skills_dir
                    .as_ref()
                    .map(|p| canonical_wsl_dedup_key(&p.to_string_lossy()))
                    .unwrap_or_default();

                let existing_dir_match = existing_by_dir_key
                    .get(&norm_raw)
                    .or_else(|| existing_by_dir_key.get(&norm_canon))
                    .filter(|(existing_id, _)| existing_id != &candidate.record.id)
                    .cloned();
                if let Some((existing_id, existing_kind)) = existing_dir_match {
                    let reason = if existing_kind == TargetKind::GlobalAgent {
                        "already_registered_as_global_agent"
                    } else {
                        "already_registered_target"
                    };
                    skipped_existing.push(WslSkippedTargetDto {
                        distro: distro.clone(),
                        linux_user: linux_user.clone(),
                        agent_key: candidate.record.agent_key.clone(),
                        skills_dir: candidate.record.skills_dir.clone(),
                        reason: reason.to_string(),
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

/// Normalize `.` and `..` components lexically without touching the filesystem.
fn lexical_clean_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => out.push(comp),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(comp);
                }
            }
        }
    }
    out
}

fn is_lexically_strictly_inside(candidate: &Path, root: &Path) -> bool {
    let cand_key = canonical_wsl_dedup_key(&candidate.to_string_lossy());
    let root_key = canonical_wsl_dedup_key(&root.to_string_lossy());
    if cand_key.is_empty() || root_key.is_empty() || cand_key == root_key {
        return false;
    }
    cand_key
        .strip_prefix(&root_key)
        .is_some_and(|rest| rest.starts_with('/'))
}

fn is_contained_in_distro(candidate: &Path, distro_root: &Path, canon_distro_root: &Path) -> bool {
    let cleaned = lexical_clean_path(candidate);
    is_lexically_strictly_inside(&cleaned, distro_root)
        || is_lexically_strictly_inside(&cleaned, canon_distro_root)
}

/// Resolve `path` as an existing directory strictly contained inside
/// `distro_root` / `canon_distro_root`, checking lexical containment and
/// non-waking WSL guards hop-by-hop BEFORE probing or canonicalizing any
/// symlink destination.
fn verified_contained_dir(
    path: &Path,
    distro_root: &Path,
    canon_distro_root: &Path,
) -> Option<PathBuf> {
    if hermes_profiles::is_stopped_wsl_path(&path.to_string_lossy()).is_some() {
        return None;
    }
    let mut current = lexical_clean_path(path);
    if !is_contained_in_distro(&current, distro_root, canon_distro_root) {
        return None;
    }

    let mut remaining_hops = MAX_WSL_SYMLINK_HOPS;
    let mut visited_links: HashSet<String> = HashSet::new();

    loop {
        if hermes_profiles::is_stopped_wsl_path(&current.to_string_lossy()).is_some()
            || !is_contained_in_distro(&current, distro_root, canon_distro_root)
        {
            return None;
        }

        // Determine the relative tail beneath whichever root matches `current`.
        let (anchor, rel_tail) = if let Ok(rel) = current.strip_prefix(distro_root) {
            (distro_root, rel.to_path_buf())
        } else if let Ok(rel) = current.strip_prefix(canon_distro_root) {
            (canon_distro_root, rel.to_path_buf())
        } else {
            return None;
        };

        let tail_comps: Vec<Component<'_>> = rel_tail.components().collect();
        let mut cursor = anchor.to_path_buf();
        let mut redirected: Option<PathBuf> = None;

        for (idx, comp) in tail_comps.iter().enumerate() {
            let Component::Normal(seg) = comp else {
                return None;
            };
            cursor.push(seg);
            if hermes_profiles::is_stopped_wsl_path(&cursor.to_string_lossy()).is_some() {
                return None;
            }
            let meta = std::fs::symlink_metadata(&cursor).ok()?;
            let kind = sync_engine::entry_kind(&cursor).ok()?;
            match kind {
                EntryKind::Symlink | EntryKind::Junction => {
                    if remaining_hops == 0 {
                        return None;
                    }
                    let visit_key = canonical_wsl_dedup_key(&cursor.to_string_lossy());
                    if !visited_links.insert(visit_key) {
                        return None;
                    }
                    remaining_hops -= 1;

                    let raw_target = std::fs::read_link(&cursor).ok()?;
                    let cleaned_target = clean_link_target_display(&raw_target);
                    if hermes_profiles::is_stopped_wsl_path(&cleaned_target).is_some() {
                        return None;
                    }
                    let target_path = PathBuf::from(&cleaned_target);
                    let mut next = if target_path.is_absolute() {
                        target_path
                    } else {
                        cursor.parent()?.join(target_path)
                    };
                    for tail in &tail_comps[idx + 1..] {
                        next.push(tail);
                    }
                    let next = lexical_clean_path(&next);
                    if hermes_profiles::is_stopped_wsl_path(&next.to_string_lossy()).is_some()
                        || !is_contained_in_distro(&next, distro_root, canon_distro_root)
                    {
                        return None;
                    }
                    redirected = Some(next);
                    break;
                }
                EntryKind::Other => {
                    if !meta.file_type().is_dir() {
                        return None;
                    }
                }
                EntryKind::Absent => return None,
            }
        }

        if let Some(next) = redirected {
            current = next;
            continue;
        }

        let canon = dunce::canonicalize(&cursor).ok()?;
        if !canon.is_dir() || !canon.starts_with(canon_distro_root) || canon == canon_distro_root {
            return None;
        }
        return Some(canon);
    }
}

/// Enumerate one level of Linux user directories under `<distro_root>/home/*`
/// plus `<distro_root>/root` when accessible and contained within the distro.
fn collect_distro_user_homes(
    distro_root: &Path,
    canon_distro_root: &Path,
) -> Vec<(String, PathBuf)> {
    let mut users = Vec::new();

    let home_dir = distro_root.join("home");
    if verified_contained_dir(&home_dir, distro_root, canon_distro_root).is_some() {
        if let Ok(entries) = std::fs::read_dir(&home_dir) {
            for entry in entries.flatten() {
                let user_name = entry.file_name().to_string_lossy().to_string();
                if user_name.is_empty() || user_name.starts_with('.') {
                    continue;
                }
                let path = entry.path();
                if verified_contained_dir(&path, distro_root, canon_distro_root).is_some() {
                    users.push((user_name, path));
                }
            }
        }
    }

    let root_home = distro_root.join("root");
    if verified_contained_dir(&root_home, distro_root, canon_distro_root).is_some() {
        users.push(("root".to_string(), root_home));
    }

    users.sort_by(|a, b| a.0.cmp(&b.0));
    users
}

fn collect_user_agent_candidates(
    distro: &str,
    linux_user: &str,
    user_home: &Path,
    distro_root: &Path,
    canon_distro_root: &Path,
    now: i64,
) -> Vec<DiscoveredCandidate> {
    let mut out = Vec::new();

    for spec in KNOWN_WSL_AGENT_ROOTS {
        let mut candidate_path = user_home.to_path_buf();
        for seg in spec.rel_segments {
            candidate_path.push(seg);
        }

        let Some(canon_dir) =
            verified_contained_dir(&candidate_path, distro_root, canon_distro_root)
        else {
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
    if verified_contained_dir(&hermes_root, distro_root, canon_distro_root).is_some() {
        if let Ok(profiles) = hermes_profiles::discover_hermes_profiles_in_root(&hermes_root) {
            for profile in profiles {
                let Some(canon_skills) =
                    verified_contained_dir(&profile.skills_dir, distro_root, canon_distro_root)
                else {
                    continue;
                };
                let instance_key = format!("wsl:{distro}:{linux_user}:profile:{}", profile.name);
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

        // Confirm Hermes profile instance key format `wsl:<distro>:<user>:profile:<profile>`.
        let profile_target = live
            .discovered
            .iter()
            .find(|d| d.profile_name.as_deref() == Some("acumatica-dev"))
            .unwrap();
        assert_eq!(
            profile_target.target.id,
            "instance:hermes:wsl:openclaw:openclaw:profile:acumatica-dev"
        );
        assert_eq!(
            profile_target.target.instance_key.as_deref(),
            Some("wsl:openclaw:openclaw:profile:acumatica-dev")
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
    fn infra_distro_filter_is_case_insensitive_prefix() {
        assert!(is_infra_wsl_distro("docker-desktop"));
        assert!(is_infra_wsl_distro("Docker-Desktop-Data"));
        assert!(is_infra_wsl_distro("docker-desktop-custom"));
        assert!(is_infra_wsl_distro("DOCKER-DESKTOP-v2"));
        assert!(!is_infra_wsl_distro("openclaw"));
        assert!(!is_infra_wsl_distro("Ubuntu-24.04"));
    }

    #[test]
    fn canonical_wsl_dedup_key_unifies_host_and_distro_case_while_preserving_linux_subpath_case() {
        let legacy_dollar =
            canonical_wsl_dedup_key(r"\\wsl$\Freehand\home\freehand\.freehand\skills\");
        let modern_localhost =
            canonical_wsl_dedup_key(r"\\wsl.localhost\freehand\home\freehand\.freehand\skills");
        let verbatim_unc =
            canonical_wsl_dedup_key(r"\\?\UNC\wsl$\FREEHAND\home\freehand\.freehand\skills");
        assert_eq!(legacy_dollar, "//wsl.localhost/freehand/home/freehand/.freehand/skills");
        assert_eq!(legacy_dollar, modern_localhost);
        assert_eq!(legacy_dollar, verbatim_unc);

        let upper_linux_user =
            canonical_wsl_dedup_key(r"\\wsl.localhost\freehand\home\Freehand\.freehand\skills");
        assert_ne!(
            modern_localhost, upper_linux_user,
            "Linux subpath casing must remain distinct"
        );
    }

    #[test]
    fn dedups_existing_agent_instance_preserves_disabled_state_and_skips_escaping_symlinks() {
        let scratch = central_repo::Scratch::new();
        let store = SkillStore::new(&scratch.path().join("db.sqlite")).unwrap();

        let wsl_sim = scratch.path().join("wsl-sim");
        let openclaw_home = wsl_sim.join("openclaw").join("home").join("openclaw");
        let existing_hermes_skills = openclaw_home.join(".hermes").join("skills");
        mk(&existing_hermes_skills);
        mk(&openclaw_home.join(".codex").join("skills"));

        // External directory outside the distro root linked from `.claude/skills`.
        let outside_dir = scratch.path().join("host-outside-skills");
        mk(&outside_dir);
        mk(&openclaw_home.join(".claude"));
        let escaping_link = openclaw_home.join(".claude").join("skills");
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_dir(&outside_dir, &escaping_link).is_err() {
                junction::create(&outside_dir, &escaping_link).unwrap();
            }
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside_dir, &escaping_link).unwrap();
        }

        // Pre-register legacy `instance:hermes:wsl:openclaw` pointing at the exact
        // same directory, intentionally disabled by the user.
        store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: "instance:hermes:wsl:openclaw".to_string(),
                kind: TargetKind::AgentInstance,
                agent_key: "hermes".to_string(),
                instance_key: Some("wsl:openclaw".to_string()),
                project_id: None,
                display_name: "Hermes (WSL openclaw)".to_string(),
                skills_dir: existing_hermes_skills.to_string_lossy().to_string(),
                disabled_dir: None,
                recursive_scan: true,
                sync_mode_override: Some("copy".to_string()),
                auto_link_identical: false,
                discovery_source: "hermes_profile".to_string(),
                enabled: false,
                hidden: false,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();

        let report = discover_wsl_targets_with_provider(
            &store,
            &[
                "openclaw".to_string(),
                "docker-desktop-custom".to_string(),
            ],
            |d| wsl_sim.join(d),
            WslDiscoveryOptions { dry_run: false },
        )
        .unwrap();

        assert_eq!(report.skipped_infra_distros, vec!["docker-desktop-custom"]);
        // Only `.codex/skills` should be created: `.hermes/skills` is deduped against
        // `instance:hermes:wsl:openclaw` and `.claude/skills` escapes the distro root.
        assert_eq!(report.discovered.len(), 1);
        assert_eq!(report.discovered[0].target.agent_key, "codex");

        assert_eq!(report.skipped_existing.len(), 1);
        assert_eq!(
            report.skipped_existing[0].existing_target_id.as_deref(),
            Some("instance:hermes:wsl:openclaw")
        );
        assert_eq!(
            report.skipped_existing[0].reason,
            "already_registered_target"
        );

        // Existing disabled target stays disabled and no duplicate was created.
        let legacy = store
            .get_deployment_target("instance:hermes:wsl:openclaw")
            .unwrap()
            .unwrap();
        assert!(!legacy.enabled);
        assert!(store
            .get_deployment_target("instance:hermes:wsl:openclaw:openclaw")
            .unwrap()
            .is_none());
    }

    #[test]
    fn r2_05_existing_local_alias_to_offline_root_is_not_canonicalized() {
        let scratch = crate::core::central_repo::Scratch::new();
        let store = SkillStore::new(&scratch.path().join("db.sqlite")).unwrap();

        let offline_root = scratch.path().join("offline_wsl_sim");
        fs::create_dir_all(&offline_root).unwrap();
        let local_alias = scratch.path().join("local-alias-target");
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_dir(&offline_root, &local_alias).is_err() {
                junction::create(&offline_root, &local_alias).unwrap();
            }
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&offline_root, &local_alias).unwrap();
        }

        store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: "instance:custom:aliased".to_string(),
                kind: TargetKind::AgentInstance,
                agent_key: "custom".to_string(),
                instance_key: Some("aliased".to_string()),
                project_id: None,
                display_name: "Aliased".to_string(),
                skills_dir: local_alias.to_string_lossy().to_string(),
                disabled_dir: None,
                recursive_scan: false,
                sync_mode_override: None,
                auto_link_identical: false,
                discovery_source: "manual".to_string(),
                enabled: true,
                hidden: false,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();

        let wsl_sim = scratch.path().join("wsl-sim");
        fs::create_dir_all(wsl_sim.join("openclaw/home/alice/.codex/skills")).unwrap();

        let _offline =
            crate::core::skill_identity::OfflineRootGuard::new(vec![offline_root.clone()]);
        let log_guard = crate::core::skill_identity::FsAccessLogGuard::start();

        let report = discover_wsl_targets_with_provider(
            &store,
            &["openclaw".to_string()],
            |d| wsl_sim.join(d),
            WslDiscoveryOptions { dry_run: true },
        )
        .unwrap();
        assert_eq!(report.discovered.len(), 1);

        let offline_str = offline_root.to_string_lossy();
        for p in log_guard.snapshot() {
            let ps = p.to_string_lossy();
            assert!(
                !target_registry::same_platform_path(&ps, &offline_str)
                    && target_registry::strip_lexical_prefix(&ps, &offline_str).is_none(),
                "wsl_discovery must not probe offline root via aliased local target, saw {}",
                p.display()
            );
        }
    }

    #[test]
    fn discover_running_wsl_targets_distinguishes_confirmed_empty_from_timeout_and_unavailable() {
        let scratch = central_repo::Scratch::new();
        let store = SkillStore::new(&scratch.path().join("db.sqlite")).unwrap();

        // 1. Confirmed empty running list returns Ok with zero distros.
        {
            let _guard = hermes_profiles::scoped_test_running_wsl_probe(Some(
                hermes_profiles::WslRunningProbeResult::Confirmed(Vec::new()),
            ));
            let report =
                discover_running_wsl_targets(&store, WslDiscoveryOptions { dry_run: true })
                    .expect("confirmed empty running distro list must succeed");
            assert!(report.running_distros.is_empty());
            assert!(report.discovered.is_empty());
        }

        // 2. TimedOut probe returns explicit Err instead of empty list (`CODEX-SMA9X-6`).
        {
            let _guard = hermes_profiles::scoped_test_running_wsl_probe(Some(
                hermes_profiles::WslRunningProbeResult::TimedOut(
                    hermes_profiles::WSL_RUNNING_PROBE_TIMEOUT,
                ),
            ));
            let err = discover_running_wsl_targets(&store, WslDiscoveryOptions { dry_run: true })
                .expect_err("timed-out WSL probe must surface an error in discovery");
            assert!(
                err.message.contains("timed out"),
                "expected timeout message, got: {}",
                err.message
            );
        }

        // 3. Unavailable probe returns explicit Err instead of empty list (`CODEX-SMA9X-6`).
        {
            let _guard = hermes_profiles::scoped_test_running_wsl_probe(Some(
                hermes_profiles::WslRunningProbeResult::Unavailable("WslService failed".to_string()),
            ));
            let err = discover_running_wsl_targets(&store, WslDiscoveryOptions { dry_run: true })
                .expect_err("unavailable WSL probe must surface an error in discovery");
            assert!(
                err.message.contains("WslService failed"),
                "expected unavailable detail, got: {}",
                err.message
            );
        }
    }
}
