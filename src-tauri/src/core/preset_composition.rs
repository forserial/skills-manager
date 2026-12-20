//! Composable Preset DAG (`B-4` / `F11`) and portable `.skills-manager/fork-preset-includes.<id>.json` persistence.
//!
//! Preset composition is strictly monotonic set union:
//! `Effective(P) = Direct(P) ∪ ⋃_{Q ∈ Includes(P)} Effective(Q)`.
//!
//! Keeping subtraction (`target_preset_exclusions`) exclusively at the target
//! binding layer eliminates diamond-precedence ambiguity: order of includes
//! never changes effective membership, and cycle prevention keeps resolution
//! deterministic and bounded.
//!
//! Composition edges travel across devices as flat residual files in
//! `.skills-manager/fork-preset-includes.<preset_id>.json` (merged whole-file
//! newest-wins by `core/merge` and ignored untouched by older/upstream builds).
//! Cross-device Git merges that could theoretically introduce a cycle (`A -> B`
//! on device 1, `B -> A` on device 2) are broken deterministically at reindex
//! and recorded as non-fatal diagnostics for `/health`.

use anyhow::{bail, Context, Result};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use super::error::AppError;
use super::skill_store::{ScenarioRecord, SkillStore};
use super::sync_metadata;

/// Settings key holding non-fatal cycle / dangling diagnostics observed during
/// the last reindex of `fork-preset-includes.*.json`. Device-local only.
pub const PRESET_COMPOSITION_DIAGNOSTICS_SETTING_KEY: &str = "preset_composition_diagnostics";

const INCLUDES_FILE_PREFIX: &str = "fork-preset-includes.";
const INCLUDES_FILE_SUFFIX: &str = ".json";
const INCLUDES_SCHEMA_VERSION: u32 = 1;
const MAX_PROVENANCE_PATHS_PER_SKILL: usize = 8;

/// One row of the `preset_includes` table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresetIncludeRecord {
    pub preset_id: String,
    pub included_preset_id: String,
    pub sort_order: i32,
    pub created_at: i64,
}

/// Compact preset reference used in provenance chains and impact previews.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PresetSummaryRef {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
}

/// One target currently bound to a preset (returned in delete impact preview).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoundTargetSummaryRef {
    pub target_id: String,
    pub display_name: String,
    pub kind: String,
}

/// One skill in a preset's resolved set with full direct + inherited provenance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresetProvenanceSkill {
    pub skill_id: String,
    pub direct: bool,
    /// Minimal acyclic preset chains supplying this skill from included presets,
    /// ordered from the direct included child down to the owning preset (e.g.
    /// `[cipher, persona-core]`). Empty when the skill is direct-only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub via_chains: Vec<Vec<PresetSummaryRef>>,
}

/// Full resolved composition graph for one preset.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedPresetGraph {
    pub preset_id: String,
    pub direct_skill_ids: Vec<String>,
    pub effective_skill_ids: Vec<String>,
    pub inherited_skills: Vec<PresetProvenanceSkill>,
    pub included_preset_ids: Vec<String>,
    pub included_by_preset_ids: Vec<String>,
    pub all_ancestor_preset_ids: Vec<String>,
}

/// Union of effective skills across a set of bound presets, with per-skill provenance.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresetUnionProvenance {
    pub effective_skill_ids: Vec<String>,
    /// `skill_id ->` acyclic provenance chains starting at the bound preset
    /// (e.g. `[[experiencedesigner, cipher, persona-core]]`).
    pub skill_sources: BTreeMap<String, Vec<Vec<PresetSummaryRef>>>,
}

/// Impact preview returned before deleting a preset.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresetDeleteImpact {
    pub preset_id: String,
    pub preset_name: String,
    pub parent_presets: Vec<PresetSummaryRef>,
    pub bound_targets: Vec<BoundTargetSummaryRef>,
}

/// Parameters for `extract_shared_core_preset`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtractCorePresetOptions {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub icon: Option<String>,
    pub source_preset_ids: Vec<String>,
    /// Minimum number of source presets that must directly contain a skill to
    /// include it in the extracted core. Defaults to `source_preset_ids.len()`
    /// (strict intersection).
    #[serde(default)]
    pub min_overlap: Option<usize>,
    #[serde(default)]
    pub dry_run: bool,
}

/// Outcome (or dry-run preview) of `extract_shared_core_preset`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtractCorePresetResult {
    pub dry_run: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_preset_id: Option<String>,
    pub name: String,
    pub min_overlap: usize,
    pub extracted_skill_ids: Vec<String>,
    pub updated_source_preset_ids: Vec<String>,
    pub skipped_source_preset_ids: Vec<String>,
    pub removed_direct_membership_count: usize,
}

/// Portable JSON file stored at `.skills-manager/fork-preset-includes.<preset_id>.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresetIncludesMetaFile {
    pub schema_version: u32,
    pub preset_id: String,
    pub includes: Vec<PresetIncludeMetaEntry>,
}

/// One include edge inside [`PresetIncludesMetaFile`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresetIncludeMetaEntry {
    pub preset_id: String,
    pub sort_order: i32,
}

/// Non-fatal diagnostic recorded when reindexing synced preset composition files
/// encounters a cross-device merged cycle, dangling preset reference, or
/// unreadable file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresetCompositionDiagnostic {
    pub preset_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub included_preset_id: Option<String>,
    /// `"cycle_skipped"` | `"dangling_preset"` | `"unreadable_file"`.
    pub kind: String,
    pub message: String,
}

// ── SQLite Table Guards & Queries ──

pub(crate) fn sqlite_table_exists(conn: &Connection, table_name: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
        params![table_name],
        |row| row.get(0),
    )
}

pub fn list_preset_includes(
    store: &SkillStore,
    preset_id: &str,
) -> Result<Vec<PresetIncludeRecord>, AppError> {
    store
        .in_read_transaction(|conn| list_preset_includes_in_conn(conn, preset_id))
        .map_err(AppError::db)
}

pub(crate) fn list_preset_includes_in_conn(
    conn: &Connection,
    preset_id: &str,
) -> rusqlite::Result<Vec<PresetIncludeRecord>> {
    if !sqlite_table_exists(conn, "preset_includes")? {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare(
        "SELECT preset_id, included_preset_id, sort_order, created_at
         FROM preset_includes
         WHERE preset_id = ?1
         ORDER BY sort_order ASC, included_preset_id ASC",
    )?;
    let rows = stmt.query_map(params![preset_id], |row| {
        Ok(PresetIncludeRecord {
            preset_id: row.get(0)?,
            included_preset_id: row.get(1)?,
            sort_order: row.get(2)?,
            created_at: row.get(3)?,
        })
    })?;
    rows.collect()
}

pub fn list_all_preset_includes(store: &SkillStore) -> Result<Vec<PresetIncludeRecord>, AppError> {
    store
        .in_read_transaction(list_all_preset_includes_in_conn)
        .map_err(AppError::db)
}

pub(crate) fn list_all_preset_includes_in_conn(
    conn: &Connection,
) -> rusqlite::Result<Vec<PresetIncludeRecord>> {
    if !sqlite_table_exists(conn, "preset_includes")? {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare(
        "SELECT preset_id, included_preset_id, sort_order, created_at
         FROM preset_includes
         ORDER BY preset_id ASC, sort_order ASC, included_preset_id ASC",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok(PresetIncludeRecord {
            preset_id: row.get(0)?,
            included_preset_id: row.get(1)?,
            sort_order: row.get(2)?,
            created_at: row.get(3)?,
        })
    })?;
    rows.collect()
}

pub fn list_preset_parents(
    store: &SkillStore,
    preset_id: &str,
) -> Result<Vec<PresetSummaryRef>, AppError> {
    store
        .in_read_transaction(|conn| {
            if !sqlite_table_exists(conn, "preset_includes")? {
                return Ok(Vec::new());
            }
            let mut stmt = conn.prepare(
                "SELECT s.id, s.name, s.icon
                 FROM preset_includes pi
                 INNER JOIN scenarios s ON s.id = pi.preset_id
                 WHERE pi.included_preset_id = ?1
                 ORDER BY s.sort_order ASC, s.name ASC, s.id ASC",
            )?;
            let rows = stmt.query_map(params![preset_id], |row| {
                Ok(PresetSummaryRef {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    icon: row.get(2)?,
                })
            })?;
            rows.collect()
        })
        .map_err(AppError::db)
}

/// Read persisted non-fatal composition diagnostics from the last reindex.
pub fn list_composition_diagnostics(
    store: &SkillStore,
) -> Result<Vec<PresetCompositionDiagnostic>, AppError> {
    let raw = store
        .get_setting(PRESET_COMPOSITION_DIAGNOSTICS_SETTING_KEY)
        .map_err(AppError::db)?;
    let Some(raw) = raw.filter(|s| !s.trim().is_empty()) else {
        return Ok(Vec::new());
    };
    serde_json::from_str(&raw).map_err(|err| {
        AppError::db(anyhow::anyhow!(
            "Invalid preset_composition_diagnostics JSON: {err}"
        ))
    })
}

fn save_composition_diagnostics_in_conn(
    conn: &Connection,
    diagnostics: &[PresetCompositionDiagnostic],
) -> rusqlite::Result<()> {
    if !sqlite_table_exists(conn, "settings")? {
        return Ok(());
    }
    if diagnostics.is_empty() {
        conn.execute(
            "DELETE FROM settings WHERE key = ?1",
            params![PRESET_COMPOSITION_DIAGNOSTICS_SETTING_KEY],
        )?;
    } else {
        let json = serde_json::to_string(diagnostics).unwrap_or_else(|_| "[]".to_string());
        conn.execute(
            "INSERT OR REPLACE INTO settings (key, value) VALUES (?1, ?2)",
            params![PRESET_COMPOSITION_DIAGNOSTICS_SETTING_KEY, json],
        )?;
    }
    Ok(())
}

// ── Cycle Validation & DAG Graph Snapshot ──

struct PresetGraphSnapshot {
    presets_by_id: HashMap<String, ScenarioRecord>,
    direct_skills: HashMap<String, Vec<String>>,
    /// `preset_id -> ordered list of direct included child preset_ids`.
    includes: HashMap<String, Vec<String>>,
    /// `included_preset_id -> parent preset_ids`.
    parents: HashMap<String, Vec<String>>,
}

impl PresetGraphSnapshot {
    fn load(store: &SkillStore) -> Result<Self, AppError> {
        store
            .in_read_transaction(Self::load_in_conn)
            .map_err(AppError::db)
    }

    fn load_in_conn(conn: &Connection) -> rusqlite::Result<Self> {
        let mut presets_by_id = HashMap::new();
        {
            let mut stmt = conn.prepare(
                "SELECT id, name, description, icon, sort_order, created_at, updated_at
                 FROM scenarios
                 ORDER BY sort_order ASC, created_at ASC, id ASC",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok(ScenarioRecord {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    description: row.get(2)?,
                    icon: row.get(3)?,
                    sort_order: row.get(4)?,
                    created_at: row.get(5)?,
                    updated_at: row.get(6)?,
                })
            })?;
            for row in rows {
                let rec = row?;
                presets_by_id.insert(rec.id.clone(), rec);
            }
        }

        let mut direct_skills: HashMap<String, Vec<String>> = HashMap::new();
        {
            let mut stmt = conn.prepare(
                "SELECT scenario_id, skill_id
                 FROM scenario_skills
                 ORDER BY scenario_id ASC, sort_order ASC, added_at ASC, skill_id ASC",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            for row in rows {
                let (sid, skid) = row?;
                direct_skills.entry(sid).or_default().push(skid);
            }
        }

        let mut includes: HashMap<String, Vec<String>> = HashMap::new();
        let mut parents: HashMap<String, Vec<String>> = HashMap::new();
        for edge in list_all_preset_includes_in_conn(conn)? {
            if !presets_by_id.contains_key(&edge.preset_id)
                || !presets_by_id.contains_key(&edge.included_preset_id)
            {
                continue;
            }
            includes
                .entry(edge.preset_id.clone())
                .or_default()
                .push(edge.included_preset_id.clone());
            parents
                .entry(edge.included_preset_id)
                .or_default()
                .push(edge.preset_id);
        }

        for list in parents.values_mut() {
            list.sort_by(|a, b| {
                let pa = presets_by_id.get(a);
                let pb = presets_by_id.get(b);
                (pa.map(|p| p.sort_order), pa.map(|p| p.name.as_str()), a)
                    .cmp(&(pb.map(|p| p.sort_order), pb.map(|p| p.name.as_str()), b))
            });
            list.dedup();
        }

        Ok(Self {
            presets_by_id,
            direct_skills,
            includes,
            parents,
        })
    }

    fn summary(&self, id: &str) -> PresetSummaryRef {
        match self.presets_by_id.get(id) {
            Some(p) => PresetSummaryRef {
                id: p.id.clone(),
                name: p.name.clone(),
                icon: p.icon.clone(),
            },
            None => PresetSummaryRef {
                id: id.to_string(),
                name: id.to_string(),
                icon: None,
            },
        }
    }

    fn display_name<'a>(&'a self, id: &'a str) -> &'a str {
        self.presets_by_id
            .get(id)
            .map(|p| p.name.as_str())
            .unwrap_or(id)
    }

    /// Find an acyclic path `from -> ... -> target` in `adj`. Returns `Some(path)`
    /// (inclusive of `from` and `target`) if reachable.
    fn find_path_in_adj(
        adj: &HashMap<String, Vec<String>>,
        from: &str,
        target: &str,
    ) -> Option<Vec<String>> {
        if from == target {
            return Some(vec![from.to_string()]);
        }
        let mut visited = HashSet::new();
        let mut stack: Vec<(String, Vec<String>)> = vec![(from.to_string(), vec![from.to_string()])];
        visited.insert(from.to_string());

        while let Some((node, path)) = stack.pop() {
            let Some(children) = adj.get(&node) else {
                continue;
            };
            for child in children {
                if child == target {
                    let mut cycle = path.clone();
                    cycle.push(child.clone());
                    return Some(cycle);
                }
                if visited.insert(child.clone()) {
                    let mut next_path = path.clone();
                    next_path.push(child.clone());
                    stack.push((child.clone(), next_path));
                }
            }
        }
        None
    }

    fn resolve_single(&self, preset_id: &str) -> Result<ResolvedPresetGraph, AppError> {
        if !self.presets_by_id.contains_key(preset_id) {
            return Err(AppError::not_found(format!(
                "Preset not found: {preset_id}"
            )));
        }

        let direct_skill_ids = self
            .direct_skills
            .get(preset_id)
            .cloned()
            .unwrap_or_default();
        let direct_set: HashSet<&str> = direct_skill_ids.iter().map(String::as_str).collect();
        let included_preset_ids = self.includes.get(preset_id).cloned().unwrap_or_default();
        let included_by_preset_ids = self.parents.get(preset_id).cloned().unwrap_or_default();

        // Collect all transitive ancestors (presets that transitively include `preset_id`).
        let mut all_ancestors: Vec<String> = Vec::new();
        {
            let mut visited = HashSet::new();
            let mut queue = std::collections::VecDeque::new();
            visited.insert(preset_id.to_string());
            queue.push_back(preset_id.to_string());
            while let Some(curr) = queue.pop_front() {
                if let Some(pars) = self.parents.get(&curr) {
                    for p in pars {
                        if visited.insert(p.clone()) {
                            all_ancestors.push(p.clone());
                            queue.push_back(p.clone());
                        }
                    }
                }
            }
        }

        // Deterministic DFS over included children collecting effective skills and
        // bounded minimal acyclic provenance chains.
        let mut effective_order: Vec<String> = direct_skill_ids.clone();
        let mut effective_seen: HashSet<String> = direct_skill_ids.iter().cloned().collect();
        let mut via_chains_by_skill: BTreeMap<String, Vec<Vec<PresetSummaryRef>>> = BTreeMap::new();

        let mut active_path: Vec<String> = vec![preset_id.to_string()];
        let mut active_set: HashSet<String> = HashSet::from([preset_id.to_string()]);

        // Memoize which descendant presets are reachable so dense diamond graphs
        // cannot explode exponentially while still enumerating up to
        // `MAX_PROVENANCE_PATHS_PER_SKILL` distinct paths per skill.
        let mut expanded_visits: HashMap<String, usize> = HashMap::new();

        self.walk_descendants_for_provenance(
            preset_id,
            &mut active_path,
            &mut active_set,
            &mut expanded_visits,
            &mut effective_order,
            &mut effective_seen,
            &mut via_chains_by_skill,
            false,
        );

        let inherited_skills: Vec<PresetProvenanceSkill> = effective_order
            .iter()
            .filter_map(|skill_id| {
                let chains = via_chains_by_skill.remove(skill_id)?;
                if chains.is_empty() {
                    return None;
                }
                Some(PresetProvenanceSkill {
                    skill_id: skill_id.clone(),
                    direct: direct_set.contains(skill_id.as_str()),
                    via_chains: chains,
                })
            })
            .collect();

        Ok(ResolvedPresetGraph {
            preset_id: preset_id.to_string(),
            direct_skill_ids,
            effective_skill_ids: effective_order,
            inherited_skills,
            included_preset_ids,
            included_by_preset_ids,
            all_ancestor_preset_ids: all_ancestors,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn walk_descendants_for_provenance(
        &self,
        current_id: &str,
        active_path: &mut Vec<String>,
        active_set: &mut HashSet<String>,
        expanded_visits: &mut HashMap<String, usize>,
        effective_order: &mut Vec<String>,
        effective_seen: &mut HashSet<String>,
        via_chains_by_skill: &mut BTreeMap<String, Vec<Vec<PresetSummaryRef>>>,
        include_root_in_chain: bool,
    ) {
        let Some(children) = self.includes.get(current_id) else {
            return;
        };
        for child_id in children {
            if !active_set.insert(child_id.clone()) {
                // Defensive cycle guard in case raw SQL ever introduced a loop.
                continue;
            }
            let visits = expanded_visits.entry(child_id.clone()).or_insert(0);
            if *visits >= MAX_PROVENANCE_PATHS_PER_SKILL {
                active_set.remove(child_id);
                continue;
            }
            *visits += 1;
            active_path.push(child_id.clone());

            let chain: Vec<PresetSummaryRef> = if include_root_in_chain {
                active_path.iter().map(|id| self.summary(id)).collect()
            } else {
                active_path[1..].iter().map(|id| self.summary(id)).collect()
            };

            if let Some(child_skills) = self.direct_skills.get(child_id) {
                for skill_id in child_skills {
                    if effective_seen.insert(skill_id.clone()) {
                        effective_order.push(skill_id.clone());
                    }
                    let chains = via_chains_by_skill.entry(skill_id.clone()).or_default();
                    if chains.len() < MAX_PROVENANCE_PATHS_PER_SKILL && !chains.contains(&chain) {
                        chains.push(chain.clone());
                    }
                }
            }

            self.walk_descendants_for_provenance(
                child_id,
                active_path,
                active_set,
                expanded_visits,
                effective_order,
                effective_seen,
                via_chains_by_skill,
                include_root_in_chain,
            );

            active_path.pop();
            active_set.remove(child_id);
        }
    }

    fn resolve_union(&self, preset_ids: &[String]) -> PresetUnionProvenance {
        let mut effective_order: Vec<String> = Vec::new();
        let mut effective_seen: HashSet<String> = HashSet::new();
        let mut skill_sources: BTreeMap<String, Vec<Vec<PresetSummaryRef>>> = BTreeMap::new();

        let mut seen_roots: HashSet<&str> = HashSet::new();
        for root_id in preset_ids {
            if !seen_roots.insert(root_id.as_str()) {
                continue;
            }
            if !self.presets_by_id.contains_key(root_id) {
                continue;
            }
            let root_chain = vec![self.summary(root_id)];
            if let Some(direct) = self.direct_skills.get(root_id) {
                for skill_id in direct {
                    if effective_seen.insert(skill_id.clone()) {
                        effective_order.push(skill_id.clone());
                    }
                    let chains = skill_sources.entry(skill_id.clone()).or_default();
                    if chains.len() < MAX_PROVENANCE_PATHS_PER_SKILL && !chains.contains(&root_chain)
                    {
                        chains.push(root_chain.clone());
                    }
                }
            }

            let mut active_path = vec![root_id.clone()];
            let mut active_set = HashSet::from([root_id.clone()]);
            let mut expanded_visits = HashMap::new();
            self.walk_descendants_for_provenance(
                root_id,
                &mut active_path,
                &mut active_set,
                &mut expanded_visits,
                &mut effective_order,
                &mut effective_seen,
                &mut skill_sources,
                true,
            );
        }

        PresetUnionProvenance {
            effective_skill_ids: effective_order,
            skill_sources,
        }
    }
}

// ── Public Resolution & Impact Helpers ──

pub fn resolve_preset_graph(
    store: &SkillStore,
    preset_id: &str,
) -> Result<ResolvedPresetGraph, AppError> {
    let snapshot = PresetGraphSnapshot::load(store)?;
    snapshot.resolve_single(preset_id)
}

pub fn resolve_preset_effective_skills(
    store: &SkillStore,
    preset_id: &str,
) -> Result<Vec<String>, AppError> {
    Ok(resolve_preset_graph(store, preset_id)?.effective_skill_ids)
}

pub fn resolve_presets_union_with_provenance(
    store: &SkillStore,
    preset_ids: &[String],
) -> Result<PresetUnionProvenance, AppError> {
    let snapshot = PresetGraphSnapshot::load(store)?;
    Ok(snapshot.resolve_union(preset_ids))
}

/// Preview which parent presets include `preset_id` and which targets bind it,
/// so delete confirmations can warn the owner before cascading edges away.
pub fn preview_delete_preset_impact(
    store: &SkillStore,
    preset_id: &str,
) -> Result<PresetDeleteImpact, AppError> {
    store
        .in_read_transaction(|conn| {
            let preset_name: Option<String> = conn
                .query_row(
                    "SELECT name FROM scenarios WHERE id = ?1",
                    params![preset_id],
                    |row| row.get(0),
                )
                .ok();
            let Some(preset_name) = preset_name else {
                return Ok(None);
            };

            let parent_presets = if sqlite_table_exists(conn, "preset_includes")? {
                let mut stmt = conn.prepare(
                    "SELECT s.id, s.name, s.icon
                     FROM preset_includes pi
                     INNER JOIN scenarios s ON s.id = pi.preset_id
                     WHERE pi.included_preset_id = ?1
                     ORDER BY s.sort_order ASC, s.name ASC, s.id ASC",
                )?;
                let rows = stmt.query_map(params![preset_id], |row| {
                    Ok(PresetSummaryRef {
                        id: row.get(0)?,
                        name: row.get(1)?,
                        icon: row.get(2)?,
                    })
                })?;
                rows.collect::<rusqlite::Result<Vec<_>>>()?
            } else {
                Vec::new()
            };

            let bound_targets = if sqlite_table_exists(conn, "target_preset_bindings")?
                && sqlite_table_exists(conn, "deployment_targets")?
            {
                let mut stmt = conn.prepare(
                    "SELECT dt.id, dt.display_name, dt.kind
                     FROM target_preset_bindings b
                     INNER JOIN deployment_targets dt ON dt.id = b.target_id
                     WHERE b.preset_id = ?1
                     ORDER BY dt.kind ASC, dt.display_name ASC, dt.id ASC",
                )?;
                let rows = stmt.query_map(params![preset_id], |row| {
                    Ok(BoundTargetSummaryRef {
                        target_id: row.get(0)?,
                        display_name: row.get(1)?,
                        kind: row.get(2)?,
                    })
                })?;
                rows.collect::<rusqlite::Result<Vec<_>>>()?
            } else {
                Vec::new()
            };

            Ok(Some(PresetDeleteImpact {
                preset_id: preset_id.to_string(),
                preset_name,
                parent_presets,
                bound_targets,
            }))
        })
        .map_err(AppError::db)?
        .ok_or_else(|| AppError::not_found(format!("Preset not found: {preset_id}")))
}

// ── Public Mutation Operations ──

fn validate_candidate_includes(
    snapshot: &PresetGraphSnapshot,
    preset_id: &str,
    candidate_children: &[String],
) -> Result<Vec<String>, AppError> {
    if !snapshot.presets_by_id.contains_key(preset_id) {
        return Err(AppError::not_found(format!(
            "Preset not found: {preset_id}"
        )));
    }

    let mut deduped = Vec::new();
    let mut seen = HashSet::new();
    for raw_child in candidate_children {
        let child_id = raw_child.trim();
        if child_id.is_empty() {
            return Err(AppError::invalid_input(
                "Included preset id cannot be empty",
            ));
        }
        if child_id == preset_id {
            let name = snapshot.display_name(preset_id);
            return Err(AppError::invalid_input(format!(
                "Cycle detected: {name} -> {name} (a preset cannot include itself)"
            )));
        }
        if !snapshot.presets_by_id.contains_key(child_id) {
            return Err(AppError::not_found(format!(
                "Included preset not found: {child_id}"
            )));
        }
        if seen.insert(child_id.to_string()) {
            deduped.push(child_id.to_string());
        }
    }

    let mut candidate_adj = snapshot.includes.clone();
    candidate_adj.insert(preset_id.to_string(), deduped.clone());

    for child_id in &deduped {
        if let Some(path) = PresetGraphSnapshot::find_path_in_adj(&candidate_adj, child_id, preset_id)
        {
            let mut full_cycle = Vec::with_capacity(path.len() + 1);
            full_cycle.push(snapshot.display_name(preset_id).to_string());
            for node in path {
                full_cycle.push(snapshot.display_name(&node).to_string());
            }
            return Err(AppError::invalid_input(format!(
                "Cycle detected: {}",
                full_cycle.join(" -> ")
            )));
        }
    }

    Ok(deduped)
}

pub fn add_preset_include(
    store: &SkillStore,
    preset_id: &str,
    included_preset_id: &str,
) -> Result<(), AppError> {
    let mut current: Vec<String> = list_preset_includes(store, preset_id)?
        .into_iter()
        .map(|edge| edge.included_preset_id)
        .collect();
    if !current.iter().any(|id| id == included_preset_id) {
        current.push(included_preset_id.to_string());
    }
    set_preset_includes(store, preset_id, &current)
}

pub fn remove_preset_include(
    store: &SkillStore,
    preset_id: &str,
    included_preset_id: &str,
) -> Result<(), AppError> {
    let current: Vec<String> = list_preset_includes(store, preset_id)?
        .into_iter()
        .map(|edge| edge.included_preset_id)
        .filter(|id| id != included_preset_id)
        .collect();
    set_preset_includes(store, preset_id, &current)
}

pub fn set_preset_includes(
    store: &SkillStore,
    preset_id: &str,
    included_preset_ids: &[String],
) -> Result<(), AppError> {
    let pid = preset_id.to_string();
    let requested = included_preset_ids.to_vec();

    sync_metadata::with_repo_lock("set preset includes", || {
        let snapshot = PresetGraphSnapshot::load(store).map_err(|e| anyhow::anyhow!("{e}"))?;
        let validated = validate_candidate_includes(&snapshot, &pid, &requested)
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        let now = chrono::Utc::now().timestamp_millis();

        store.in_write_transaction(|conn| {
            conn.execute(
                "DELETE FROM preset_includes WHERE preset_id = ?1",
                params![pid],
            )?;
            for (idx, child_id) in validated.iter().enumerate() {
                conn.execute(
                    "INSERT INTO preset_includes (preset_id, included_preset_id, sort_order, created_at)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![pid, child_id, idx as i32, now],
                )?;
            }
            Ok(())
        })?;

        sync_metadata::write_preset_includes_edit_unlocked(store, &pid, &validated)
    })
    .map_err(map_composition_err)
}

/// Atomically extract shared direct skills from `source_preset_ids` into a new
/// core preset and replace those direct memberships with `preset_includes`
/// edges while guaranteeing `Effective_before(source_i) == Effective_after(source_i)`.
pub fn extract_shared_core_preset(
    store: &SkillStore,
    opts: &ExtractCorePresetOptions,
) -> Result<ExtractCorePresetResult, AppError> {
    let trimmed_name = opts.name.trim();
    if trimmed_name.is_empty() {
        return Err(AppError::invalid_input("Core preset name cannot be empty"));
    }

    let mut source_ids = Vec::new();
    let mut seen_sources = HashSet::new();
    for raw in &opts.source_preset_ids {
        let id = raw.trim();
        if !id.is_empty() && seen_sources.insert(id.to_string()) {
            source_ids.push(id.to_string());
        }
    }
    if source_ids.len() < 2 {
        return Err(AppError::invalid_input(
            "Select at least 2 distinct source presets to extract a shared core",
        ));
    }

    let min_overlap = opts.min_overlap.unwrap_or(source_ids.len());
    if min_overlap < 2 || min_overlap > source_ids.len() {
        return Err(AppError::invalid_input(format!(
            "min_overlap ({min_overlap}) must be between 2 and the number of source presets ({})",
            source_ids.len()
        )));
    }

    let plan = |snapshot: &PresetGraphSnapshot| -> Result<ExtractCorePlan, AppError> {
        if snapshot
            .presets_by_id
            .values()
            .any(|p| p.name.eq_ignore_ascii_case(trimmed_name))
        {
            return Err(AppError::invalid_input(format!(
                "A preset named '{trimmed_name}' already exists"
            )));
        }
        for sid in &source_ids {
            if !snapshot.presets_by_id.contains_key(sid) {
                return Err(AppError::not_found(format!("Preset not found: {sid}")));
            }
        }

        // Count direct skill occurrences across the selected source presets,
        // preserving deterministic order from the first source preset that holds each skill.
        let mut skill_counts: HashMap<String, usize> = HashMap::new();
        let mut skill_order: Vec<String> = Vec::new();
        for sid in &source_ids {
            let mut per_source_seen: HashSet<&str> = HashSet::new();
            if let Some(skills) = snapshot.direct_skills.get(sid) {
                for skid in skills {
                    if per_source_seen.insert(skid.as_str()) {
                        let entry = skill_counts.entry(skid.clone()).or_insert(0);
                        if *entry == 0 {
                            skill_order.push(skid.clone());
                        }
                        *entry += 1;
                    }
                }
            }
        }

        let extracted_skill_ids: Vec<String> = skill_order
            .into_iter()
            .filter(|skid| skill_counts.get(skid).copied().unwrap_or(0) >= min_overlap)
            .collect();

        if extracted_skill_ids.is_empty() {
            return Ok(ExtractCorePlan {
                extracted_skill_ids: Vec::new(),
                eligible_source_ids: Vec::new(),
                skipped_source_ids: source_ids.clone(),
                removed_direct_membership_count: 0,
            });
        }

        // Only source presets whose current EFFECTIVE set already contains every
        // extracted skill can include the new core without gaining new skills.
        let extracted_set: HashSet<&str> = extracted_skill_ids.iter().map(String::as_str).collect();
        let mut eligible_source_ids = Vec::new();
        let mut skipped_source_ids = Vec::new();
        let mut removed_direct_membership_count = 0usize;

        for sid in &source_ids {
            let eff: HashSet<String> = snapshot
                .resolve_single(sid)?
                .effective_skill_ids
                .into_iter()
                .collect();
            if extracted_set.iter().all(|skid| eff.contains(*skid)) {
                let direct_removed = snapshot
                    .direct_skills
                    .get(sid)
                    .map(|skills| {
                        skills
                            .iter()
                            .filter(|skid| extracted_set.contains(skid.as_str()))
                            .count()
                    })
                    .unwrap_or(0);
                removed_direct_membership_count += direct_removed;
                eligible_source_ids.push(sid.clone());
            } else {
                skipped_source_ids.push(sid.clone());
            }
        }

        Ok(ExtractCorePlan {
            extracted_skill_ids,
            eligible_source_ids,
            skipped_source_ids,
            removed_direct_membership_count,
        })
    };

    if opts.dry_run {
        let snapshot = PresetGraphSnapshot::load(store)?;
        let planned = plan(&snapshot)?;
        return Ok(ExtractCorePresetResult {
            dry_run: true,
            created_preset_id: None,
            name: trimmed_name.to_string(),
            min_overlap,
            extracted_skill_ids: planned.extracted_skill_ids,
            updated_source_preset_ids: planned.eligible_source_ids,
            skipped_source_preset_ids: planned.skipped_source_ids,
            removed_direct_membership_count: planned.removed_direct_membership_count,
        });
    }

    let description = opts
        .description
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let icon = opts
        .icon
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    sync_metadata::with_repo_lock("extract shared core preset", || {
        let before_snapshot = PresetGraphSnapshot::load(store).map_err(|e| anyhow::anyhow!("{e}"))?;
        let planned = plan(&before_snapshot).map_err(|e| anyhow::anyhow!("{e}"))?;

        if planned.extracted_skill_ids.is_empty() {
            bail!(
                "No direct skills appear in at least {min_overlap} of the selected source presets"
            );
        }
        if planned.eligible_source_ids.len() < 2 {
            bail!(
                "Fewer than 2 selected source presets contain all {} shared skill(s) without altering effective membership; narrow the source presets or raise min_overlap",
                planned.extracted_skill_ids.len()
            );
        }

        let mut effective_before: HashMap<String, BTreeSet<String>> = HashMap::new();
        for sid in &source_ids {
            let eff: BTreeSet<String> = before_snapshot
                .resolve_single(sid)
                .map_err(|e| anyhow::anyhow!("{e}"))?
                .effective_skill_ids
                .into_iter()
                .collect();
            effective_before.insert(sid.clone(), eff);
        }

        let new_core_id = uuid::Uuid::new_v4().to_string();
        let now = chrono::Utc::now().timestamp_millis();

        store.in_write_transaction(|conn| {
            let next_preset_sort: i32 = conn.query_row(
                "SELECT COALESCE(MAX(sort_order), -1) + 1 FROM scenarios",
                [],
                |row| row.get(0),
            )?;
            conn.execute(
                "INSERT INTO scenarios (id, name, description, icon, sort_order, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
                params![
                    new_core_id,
                    trimmed_name,
                    description,
                    icon,
                    next_preset_sort,
                    now
                ],
            )?;

            for (idx, skid) in planned.extracted_skill_ids.iter().enumerate() {
                conn.execute(
                    "INSERT INTO scenario_skills (scenario_id, skill_id, added_at, sort_order)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![new_core_id, skid, now, idx as i32],
                )?;
            }

            for sid in &planned.eligible_source_ids {
                for skid in &planned.extracted_skill_ids {
                    conn.execute(
                        "DELETE FROM scenario_skills WHERE scenario_id = ?1 AND skill_id = ?2",
                        params![sid, skid],
                    )?;
                }
                let next_inc_sort: i32 = conn.query_row(
                    "SELECT COALESCE(MAX(sort_order), -1) + 1 FROM preset_includes WHERE preset_id = ?1",
                    params![sid],
                    |row| row.get(0),
                )?;
                conn.execute(
                    "INSERT INTO preset_includes (preset_id, included_preset_id, sort_order, created_at)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![sid, new_core_id, next_inc_sort, now],
                )?;
            }

            // Verify exact effective-set preservation inside the transaction before commit.
            let after_snapshot = PresetGraphSnapshot::load_in_conn(conn)?;
            for sid in &source_ids {
                let after_eff: BTreeSet<String> = after_snapshot
                    .resolve_single(sid)
                    .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(std::io::Error::other(e.to_string()))))?
                    .effective_skill_ids
                    .into_iter()
                    .collect();
                if effective_before.get(sid) != Some(&after_eff) {
                    return Err(rusqlite::Error::ToSqlConversionFailure(Box::new(
                        std::io::Error::other(format!(
                            "Invariant violated: effective skill set changed for source preset {sid}"
                        )),
                    )));
                }
            }
            Ok(())
        })?;

        // Persist portable metadata (new preset, moved memberships, new include files).
        sync_metadata::write_preset_edit_unlocked(
            store,
            sync_metadata::PresetEdit::Preset(&new_core_id),
        )?;
        sync_metadata::write_preset_edit_unlocked(
            store,
            sync_metadata::PresetEdit::Members(&new_core_id, &planned.extracted_skill_ids),
        )?;
        for sid in &planned.eligible_source_ids {
            sync_metadata::write_preset_edit_unlocked(
                store,
                sync_metadata::PresetEdit::Members(sid, &planned.extracted_skill_ids),
            )?;
            let updated_children: Vec<String> = list_preset_includes(store, sid)
                .map_err(|e| anyhow::anyhow!("{e}"))?
                .into_iter()
                .map(|r| r.included_preset_id)
                .collect();
            sync_metadata::write_preset_includes_edit_unlocked(store, sid, &updated_children)?;
        }

        Ok(ExtractCorePresetResult {
            dry_run: false,
            created_preset_id: Some(new_core_id),
            name: trimmed_name.to_string(),
            min_overlap,
            extracted_skill_ids: planned.extracted_skill_ids,
            updated_source_preset_ids: planned.eligible_source_ids,
            skipped_source_preset_ids: planned.skipped_source_ids,
            removed_direct_membership_count: planned.removed_direct_membership_count,
        })
    })
    .map_err(map_composition_err)
}

struct ExtractCorePlan {
    extracted_skill_ids: Vec<String>,
    eligible_source_ids: Vec<String>,
    skipped_source_ids: Vec<String>,
    removed_direct_membership_count: usize,
}

fn map_composition_err(err: anyhow::Error) -> AppError {
    let msg = format!("{err:#}");
    if msg.contains("Preset not found:") || msg.contains("Included preset not found:") {
        AppError::not_found(msg)
    } else if msg.contains("Cycle detected:")
        || msg.contains("cannot be empty")
        || msg.contains("already exists")
        || msg.contains("at least 2")
        || msg.contains("min_overlap")
        || msg.contains("No direct skills")
        || msg.contains("Fewer than 2")
    {
        AppError::invalid_input(msg)
    } else {
        AppError::db(err)
    }
}

// ── Portable `.skills-manager/fork-preset-includes.<id>.json` Sync ──

fn validate_preset_id_for_file(preset_id: &str) -> Result<()> {
    if preset_id.is_empty()
        || !preset_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        bail!("invalid preset id for fork-preset-includes file: {preset_id:?}");
    }
    Ok(())
}

pub(crate) fn includes_file_path(preset_id: &str) -> Result<PathBuf> {
    validate_preset_id_for_file(preset_id)?;
    Ok(sync_metadata::metadata_dir().join(format!(
        "{INCLUDES_FILE_PREFIX}{preset_id}{INCLUDES_FILE_SUFFIX}"
    )))
}

pub(crate) fn parse_includes_file_name(file_name: &str) -> Option<&str> {
    let rest = file_name.strip_prefix(INCLUDES_FILE_PREFIX)?;
    let preset_id = rest.strip_suffix(INCLUDES_FILE_SUFFIX)?;
    validate_preset_id_for_file(preset_id).ok()?;
    Some(preset_id)
}

fn atomic_write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let bytes = sync_metadata::canonical_json_bytes(value)?;
    let tmp = path.with_extension(format!("json.tmp.{}", uuid::Uuid::now_v7()));
    {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    sync_parent_dir(path)?;
    Ok(())
}

fn sync_parent_dir(path: &Path) -> Result<()> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x02000000;
        let dir = fs::OpenOptions::new()
            .write(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(parent)?;
        dir.sync_all()?;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let dir = fs::File::open(parent)?;
        dir.sync_all()?;
        Ok(())
    }
}

fn remove_if_present(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}

/// Write (or remove if empty) `.skills-manager/fork-preset-includes.<preset_id>.json`
/// for one preset while caller holds `RepoLock`.
pub(crate) fn write_preset_includes_file_unlocked(
    store: &SkillStore,
    preset_id: &str,
) -> Result<()> {
    let edges = store.in_read_transaction(|conn| list_preset_includes_in_conn(conn, preset_id))?;
    write_preset_includes_entries_unlocked(preset_id, &edges)
}

pub(crate) fn write_preset_includes_entries_unlocked(
    preset_id: &str,
    edges: &[PresetIncludeRecord],
) -> Result<()> {
    let path = includes_file_path(preset_id)?;
    if edges.is_empty() {
        return remove_if_present(&path);
    }
    let meta = PresetIncludesMetaFile {
        schema_version: INCLUDES_SCHEMA_VERSION,
        preset_id: preset_id.to_string(),
        includes: edges
            .iter()
            .map(|edge| PresetIncludeMetaEntry {
                preset_id: edge.included_preset_id.clone(),
                sort_order: edge.sort_order,
            })
            .collect(),
    };
    atomic_write_json(&path, &meta)
}

/// Write all current `preset_includes` files from SQLite and remove files for
/// presets that now have zero includes. Caller holds `RepoLock`.
pub(crate) fn write_all_preset_includes_files_unlocked(store: &SkillStore) -> Result<()> {
    let all_presets = store.get_all_scenarios()?;
    let all_edges = store.in_read_transaction(list_all_preset_includes_in_conn)?;
    let mut by_parent: HashMap<String, Vec<PresetIncludeRecord>> = HashMap::new();
    for edge in all_edges {
        by_parent
            .entry(edge.preset_id.clone())
            .or_default()
            .push(edge);
    }
    for preset in &all_presets {
        let edges = by_parent.get(&preset.id).map(Vec::as_slice).unwrap_or(&[]);
        write_preset_includes_entries_unlocked(&preset.id, edges)?;
    }
    Ok(())
}

/// Remove `fork-preset-includes.<id>.json` files whose `preset_id` no longer
/// exists in `scenarios`. Caller holds `RepoLock`.
pub(crate) fn sweep_orphan_preset_includes_unlocked(store: &SkillStore) -> Result<()> {
    let dir = sync_metadata::metadata_dir();
    if !dir.is_dir() {
        return Ok(());
    }
    let live: HashSet<String> = store
        .get_all_scenarios()?
        .into_iter()
        .map(|s| s.id)
        .collect();
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if let Some(preset_id) = parse_includes_file_name(&name) {
            if !live.contains(preset_id) {
                remove_if_present(&entry.path())?;
            }
        }
    }
    Ok(())
}

/// Clean up `.skills-manager/fork-preset-includes.*.json` after preset
/// `deleted_preset_id` has been deleted from SQLite (removing its own file and
/// stripping the deleted ID from any parent preset's file). Caller holds `RepoLock`.
pub(crate) fn on_preset_deleted_files_unlocked(
    store: &SkillStore,
    deleted_preset_id: &str,
) -> Result<()> {
    if let Ok(path) = includes_file_path(deleted_preset_id) {
        remove_if_present(&path)?;
    }
    // Rewrite any existing `fork-preset-includes.*.json` file on disk that still
    // references `deleted_preset_id`, even if reindex is currently deferred.
    let dir = sync_metadata::metadata_dir();
    if dir.is_dir() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            let Some(parent_id) = parse_includes_file_name(&name) else {
                continue;
            };
            let Ok(raw) = fs::read(entry.path()) else {
                continue;
            };
            let Ok(mut meta) = serde_json::from_slice::<PresetIncludesMetaFile>(&raw) else {
                continue;
            };
            let before_len = meta.includes.len();
            meta.includes.retain(|item| item.preset_id != deleted_preset_id);
            if meta.includes.len() != before_len {
                if meta.includes.is_empty() {
                    remove_if_present(&entry.path())?;
                } else {
                    atomic_write_json(&entry.path(), &meta)?;
                }
            }
            let _ = parent_id;
        }
    }
    if !super::reindex_guard::is_reindex_deferred() {
        write_all_preset_includes_files_unlocked(store)?;
    }
    Ok(())
}

/// Reindex `preset_includes` from `.skills-manager/fork-preset-includes.*.json`
/// inside the active reindex transaction, overlaying deferred local edits and
/// breaking any cross-device merged cycles deterministically without failing
/// startup.
pub(crate) fn reindex_preset_includes_from_metadata_unlocked(
    store: &SkillStore,
    valid_scenario_ids: &HashSet<String>,
    deferred_includes: &BTreeMap<String, Vec<String>>,
    deleted_presets: &BTreeSet<String>,
) -> Result<Vec<PresetCompositionDiagnostic>> {
    let dir = sync_metadata::metadata_dir();
    let mut diagnostics: Vec<PresetCompositionDiagnostic> = Vec::new();
    let mut raw_by_parent: BTreeMap<String, Vec<(i32, String)>> = BTreeMap::new();

    if dir.is_dir() {
        let mut entries: Vec<(String, PathBuf)> = fs::read_dir(&dir)?
            .filter_map(|res| res.ok())
            .filter(|e| e.file_type().is_ok_and(|ft| ft.is_file()))
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().to_string();
                parse_includes_file_name(&name).map(|pid| (pid.to_string(), e.path()))
            })
            .collect();
        entries.sort_by(|a, b| a.0.cmp(&b.0));

        for (file_preset_id, path) in entries {
            if deleted_presets.contains(&file_preset_id) {
                continue;
            }
            let parsed = fs::read(&path)
                .map_err(anyhow::Error::from)
                .and_then(|bytes| {
                    serde_json::from_slice::<PresetIncludesMetaFile>(&bytes)
                        .map_err(anyhow::Error::from)
                });
            let meta = match parsed {
                Ok(meta) => meta,
                Err(err) => {
                    diagnostics.push(PresetCompositionDiagnostic {
                        preset_id: file_preset_id,
                        included_preset_id: None,
                        kind: "unreadable_file".to_string(),
                        message: format!(
                            "Skipped unreadable preset composition file {}: {err}",
                            path.display()
                        ),
                    });
                    continue;
                }
            };
            let parent_id = if meta.preset_id.trim().is_empty() {
                file_preset_id
            } else {
                meta.preset_id
            };
            if deleted_presets.contains(&parent_id) {
                continue;
            }
            let mut children: Vec<(i32, String)> = meta
                .includes
                .into_iter()
                .filter(|item| !deleted_presets.contains(&item.preset_id))
                .map(|item| (item.sort_order, item.preset_id))
                .collect();
            children.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            raw_by_parent.insert(parent_id, children);
        }
    }

    // Overlay deferred local edits made while reindex was deferred.
    for (parent_id, children) in deferred_includes {
        if deleted_presets.contains(parent_id) {
            continue;
        }
        let overlaid: Vec<(i32, String)> = children
            .iter()
            .filter(|cid| !deleted_presets.contains(*cid))
            .enumerate()
            .map(|(idx, cid)| (idx as i32, cid.clone()))
            .collect();
        if overlaid.is_empty() {
            raw_by_parent.remove(parent_id);
        } else {
            raw_by_parent.insert(parent_id.clone(), overlaid);
        }
    }

    // Validate edges incrementally in deterministic `(parent_id, sort_order, child_id)` order.
    let mut accepted_adj: HashMap<String, Vec<String>> = HashMap::new();
    let mut accepted_rows: Vec<(String, String, i32)> = Vec::new();
    let mut accepted_pairs: HashSet<(String, String)> = HashSet::new();

    for (parent_id, children) in &raw_by_parent {
        if !valid_scenario_ids.contains(parent_id) {
            diagnostics.push(PresetCompositionDiagnostic {
                preset_id: parent_id.clone(),
                included_preset_id: None,
                kind: "dangling_preset".to_string(),
                message: format!(
                    "Skipped preset composition file for missing preset '{parent_id}'"
                ),
            });
            continue;
        }
        for (sort_order, child_id) in children {
            if parent_id == child_id {
                diagnostics.push(PresetCompositionDiagnostic {
                    preset_id: parent_id.clone(),
                    included_preset_id: Some(child_id.clone()),
                    kind: "cycle_skipped".to_string(),
                    message: format!(
                        "Skipped self-include on preset '{parent_id}' during sync reindex"
                    ),
                });
                continue;
            }
            if !valid_scenario_ids.contains(child_id) {
                diagnostics.push(PresetCompositionDiagnostic {
                    preset_id: parent_id.clone(),
                    included_preset_id: Some(child_id.clone()),
                    kind: "dangling_preset".to_string(),
                    message: format!(
                        "Skipped preset include '{parent_id}' -> '{child_id}': included preset does not exist"
                    ),
                });
                continue;
            }
            if !accepted_pairs.insert((parent_id.clone(), child_id.clone())) {
                continue;
            }
            if let Some(path) =
                PresetGraphSnapshot::find_path_in_adj(&accepted_adj, child_id, parent_id)
            {
                accepted_pairs.remove(&(parent_id.clone(), child_id.clone()));
                let mut cycle = vec![parent_id.clone()];
                cycle.extend(path);
                diagnostics.push(PresetCompositionDiagnostic {
                    preset_id: parent_id.clone(),
                    included_preset_id: Some(child_id.clone()),
                    kind: "cycle_skipped".to_string(),
                    message: format!(
                        "Skipped cycle-closing preset include during sync reindex: {}",
                        cycle.join(" -> ")
                    ),
                });
                continue;
            }
            accepted_adj
                .entry(parent_id.clone())
                .or_default()
                .push(child_id.clone());
            accepted_rows.push((parent_id.clone(), child_id.clone(), *sort_order));
        }
    }

    let now = chrono::Utc::now().timestamp_millis();
    store.in_write_transaction(|conn| {
        if sqlite_table_exists(conn, "preset_includes")? {
            conn.execute("DELETE FROM preset_includes", [])?;
            for (parent_id, child_id, sort_order) in &accepted_rows {
                conn.execute(
                    "INSERT INTO preset_includes (preset_id, included_preset_id, sort_order, created_at)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![parent_id, child_id, sort_order, now],
                )?;
            }
        }
        save_composition_diagnostics_in_conn(conn, &diagnostics)?;
        Ok(())
    })?;

    // Rewrite any deferred parent files so disk matches the overlaid deferred edits.
    for (parent_id, children) in deferred_includes {
        if deleted_presets.contains(parent_id) || !valid_scenario_ids.contains(parent_id) {
            continue;
        }
        let valid_edges: Vec<PresetIncludeRecord> = accepted_rows
            .iter()
            .filter(|(p, _, _)| p == parent_id)
            .map(|(p, c, order)| PresetIncludeRecord {
                preset_id: p.clone(),
                included_preset_id: c.clone(),
                sort_order: *order,
                created_at: now,
            })
            .collect();
        let _ = children;
        write_preset_includes_entries_unlocked(parent_id, &valid_edges)?;
    }

    if !diagnostics.is_empty() {
        for diag in &diagnostics {
            log::warn!("preset composition reindex: {}", diag.message);
        }
    }

    Ok(diagnostics)
}

/// First-connect clone carry helper called by `core/clone_metadata_carry.rs`:
/// carries local-only `fork-preset-includes.<id>.json` files into `theirs`,
/// remapping local preset IDs through `preset_id_map` (handling same-name merges)
/// and merging into an existing clone file without introducing self-includes or
/// overwriting clone entries.
pub(crate) fn carry_local_preset_includes(
    local_meta_dir: &Path,
    theirs_meta_dir: &Path,
    preset_id_map: &HashMap<String, (String, bool)>,
) -> Result<()> {
    if !local_meta_dir.is_dir() {
        return Ok(());
    }
    let mut local_files: Vec<(String, PathBuf)> = fs::read_dir(local_meta_dir)?
        .filter_map(|res| res.ok())
        .filter(|e| e.file_type().is_ok_and(|ft| ft.is_file()))
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            parse_includes_file_name(&name).map(|pid| (pid.to_string(), e.path()))
        })
        .collect();
    local_files.sort_by(|a, b| a.0.cmp(&b.0));

    for (file_preset_id, src_path) in local_files {
        let bytes = fs::read(&src_path)
            .with_context(|| format!("Failed to read {}", src_path.display()))?;
        let meta: PresetIncludesMetaFile = serde_json::from_slice(&bytes)
            .with_context(|| format!("Invalid preset composition file {}", src_path.display()))?;
        let local_parent = if meta.preset_id.trim().is_empty() {
            file_preset_id
        } else {
            meta.preset_id
        };
        let Some((mapped_parent, parent_from_local)) = preset_id_map.get(&local_parent) else {
            continue;
        };

        let mut carried_children: Vec<(i32, String)> = Vec::new();
        for entry in meta.includes {
            let Some((mapped_child, child_from_local)) = preset_id_map.get(&entry.preset_id) else {
                continue;
            };
            if !*parent_from_local && !*child_from_local {
                continue;
            }
            if mapped_parent == mapped_child {
                continue;
            }
            carried_children.push((entry.sort_order, mapped_child.clone()));
        }
        if carried_children.is_empty() {
            continue;
        }
        carried_children.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

        validate_preset_id_for_file(mapped_parent)?;
        let dst_path = theirs_meta_dir.join(format!(
            "{INCLUDES_FILE_PREFIX}{mapped_parent}{INCLUDES_FILE_SUFFIX}"
        ));

        let mut merged_entries: Vec<PresetIncludeMetaEntry> = if dst_path.is_file() {
            let existing_raw = fs::read(&dst_path)
                .with_context(|| format!("Failed to read {}", dst_path.display()))?;
            match serde_json::from_slice::<PresetIncludesMetaFile>(&existing_raw) {
                Ok(existing) => existing.includes,
                Err(_) => continue,
            }
        } else {
            Vec::new()
        };

        let mut existing_ids: HashSet<String> = merged_entries
            .iter()
            .map(|e| e.preset_id.clone())
            .collect();
        let mut next_order = merged_entries
            .iter()
            .map(|e| e.sort_order)
            .max()
            .map_or(0, |m| m.saturating_add(1));

        let mut changed = false;
        for (_, child_id) in carried_children {
            if existing_ids.insert(child_id.clone()) {
                merged_entries.push(PresetIncludeMetaEntry {
                    preset_id: child_id,
                    sort_order: next_order,
                });
                next_order = next_order.saturating_add(1);
                changed = true;
            }
        }

        if changed {
            let out = PresetIncludesMetaFile {
                schema_version: INCLUDES_SCHEMA_VERSION,
                preset_id: mapped_parent.clone(),
                includes: merged_entries,
            };
            atomic_write_json(&dst_path, &out)?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::central_repo;
    use crate::core::skill_store::SkillRecord;
    use std::sync::MutexGuard;
    use tempfile::TempDir;

    struct CompositionFixture {
        _lock: MutexGuard<'static, ()>,
        store: SkillStore,
        _tmp: TempDir,
    }

    impl Drop for CompositionFixture {
        fn drop(&mut self) {
            central_repo::set_test_base_dir_override(None);
            central_repo::set_test_home_dir_override(None);
            central_repo::set_test_config_path_override(None);
        }
    }

    impl CompositionFixture {
        fn new() -> Self {
            let lock = central_repo::test_base_dir_lock();
            let tmp = tempfile::tempdir().unwrap();
            central_repo::set_test_home_dir_override(Some(tmp.path().join("home")));
            central_repo::set_test_config_path_override(Some(tmp.path().join("config/repo.json")));
            central_repo::set_test_base_dir_override(Some(tmp.path().join("library")));
            fs::create_dir_all(central_repo::skills_dir()).unwrap();
            let store = SkillStore::new(&central_repo::db_path()).unwrap();
            Self {
                _lock: lock,
                store,
                _tmp: tmp,
            }
        }

        fn add_skill(&self, id: &str) {
            let dir = central_repo::skills_dir().join(id);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("SKILL.md"), format!("---\nname: {id}\n---\n")).unwrap();
            self.store
                .insert_skill(&SkillRecord {
                    id: id.to_string(),
                    name: id.to_string(),
                    description: None,
                    source_type: "local".to_string(),
                    source_ref: None,
                    source_ref_resolved: None,
                    source_subpath: None,
                    source_branch: None,
                    source_revision: None,
                    remote_revision: None,
                    central_path: dir.to_string_lossy().to_string(),
                    content_hash: None,
                    enabled: true,
                    created_at: 1,
                    updated_at: 1,
                    status: "ok".to_string(),
                    update_status: "local_only".to_string(),
                    last_checked_at: None,
                    last_check_error: None,
                })
                .unwrap();
        }

        fn add_preset(&self, id: &str, name: &str, sort_order: i32, skills: &[&str]) {
            self.store
                .insert_scenario(&ScenarioRecord {
                    id: id.to_string(),
                    name: name.to_string(),
                    description: None,
                    icon: None,
                    sort_order,
                    created_at: 1,
                    updated_at: 1,
                })
                .unwrap();
            for sk in skills {
                self.store.add_skill_to_scenario(id, sk).unwrap();
            }
        }
    }

    #[test]
    fn dag_resolution_handles_diamonds_and_prevents_self_and_multi_hop_cycles() {
        let fx = CompositionFixture::new();
        for s in ["s-core", "s-a", "s-b", "s-top"] {
            fx.add_skill(s);
        }
        fx.add_preset("p-core", "Core", 0, &["s-core"]);
        fx.add_preset("p-a", "Branch A", 1, &["s-a"]);
        fx.add_preset("p-b", "Branch B", 2, &["s-b"]);
        fx.add_preset("p-top", "Top", 3, &["s-top"]);

        // Diamond: Top -> A -> Core, Top -> B -> Core
        add_preset_include(&fx.store, "p-a", "p-core").unwrap();
        add_preset_include(&fx.store, "p-b", "p-core").unwrap();
        set_preset_includes(&fx.store, "p-top", &["p-a".into(), "p-b".into(), "p-a".into()])
            .unwrap();

        let resolved = resolve_preset_graph(&fx.store, "p-top").unwrap();
        assert_eq!(resolved.direct_skill_ids, ["s-top"]);
        assert_eq!(
            resolved.effective_skill_ids,
            ["s-top", "s-a", "s-core", "s-b"]
        );
        assert_eq!(resolved.included_preset_ids, ["p-a", "p-b"]);
        let core_prov = resolved
            .inherited_skills
            .iter()
            .find(|s| s.skill_id == "s-core")
            .unwrap();
        assert!(!core_prov.direct);
        assert_eq!(core_prov.via_chains.len(), 2);
        assert_eq!(
            core_prov.via_chains[0]
                .iter()
                .map(|r| r.id.as_str())
                .collect::<Vec<_>>(),
            ["p-a", "p-core"]
        );
        assert_eq!(
            core_prov.via_chains[1]
                .iter()
                .map(|r| r.id.as_str())
                .collect::<Vec<_>>(),
            ["p-b", "p-core"]
        );

        // Self-include rejected.
        let self_err = add_preset_include(&fx.store, "p-core", "p-core").unwrap_err();
        assert!(self_err.message.contains("Cycle detected: Core -> Core"));

        // 3-hop cycle rejected (Core -> Top -> A -> Core).
        let cycle_err = add_preset_include(&fx.store, "p-core", "p-top").unwrap_err();
        assert!(cycle_err.message.contains("Cycle detected:"), "{cycle_err}");
        assert!(cycle_err.message.contains("Core"));
        assert!(cycle_err.message.contains("Top"));

        // Portable file written for p-top and deleted when includes cleared.
        let top_file = includes_file_path("p-top").unwrap();
        assert!(top_file.is_file());
        set_preset_includes(&fx.store, "p-top", &[]).unwrap();
        assert!(!top_file.exists());
    }

    #[test]
    fn extract_shared_core_preserves_effective_sets_atomically_and_supports_dry_run() {
        let fx = CompositionFixture::new();
        for s in ["shared-1", "shared-2", "only-a", "only-b", "only-c"] {
            fx.add_skill(s);
        }
        fx.add_preset("p-a", "Persona A", 0, &["shared-1", "shared-2", "only-a"]);
        fx.add_preset("p-b", "Persona B", 1, &["shared-1", "shared-2", "only-b"]);
        fx.add_preset("p-c", "Persona C", 2, &["only-c"]);

        let dry = extract_shared_core_preset(
            &fx.store,
            &ExtractCorePresetOptions {
                name: "persona-core".to_string(),
                description: Some("Shared persona core".to_string()),
                icon: None,
                source_preset_ids: vec!["p-a".into(), "p-b".into(), "p-c".into()],
                min_overlap: Some(2),
                dry_run: true,
            },
        )
        .unwrap();
        assert!(dry.dry_run);
        assert_eq!(dry.created_preset_id, None);
        assert_eq!(dry.extracted_skill_ids, ["shared-1", "shared-2"]);
        assert_eq!(dry.updated_source_preset_ids, ["p-a", "p-b"]);
        assert_eq!(dry.skipped_source_preset_ids, ["p-c"]);
        assert_eq!(dry.removed_direct_membership_count, 4);
        assert_eq!(fx.store.get_all_scenarios().unwrap().len(), 3);

        let applied = extract_shared_core_preset(
            &fx.store,
            &ExtractCorePresetOptions {
                name: "persona-core".to_string(),
                description: Some("Shared persona core".to_string()),
                icon: None,
                source_preset_ids: vec!["p-a".into(), "p-b".into(), "p-c".into()],
                min_overlap: Some(2),
                dry_run: false,
            },
        )
        .unwrap();
        assert!(!applied.dry_run);
        let core_id = applied.created_preset_id.unwrap();
        assert_eq!(
            fx.store.get_skill_ids_for_scenario(&core_id).unwrap(),
            ["shared-1", "shared-2"]
        );
        assert_eq!(fx.store.get_skill_ids_for_scenario("p-a").unwrap(), ["only-a"]);
        assert_eq!(fx.store.get_skill_ids_for_scenario("p-b").unwrap(), ["only-b"]);
        assert_eq!(fx.store.get_skill_ids_for_scenario("p-c").unwrap(), ["only-c"]);

        let eff_a: BTreeSet<_> = resolve_preset_effective_skills(&fx.store, "p-a")
            .unwrap()
            .into_iter()
            .collect();
        let eff_b: BTreeSet<_> = resolve_preset_effective_skills(&fx.store, "p-b")
            .unwrap()
            .into_iter()
            .collect();
        let eff_c: BTreeSet<_> = resolve_preset_effective_skills(&fx.store, "p-c")
            .unwrap()
            .into_iter()
            .collect();
        assert_eq!(
            eff_a,
            BTreeSet::from(["only-a".into(), "shared-1".into(), "shared-2".into()])
        );
        assert_eq!(
            eff_b,
            BTreeSet::from(["only-b".into(), "shared-1".into(), "shared-2".into()])
        );
        assert_eq!(eff_c, BTreeSet::from(["only-c".into()]));

        // Portable sync files exist for p-a and p-b, not p-c.
        assert!(includes_file_path("p-a").unwrap().is_file());
        assert!(includes_file_path("p-b").unwrap().is_file());
        assert!(!includes_file_path("p-c").unwrap().exists());
    }

    #[test]
    fn reindex_breaks_cross_device_merged_cycle_deterministically_and_records_diagnostic() {
        let fx = CompositionFixture::new();
        fx.add_skill("s1");
        fx.add_preset("p-a", "A", 0, &["s1"]);
        fx.add_preset("p-b", "B", 1, &[]);
        sync_metadata::write_all_from_db(&fx.store).unwrap();

        // Simulate cross-device Git merge: device 1 wrote p-a -> p-b, device 2 wrote p-b -> p-a.
        let file_a = includes_file_path("p-a").unwrap();
        let file_b = includes_file_path("p-b").unwrap();
        atomic_write_json(
            &file_a,
            &PresetIncludesMetaFile {
                schema_version: 1,
                preset_id: "p-a".into(),
                includes: vec![PresetIncludeMetaEntry {
                    preset_id: "p-b".into(),
                    sort_order: 0,
                }],
            },
        )
        .unwrap();
        atomic_write_json(
            &file_b,
            &PresetIncludesMetaFile {
                schema_version: 1,
                preset_id: "p-b".into(),
                includes: vec![PresetIncludeMetaEntry {
                    preset_id: "p-a".into(),
                    sort_order: 0,
                }],
            },
        )
        .unwrap();

        // Full reindex succeeds without panicking, keeps p-a -> p-b, skips p-b -> p-a.
        sync_metadata::reindex_from_metadata(&fx.store).unwrap();
        let edges = list_all_preset_includes(&fx.store).unwrap();
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].preset_id, "p-a");
        assert_eq!(edges[0].included_preset_id, "p-b");

        let diags = list_composition_diagnostics(&fx.store).unwrap();
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].kind, "cycle_skipped");
        assert_eq!(diags[0].preset_id, "p-b");
        assert_eq!(diags[0].included_preset_id.as_deref(), Some("p-a"));
    }

    #[test]
    fn deleting_child_preset_cleans_parent_includes_file_and_preview_reports_impact() {
        let fx = CompositionFixture::new();
        fx.add_skill("s-core");
        fx.add_skill("s-leaf");
        fx.add_preset("p-core", "Core", 0, &["s-core"]);
        fx.add_preset("p-leaf", "Leaf", 1, &["s-leaf"]);
        add_preset_include(&fx.store, "p-leaf", "p-core").unwrap();
        sync_metadata::write_all_from_db(&fx.store).unwrap();

        let impact = preview_delete_preset_impact(&fx.store, "p-core").unwrap();
        assert_eq!(impact.parent_presets.len(), 1);
        assert_eq!(impact.parent_presets[0].id, "p-leaf");
        assert!(includes_file_path("p-leaf").unwrap().is_file());

        // Delete the child preset using the real preset deletion path.
        crate::commands::presets::delete_preset_internal(&fx.store, "p-core").unwrap();

        assert!(list_preset_includes(&fx.store, "p-leaf").unwrap().is_empty());
        assert!(
            !includes_file_path("p-leaf").unwrap().exists(),
            "parent's fork-preset-includes file must be removed once empty"
        );
        assert!(!includes_file_path("p-core").unwrap().exists());
    }
}
