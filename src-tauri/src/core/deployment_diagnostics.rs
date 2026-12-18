use anyhow::Result;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

use super::project_scanner::ProjectSkillInfo;
use super::skill_metadata;
use super::skill_store::{ProjectRecord, SkillRecord, SkillStore};
use super::target_registry::{SkillDeploymentProjection, TargetKind};
use super::tool_adapters::{self, ToolAdapter};

/// Diagnostic warning when a skill deployed into a project directory is also
/// enabled globally for an agent that reads that project directory (F8).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DeploymentOverlapDto {
    pub agent_key: String,
    pub project_agent_group: String,
    pub project_relative_dir: String,
    pub project_relative_path: String,
    pub project_path: String,
    pub global_target_id: String,
    pub global_path: String,
    pub skill_id: Option<String>,
    pub frontmatter_name: String,
    /// `"same_skill"` when both sides point to the same managed library skill,
    /// or `"same_frontmatter_name"` when two distinct skills declare the same name.
    pub match_reason: String,
}

/// One participating skill entry in a same-name frontmatter collision (F8).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NameCollisionEntryDto {
    pub agent_group: String,
    pub relative_dir: String,
    pub relative_path: String,
    pub path: String,
    pub skill_id: Option<String>,
}

/// Diagnostic warning when two or more active skills in a project target (or
/// across project dirs read by the same agent) declare the same frontmatter `name:`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NameCollisionDto {
    pub frontmatter_name: String,
    /// `"within_target"` or `"across_agent_dirs"`.
    pub scope: String,
    pub affected_agents: Vec<String>,
    pub entries: Vec<NameCollisionEntryDto>,
}

/// Combined non-blocking diagnostics for a project workspace.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ProjectDiagnosticsDto {
    pub overlaps: Vec<DeploymentOverlapDto>,
    pub name_collisions: Vec<NameCollisionDto>,
}

struct GlobalSkillSurface {
    agent_key: String,
    target_id: String,
    target_path: String,
    skill_id: String,
    frontmatter_name: String,
    normalized_name: String,
}

struct ActiveProjectEntry {
    agent_group: String,
    relative_dir: String,
    relative_path: String,
    path: String,
    skill_id: Option<String>,
    frontmatter_name: String,
    normalized_name: String,
    readers: Vec<String>,
}

fn normalized_frontmatter_key(name: &str) -> String {
    name.trim().to_ascii_lowercase()
}

fn resolve_skill_frontmatter_name(dir: &Path, fallback: &str) -> String {
    skill_metadata::parse_skill_md(dir)
        .name
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| fallback.trim().to_string())
}

fn build_global_surfaces(
    global_deployments: &[SkillDeploymentProjection],
    skills_by_id: &HashMap<&str, &SkillRecord>,
) -> HashMap<String, Vec<GlobalSkillSurface>> {
    let mut by_agent: HashMap<String, Vec<GlobalSkillSurface>> = HashMap::new();
    for dep in global_deployments {
        if dep.target_kind != TargetKind::GlobalAgent || !dep.enabled {
            continue;
        }
        let Some(skill) = skills_by_id.get(dep.skill_id.as_str()) else {
            continue;
        };
        let frontmatter_name =
            resolve_skill_frontmatter_name(Path::new(&skill.central_path), &skill.name);
        let normalized_name = normalized_frontmatter_key(&frontmatter_name);
        by_agent
            .entry(dep.agent_key.clone())
            .or_default()
            .push(GlobalSkillSurface {
                agent_key: dep.agent_key.clone(),
                target_id: dep.target_id.clone(),
                target_path: dep.target_path.clone(),
                skill_id: dep.skill_id.clone(),
                frontmatter_name,
                normalized_name,
            });
    }
    by_agent
}

fn resolve_project_relative_dir(
    project: &ProjectRecord,
    agent_group: &str,
    adapters: &[ToolAdapter],
) -> String {
    if project.workspace_type == "linked" {
        return project.path.clone();
    }
    adapters
        .iter()
        .find(|adapter| adapter.key == agent_group)
        .map(|adapter| adapter.project_relative_skills_dir().to_string())
        .filter(|dir| !dir.is_empty())
        .unwrap_or_else(|| agent_group.to_string())
}

fn resolve_reading_agents(
    project: &ProjectRecord,
    agent_group: &str,
    relative_dir: &str,
    adapters: &[ToolAdapter],
) -> Vec<String> {
    if project.workspace_type == "linked" {
        return vec![project
            .linked_agent_key
            .clone()
            .unwrap_or_else(|| agent_group.to_string())];
    }
    let readers = tool_adapters::agents_reading_project_dir(adapters, relative_dir);
    if readers.is_empty() {
        vec![agent_group.to_string()]
    } else {
        readers
    }
}

/// Compute global+project overlap and same-frontmatter-name collision diagnostics
/// for all active (enabled) skills in `project`.
pub fn diagnose_project_skills(
    store: &SkillStore,
    project: &ProjectRecord,
    skills: &[ProjectSkillInfo],
    all_managed: &[SkillRecord],
) -> Result<ProjectDiagnosticsDto> {
    let adapters = tool_adapters::all_tool_adapters(store);
    let global_deployments = store.list_all_skill_deployment_projections()?;
    Ok(diagnose_project_skills_with_context(
        project,
        skills,
        all_managed,
        &adapters,
        &global_deployments,
    ))
}

/// Pure diagnostic computation taking pre-loaded adapters and deployment projections
/// so batched project scans avoid redundant SQLite queries.
pub fn diagnose_project_skills_with_context(
    project: &ProjectRecord,
    skills: &[ProjectSkillInfo],
    all_managed: &[SkillRecord],
    adapters: &[ToolAdapter],
    all_deployments: &[SkillDeploymentProjection],
) -> ProjectDiagnosticsDto {
    let skills_by_id: HashMap<&str, &SkillRecord> = all_managed
        .iter()
        .map(|skill| (skill.id.as_str(), skill))
        .collect();
    let global_by_agent = build_global_surfaces(all_deployments, &skills_by_id);

    let active_entries: Vec<ActiveProjectEntry> = skills
        .iter()
        .filter(|skill| skill.enabled)
        .map(|skill| {
            let relative_dir = resolve_project_relative_dir(project, &skill.agent, adapters);
            let readers = resolve_reading_agents(project, &skill.agent, &relative_dir, adapters);
            let frontmatter_name =
                resolve_skill_frontmatter_name(Path::new(&skill.path), &skill.name);
            let normalized_name = normalized_frontmatter_key(&frontmatter_name);
            ActiveProjectEntry {
                agent_group: skill.agent.clone(),
                relative_dir,
                relative_path: skill.relative_path.clone(),
                path: skill.path.clone(),
                skill_id: skill.center_skill_id.clone(),
                frontmatter_name,
                normalized_name,
                readers,
            }
        })
        .collect();

    let overlaps = compute_overlaps(&active_entries, &global_by_agent);
    let name_collisions = compute_name_collisions(&active_entries);

    ProjectDiagnosticsDto {
        overlaps,
        name_collisions,
    }
}

/// Non-blocking overlap and frontmatter name-collision warnings for a single
/// candidate skill deployment during `plan_project_deploy`.
pub fn diagnose_planned_deploy_warnings(
    project: &ProjectRecord,
    existing_skills: &[ProjectSkillInfo],
    all_managed: &[SkillRecord],
    adapters: &[ToolAdapter],
    all_deployments: &[SkillDeploymentProjection],
    candidate_skill: &SkillRecord,
    candidate_agent_group: &str,
    candidate_relative_dir: &str,
    candidate_target_path: &str,
) -> Vec<String> {
    let mut warnings = Vec::new();
    let skills_by_id: HashMap<&str, &SkillRecord> = all_managed
        .iter()
        .map(|skill| (skill.id.as_str(), skill))
        .collect();
    let global_by_agent = build_global_surfaces(all_deployments, &skills_by_id);

    let candidate_name = resolve_skill_frontmatter_name(
        Path::new(&candidate_skill.central_path),
        &candidate_skill.name,
    );
    let candidate_norm = normalized_frontmatter_key(&candidate_name);
    let readers = resolve_reading_agents(
        project,
        candidate_agent_group,
        candidate_relative_dir,
        adapters,
    );

    let mut overlapping_agents: Vec<String> = Vec::new();
    for agent_key in &readers {
        let Some(globals) = global_by_agent.get(agent_key) else {
            continue;
        };
        let has_overlap = globals.iter().any(|g| {
            g.skill_id == candidate_skill.id
                || (!candidate_norm.is_empty() && g.normalized_name == candidate_norm)
        });
        if has_overlap && !overlapping_agents.contains(agent_key) {
            overlapping_agents.push(agent_key.clone());
        }
    }
    if !overlapping_agents.is_empty() {
        warnings.push(format!(
            "Global + project overlap: \"{}\" is already deployed globally for {}",
            candidate_name,
            overlapping_agents.join(", ")
        ));
    }

    if !candidate_norm.is_empty() {
        let reader_set: BTreeSet<&str> = readers.iter().map(String::as_str).collect();
        let mut colliding_paths: Vec<String> = Vec::new();
        for existing in existing_skills.iter().filter(|s| s.enabled) {
            if existing.path == candidate_target_path {
                continue;
            }
            let existing_name =
                resolve_skill_frontmatter_name(Path::new(&existing.path), &existing.name);
            if normalized_frontmatter_key(&existing_name) != candidate_norm {
                continue;
            }
            let existing_rel_dir =
                resolve_project_relative_dir(project, &existing.agent, adapters);
            let existing_readers =
                resolve_reading_agents(project, &existing.agent, &existing_rel_dir, adapters);
            let shares_agent = existing_rel_dir == candidate_relative_dir
                || existing_readers
                    .iter()
                    .any(|agent| reader_set.contains(agent.as_str()));
            if shares_agent && !colliding_paths.contains(&existing.relative_path) {
                colliding_paths.push(existing.relative_path.clone());
            }
        }
        if !colliding_paths.is_empty() {
            colliding_paths.sort();
            warnings.push(format!(
                "Frontmatter name collision: \"{}\" matches existing project skill(s): {}",
                candidate_name,
                colliding_paths.join(", ")
            ));
        }
    }

    warnings
}

fn compute_overlaps(
    active_entries: &[ActiveProjectEntry],
    global_by_agent: &HashMap<String, Vec<GlobalSkillSurface>>,
) -> Vec<DeploymentOverlapDto> {
    let mut overlaps = Vec::new();
    let mut seen: BTreeSet<(String, String, String)> = BTreeSet::new();

    for entry in active_entries {
        for agent_key in &entry.readers {
            let Some(globals) = global_by_agent.get(agent_key) else {
                continue;
            };
            for global in globals {
                let same_skill = entry.skill_id.as_deref() == Some(global.skill_id.as_str());
                let same_name = !entry.normalized_name.is_empty()
                    && entry.normalized_name == global.normalized_name;
                if !same_skill && !same_name {
                    continue;
                }
                let dedup_key = (
                    agent_key.clone(),
                    entry.path.clone(),
                    global.target_path.clone(),
                );
                if !seen.insert(dedup_key) {
                    continue;
                }
                overlaps.push(DeploymentOverlapDto {
                    agent_key: global.agent_key.clone(),
                    project_agent_group: entry.agent_group.clone(),
                    project_relative_dir: entry.relative_dir.clone(),
                    project_relative_path: entry.relative_path.clone(),
                    project_path: entry.path.clone(),
                    global_target_id: global.target_id.clone(),
                    global_path: global.target_path.clone(),
                    skill_id: entry
                        .skill_id
                        .clone()
                        .or_else(|| Some(global.skill_id.clone())),
                    frontmatter_name: if entry.frontmatter_name.is_empty() {
                        global.frontmatter_name.clone()
                    } else {
                        entry.frontmatter_name.clone()
                    },
                    match_reason: if same_skill {
                        "same_skill".to_string()
                    } else {
                        "same_frontmatter_name".to_string()
                    },
                });
            }
        }
    }

    overlaps.sort_by(|a, b| {
        a.agent_key
            .cmp(&b.agent_key)
            .then_with(|| a.project_relative_dir.cmp(&b.project_relative_dir))
            .then_with(|| a.project_relative_path.cmp(&b.project_relative_path))
            .then_with(|| a.global_path.cmp(&b.global_path))
    });
    overlaps
}

fn compute_name_collisions(active_entries: &[ActiveProjectEntry]) -> Vec<NameCollisionDto> {
    let mut by_name: BTreeMap<String, Vec<&ActiveProjectEntry>> = BTreeMap::new();
    for entry in active_entries {
        if entry.normalized_name.is_empty() {
            continue;
        }
        by_name
            .entry(entry.normalized_name.clone())
            .or_default()
            .push(entry);
    }

    let mut collisions = Vec::new();
    for group in by_name.values() {
        if group.len() < 2 {
            continue;
        }

        // 1. Within-target collisions: multiple distinct entries inside the same project dir.
        let mut by_dir: BTreeMap<&str, Vec<&ActiveProjectEntry>> = BTreeMap::new();
        for entry in group {
            by_dir
                .entry(entry.relative_dir.as_str())
                .or_default()
                .push(entry);
        }
        for dir_entries in by_dir.values() {
            if dir_entries.len() < 2 {
                continue;
            }
            let display_name = dir_entries[0].frontmatter_name.clone();
            let affected_agents: Vec<String> = dir_entries
                .iter()
                .flat_map(|e| e.readers.iter().cloned())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            let mut entries: Vec<NameCollisionEntryDto> = dir_entries
                .iter()
                .map(|e| NameCollisionEntryDto {
                    agent_group: e.agent_group.clone(),
                    relative_dir: e.relative_dir.clone(),
                    relative_path: e.relative_path.clone(),
                    path: e.path.clone(),
                    skill_id: e.skill_id.clone(),
                })
                .collect();
            entries.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
            collisions.push(NameCollisionDto {
                frontmatter_name: display_name,
                scope: "within_target".to_string(),
                affected_agents,
                entries,
            });
        }

        // 2. Across-agent-dir collisions: distinct project dirs read by the same agent
        //    (e.g. `.codex/skills/handoff` + `.agents/skills/handoff-2` both read by `codex`).
        if by_dir.len() >= 2 {
            let mut by_agent: BTreeMap<&str, Vec<&ActiveProjectEntry>> = BTreeMap::new();
            for entry in group {
                for reader in &entry.readers {
                    by_agent.entry(reader.as_str()).or_default().push(entry);
                }
            }

            let mut shared_agents: BTreeSet<String> = BTreeSet::new();
            let mut cross_entries_map: BTreeMap<String, NameCollisionEntryDto> = BTreeMap::new();
            for (agent, agent_entries) in by_agent {
                let distinct_dirs: BTreeSet<&str> = agent_entries
                    .iter()
                    .map(|e| e.relative_dir.as_str())
                    .collect();
                if distinct_dirs.len() < 2 {
                    continue;
                }
                shared_agents.insert(agent.to_string());
                for e in agent_entries {
                    cross_entries_map
                        .entry(e.path.clone())
                        .or_insert_with(|| NameCollisionEntryDto {
                            agent_group: e.agent_group.clone(),
                            relative_dir: e.relative_dir.clone(),
                            relative_path: e.relative_path.clone(),
                            path: e.path.clone(),
                            skill_id: e.skill_id.clone(),
                        });
                }
            }

            if !shared_agents.is_empty() && cross_entries_map.len() >= 2 {
                let mut entries: Vec<NameCollisionEntryDto> =
                    cross_entries_map.into_values().collect();
                entries.sort_by(|a, b| {
                    a.relative_dir
                        .cmp(&b.relative_dir)
                        .then_with(|| a.relative_path.cmp(&b.relative_path))
                });
                collisions.push(NameCollisionDto {
                    frontmatter_name: group[0].frontmatter_name.clone(),
                    scope: "across_agent_dirs".to_string(),
                    affected_agents: shared_agents.into_iter().collect(),
                    entries,
                });
            }
        }
    }

    collisions.sort_by(|a, b| {
        a.frontmatter_name
            .to_ascii_lowercase()
            .cmp(&b.frontmatter_name.to_ascii_lowercase())
            .then_with(|| a.scope.cmp(&b.scope))
    });
    collisions
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::central_repo::Scratch;
    use crate::core::skill_store::SkillTargetRecord;
    use crate::core::tool_adapters::{CustomToolDef, ToolCategory};
    use std::fs;

    fn write_skill(dir: &Path, frontmatter_name: &str, body: &str) {
        fs::create_dir_all(dir).unwrap();
        fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {frontmatter_name}\ndescription: test\n---\n{body}\n"),
        )
        .unwrap();
    }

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
            content_hash: Some(format!("hash-{id}")),
            enabled: true,
            created_at: 1,
            updated_at: 1,
            status: "ok".to_string(),
            update_status: "local_only".to_string(),
            last_checked_at: None,
            last_check_error: None,
        }
    }

    fn make_project_skill(
        path: &Path,
        dir_name: &str,
        frontmatter_name: &str,
        agent: &str,
        center_skill_id: Option<&str>,
        enabled: bool,
    ) -> ProjectSkillInfo {
        ProjectSkillInfo {
            name: frontmatter_name.to_string(),
            dir_name: dir_name.to_string(),
            relative_path: dir_name.to_string(),
            description: None,
            path: path.to_string_lossy().to_string(),
            files: vec!["SKILL.md".to_string()],
            enabled,
            agent: agent.to_string(),
            agent_display_name: agent.to_string(),
            tags: vec![],
            in_center: center_skill_id.is_some(),
            sync_status: if center_skill_id.is_some() {
                "in_sync".to_string()
            } else {
                "project_only".to_string()
            },
            center_skill_id: center_skill_id.map(str::to_string),
            last_modified_at: Some(100),
            content_hash: None,
        }
    }

    #[test]
    fn detects_global_plus_project_overlap_for_shared_and_private_dirs() {
        let scratch = Scratch::new();
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();

        // Register custom `freehand` tool alongside built-in agents.
        let freehand_global = scratch.path().join("global/freehand/skills");
        let custom_tools = vec![CustomToolDef {
            key: "freehand".to_string(),
            display_name: "Freehand".to_string(),
            skills_dir: freehand_global.to_string_lossy().to_string(),
            project_relative_skills_dir: Some(".freehand/skills".to_string()),
            category: ToolCategory::Coding,
            icon: None,
        }];
        store
            .set_setting("custom_tools", &serde_json::to_string(&custom_tools).unwrap())
            .unwrap();

        let ux_center = scratch.path().join("center/ux-skill");
        let fh_center = scratch.path().join("center/fh-skill");
        write_skill(&ux_center, "ux-skill", "# ux");
        write_skill(&fh_center, "fh-skill", "# fh");

        let ux_skill = make_skill_record("s-ux", "ux-skill", &ux_center);
        let fh_skill = make_skill_record("s-fh", "fh-skill", &fh_center);
        store.insert_skill(&ux_skill).unwrap();
        store.insert_skill(&fh_skill).unwrap();

        // Global deployments: ux-skill in antigravity + codex, fh-skill in freehand.
        store
            .insert_target(&SkillTargetRecord {
                id: "t-ag".to_string(),
                skill_id: "s-ux".to_string(),
                tool: "antigravity".to_string(),
                target_path: scratch
                    .path()
                    .join("global/antigravity/skills/ux-skill")
                    .to_string_lossy()
                    .to_string(),
                mode: "symlink".to_string(),
                status: "ok".to_string(),
                synced_at: Some(10),
                last_error: None,
                source_hash: None,
            })
            .unwrap();
        store
            .insert_target(&SkillTargetRecord {
                id: "t-codex".to_string(),
                skill_id: "s-ux".to_string(),
                tool: "codex".to_string(),
                target_path: scratch
                    .path()
                    .join("global/codex/skills/ux-skill")
                    .to_string_lossy()
                    .to_string(),
                mode: "symlink".to_string(),
                status: "ok".to_string(),
                synced_at: Some(10),
                last_error: None,
                source_hash: None,
            })
            .unwrap();
        store
            .insert_target(&SkillTargetRecord {
                id: "t-fh".to_string(),
                skill_id: "s-fh".to_string(),
                tool: "freehand".to_string(),
                target_path: freehand_global.join("fh-skill").to_string_lossy().to_string(),
                mode: "copy".to_string(),
                status: "ok".to_string(),
                synced_at: Some(10),
                last_error: None,
                source_hash: None,
            })
            .unwrap();

        let repo = scratch.path().join("repo");
        let proj_ux = repo.join(".agents/skills/ux-skill");
        let proj_fh = repo.join(".freehand/skills/fh-skill");
        write_skill(&proj_ux, "ux-skill", "# ux");
        write_skill(&proj_fh, "fh-skill", "# fh");

        let project = ProjectRecord {
            id: "p-1".to_string(),
            name: "repo".to_string(),
            path: repo.to_string_lossy().to_string(),
            workspace_type: "project".to_string(),
            linked_agent_key: None,
            linked_agent_name: None,
            disabled_path: None,
            sort_order: 0,
            created_at: 1,
            updated_at: 1,
        };
        let project_skills = vec![
            make_project_skill(&proj_ux, "ux-skill", "ux-skill", "antigravity", Some("s-ux"), true),
            make_project_skill(&proj_fh, "fh-skill", "fh-skill", "freehand", Some("s-fh"), true),
        ];

        let diag = diagnose_project_skills(&store, &project, &project_skills, &[ux_skill, fh_skill])
            .unwrap();
        assert!(diag.name_collisions.is_empty());

        let overlapping_agents: Vec<&str> =
            diag.overlaps.iter().map(|o| o.agent_key.as_str()).collect();
        assert!(overlapping_agents.contains(&"antigravity"));
        assert!(overlapping_agents.contains(&"codex"));
        assert!(overlapping_agents.contains(&"freehand"));
        assert_eq!(diag.overlaps.len(), 3);
        assert!(diag.overlaps.iter().all(|o| o.match_reason == "same_skill"));
    }

    #[test]
    fn detects_same_frontmatter_name_collision_like_handoff_and_handoff_2() {
        let scratch = Scratch::new();
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();

        let repo = scratch.path().join("repo");
        let handoff_1 = repo.join(".claude/skills/handoff");
        let handoff_2 = repo.join(".claude/skills/handoff-2");
        let disabled_3 = repo.join(".claude/skills-disabled/handoff-3");
        write_skill(&handoff_1, "handoff", "# one");
        write_skill(&handoff_2, "handoff", "# two");
        write_skill(&disabled_3, "handoff", "# disabled");

        let project = ProjectRecord {
            id: "p-1".to_string(),
            name: "repo".to_string(),
            path: repo.to_string_lossy().to_string(),
            workspace_type: "project".to_string(),
            linked_agent_key: None,
            linked_agent_name: None,
            disabled_path: None,
            sort_order: 0,
            created_at: 1,
            updated_at: 1,
        };
        let project_skills = vec![
            make_project_skill(&handoff_1, "handoff", "handoff", "claude_code", None, true),
            make_project_skill(&handoff_2, "handoff-2", "handoff", "claude_code", None, true),
            make_project_skill(&disabled_3, "handoff-3", "handoff", "claude_code", None, false),
        ];

        let diag = diagnose_project_skills(&store, &project, &project_skills, &[]).unwrap();
        assert!(diag.overlaps.is_empty());
        assert_eq!(diag.name_collisions.len(), 1);
        let collision = &diag.name_collisions[0];
        assert_eq!(collision.frontmatter_name, "handoff");
        assert_eq!(collision.scope, "within_target");
        assert_eq!(collision.affected_agents, vec!["claude_code".to_string()]);
        let rels: Vec<&str> = collision
            .entries
            .iter()
            .map(|e| e.relative_path.as_str())
            .collect();
        assert_eq!(rels, vec!["handoff", "handoff-2"]);
    }
}
