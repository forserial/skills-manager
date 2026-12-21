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
use std::path::{Path, PathBuf};

use super::error::AppError;
use super::skill_store::{ScenarioRecord, SkillStore};
use super::sync_metadata::{self, PresetIncludeEditOp};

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
    /// `skill_id ->` bounded acyclic provenance chain examples starting at a bound
    /// preset (e.g. `[[experiencedesigner, cipher, persona-core]]`).
    pub skill_sources: BTreeMap<String, Vec<Vec<PresetSummaryRef>>>,
    /// `skill_id ->` complete, uncapped ordered list of bound/root preset IDs that
    /// supply this skill (directly or transitively) (`CODEX-W9-W1-13`).
    #[serde(default)]
    pub supplying_root_preset_ids_by_skill: BTreeMap<String, Vec<String>>,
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
    /// `true` when `dry_run: false` can execute cleanly (non-empty overlap and at
    /// least 2 eligible source presets); `false` on dry-run previews that apply
    /// would reject (`CODEX-W9-W1-14`).
    pub applicable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inapplicable_reason: Option<String>,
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

pub(crate) struct PresetGraphSnapshot {
    pub(crate) scenario_order: Vec<String>,
    pub(crate) presets_by_id: HashMap<String, ScenarioRecord>,
    pub(crate) direct_skills: HashMap<String, Vec<String>>,
    /// `preset_id -> ordered list of direct included child preset_ids`.
    pub(crate) includes: HashMap<String, Vec<String>>,
    /// `included_preset_id -> parent preset_ids`.
    pub(crate) parents: HashMap<String, Vec<String>>,
}

#[cfg(test)]
static TEST_GRAPH_LOAD_COUNT: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

#[cfg(test)]
pub(crate) fn reset_test_graph_load_count() {
    TEST_GRAPH_LOAD_COUNT.store(0, std::sync::atomic::Ordering::SeqCst);
}

#[cfg(test)]
pub(crate) fn test_graph_load_count() -> usize {
    TEST_GRAPH_LOAD_COUNT.load(std::sync::atomic::Ordering::SeqCst)
}

impl PresetGraphSnapshot {
    pub(crate) fn load(store: &SkillStore) -> Result<Self, AppError> {
        store
            .in_read_transaction(Self::load_in_conn)
            .map_err(AppError::db)
    }

    pub(crate) fn load_in_conn(conn: &Connection) -> rusqlite::Result<Self> {
        #[cfg(test)]
        TEST_GRAPH_LOAD_COUNT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let mut scenario_order = Vec::new();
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
                scenario_order.push(rec.id.clone());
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
            scenario_order,
            presets_by_id,
            direct_skills,
            includes,
            parents,
        })
    }

    pub(crate) fn summary(&self, id: &str) -> PresetSummaryRef {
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

    pub(crate) fn display_name<'a>(&'a self, id: &'a str) -> &'a str {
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

    pub(crate) fn resolve_single(&self, preset_id: &str) -> Result<ResolvedPresetGraph, AppError> {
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

        // Iterative deterministic DFS over included children collecting effective
        // skills and bounded minimal acyclic provenance chains without risking
        // stack overflow or O(N^2) path allocations on deep sparse chains
        // (`CODEX-W9-W1-19`).
        let mut effective_order: Vec<String> = direct_skill_ids.clone();
        let mut effective_seen: HashSet<String> = direct_skill_ids.iter().cloned().collect();
        let mut via_chains_by_skill: BTreeMap<String, Vec<Vec<PresetSummaryRef>>> = BTreeMap::new();

        self.walk_descendants_iterative(
            preset_id,
            &mut effective_order,
            &mut effective_seen,
            &mut via_chains_by_skill,
            None,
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

    /// Explicit-stack iterative DFS over `root_id`'s descendants.
    ///
    /// - Avoids recursion so deep valid chains cannot overflow worker stacks.
    /// - Materializes `Vec<PresetSummaryRef>` lazily ONLY when a skill on the
    ///   current node actually needs another provenance chain example
    ///   (`CODEX-W9-W1-19`).
    /// - Tracks every reachable skill against `root_suppliers` completely
    ///   separately from the `MAX_PROVENANCE_PATHS_PER_SKILL` chain cap
    ///   (`CODEX-W9-W1-13`).
    fn walk_descendants_iterative(
        &self,
        root_id: &str,
        effective_order: &mut Vec<String>,
        effective_seen: &mut HashSet<String>,
        via_chains_by_skill: &mut BTreeMap<String, Vec<Vec<PresetSummaryRef>>>,
        mut root_suppliers: Option<(&str, &mut BTreeMap<String, Vec<String>>)>,
        include_root_in_chain: bool,
    ) {
        struct DfsFrame {
            preset_id: String,
            next_child_idx: usize,
        }

        let mut stack: Vec<DfsFrame> = vec![DfsFrame {
            preset_id: root_id.to_string(),
            next_child_idx: 0,
        }];
        let mut active_path: Vec<String> = vec![root_id.to_string()];
        let mut active_set: HashSet<String> = HashSet::from([root_id.to_string()]);
        let mut expanded_visits: HashMap<String, usize> = HashMap::new();
        let mut supplied_for_this_root: HashSet<String> = HashSet::new();

        while let Some(top) = stack.last_mut() {
            let next_child = self
                .includes
                .get(&top.preset_id)
                .and_then(|children| children.get(top.next_child_idx))
                .cloned();
            if let Some(child_id) = next_child {
                top.next_child_idx += 1;
                if !active_set.insert(child_id.clone()) {
                    // Defensive cycle guard in case raw SQL ever introduced a loop.
                    continue;
                }
                let visits = expanded_visits.entry(child_id.clone()).or_insert(0);
                if *visits >= MAX_PROVENANCE_PATHS_PER_SKILL {
                    active_set.remove(&child_id);
                    continue;
                }
                *visits += 1;
                active_path.push(child_id.clone());

                if let Some(child_skills) = self.direct_skills.get(&child_id) {
                    let mut materialized_chain: Option<Vec<PresetSummaryRef>> = None;
                    for skill_id in child_skills {
                        if effective_seen.insert(skill_id.clone()) {
                            effective_order.push(skill_id.clone());
                        }
                        if let Some((root_ref, ref mut suppliers_map)) = root_suppliers {
                            if supplied_for_this_root.insert(skill_id.clone()) {
                                let entry = suppliers_map.entry(skill_id.clone()).or_default();
                                if !entry.iter().any(|id| id == root_ref) {
                                    entry.push(root_ref.to_string());
                                }
                            }
                        }
                        let chains = via_chains_by_skill.entry(skill_id.clone()).or_default();
                        if chains.len() < MAX_PROVENANCE_PATHS_PER_SKILL {
                            let chain = materialized_chain.get_or_insert_with(|| {
                                let slice = if include_root_in_chain {
                                    &active_path[..]
                                } else {
                                    &active_path[1..]
                                };
                                slice.iter().map(|id| self.summary(id)).collect()
                            });
                            if !chains.contains(chain) {
                                chains.push(chain.clone());
                            }
                        }
                    }
                }

                stack.push(DfsFrame {
                    preset_id: child_id,
                    next_child_idx: 0,
                });
            } else {
                let finished = stack.pop().expect("non-empty DFS stack");
                if stack.is_empty() {
                    break;
                }
                active_path.pop();
                active_set.remove(&finished.preset_id);
            }
        }
    }

    pub(crate) fn resolve_union(&self, preset_ids: &[String]) -> PresetUnionProvenance {
        let mut effective_order: Vec<String> = Vec::new();
        let mut effective_seen: HashSet<String> = HashSet::new();
        let mut skill_sources: BTreeMap<String, Vec<Vec<PresetSummaryRef>>> = BTreeMap::new();
        let mut supplying_root_preset_ids_by_skill: BTreeMap<String, Vec<String>> =
            BTreeMap::new();

        let mut seen_roots: HashSet<&str> = HashSet::new();
        for root_id in preset_ids {
            if !seen_roots.insert(root_id.as_str()) {
                continue;
            }
            if !self.presets_by_id.contains_key(root_id) {
                continue;
            }
            let mut root_chain_cache: Option<Vec<PresetSummaryRef>> = None;
            if let Some(direct) = self.direct_skills.get(root_id) {
                for skill_id in direct {
                    if effective_seen.insert(skill_id.clone()) {
                        effective_order.push(skill_id.clone());
                    }
                    let suppliers = supplying_root_preset_ids_by_skill
                        .entry(skill_id.clone())
                        .or_default();
                    if !suppliers.iter().any(|id| id == root_id) {
                        suppliers.push(root_id.clone());
                    }
                    let chains = skill_sources.entry(skill_id.clone()).or_default();
                    if chains.len() < MAX_PROVENANCE_PATHS_PER_SKILL {
                        let root_chain =
                            root_chain_cache.get_or_insert_with(|| vec![self.summary(root_id)]);
                        if !chains.contains(root_chain) {
                            chains.push(root_chain.clone());
                        }
                    }
                }
            }

            self.walk_descendants_iterative(
                root_id,
                &mut effective_order,
                &mut effective_seen,
                &mut skill_sources,
                Some((root_id.as_str(), &mut supplying_root_preset_ids_by_skill)),
                true,
            );
        }

        PresetUnionProvenance {
            effective_skill_ids: effective_order,
            skill_sources,
            supplying_root_preset_ids_by_skill,
        }
    }

    /// Exhaustively map every effective skill of `preset_id` (both direct-only
    /// skills and transitively inherited skills) to EVERY owning preset ID
    /// reachable in `preset_id`'s composition DAG, visiting each reachable
    /// preset once with no 8-chain cap (`AGY-W9-W2-3`, `CODEX-W9-W2-5`).
    pub(crate) fn supplying_preset_ids_by_skill(
        &self,
        preset_id: &str,
    ) -> BTreeMap<String, Vec<String>> {
        let mut owners_by_skill: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut visited: HashSet<&str> = HashSet::new();
        let mut stack: Vec<&str> = vec![preset_id];

        while let Some(curr) = stack.pop() {
            if !visited.insert(curr) {
                continue;
            }
            if let Some(skills) = self.direct_skills.get(curr) {
                for skill_id in skills {
                    let entry = owners_by_skill.entry(skill_id.clone()).or_default();
                    if !entry.iter().any(|id| id == curr) {
                        entry.push(curr.to_string());
                    }
                }
            }
            if let Some(children) = self.includes.get(curr) {
                for child in children.iter().rev() {
                    if !visited.contains(child.as_str()) {
                        stack.push(child.as_str());
                    }
                }
            }
        }

        owners_by_skill
    }

    /// Compute every preset's effective skill count iteratively over condensed
    /// SCCs with reference-counted child-set release and zero-copy ownership
    /// transfer (`CODEX-W9-W2-4`).
    ///
    /// On an `n`-preset chain with 1 distinct direct skill per preset, each
    /// child's `HashSet<u32>` is moved in `O(1)` into its sole parent and
    /// immediately released from `memo`, bounding peak retained elements to
    /// `O(n)` instead of `n(n + 1) / 2` and total runtime to `O(n)`.
    pub(crate) fn effective_skill_counts(&self) -> HashMap<String, usize> {
        self.effective_skill_counts_with_peak_memo().0
    }

    pub(crate) fn effective_skill_counts_with_peak_memo(&self) -> (HashMap<String, usize>, usize) {
        let n = self.scenario_order.len();
        if n == 0 {
            return (HashMap::new(), 0);
        }

        let mut id_to_idx: HashMap<&str, usize> = HashMap::with_capacity(n);
        for (idx, pid) in self.scenario_order.iter().enumerate() {
            id_to_idx.insert(pid.as_str(), idx);
        }

        let mut skill_intern: HashMap<&str, u32> = HashMap::new();
        let mut next_skill_idx = 0u32;
        let mut direct_interned: Vec<Vec<u32>> = vec![Vec::new(); n];
        for (pid, skills) in &self.direct_skills {
            let Some(&node_idx) = id_to_idx.get(pid.as_str()) else {
                continue;
            };
            let mut ids: Vec<u32> = Vec::with_capacity(skills.len());
            for s in skills {
                let idx = if let Some(&existing) = skill_intern.get(s.as_str()) {
                    existing
                } else {
                    let idx = next_skill_idx;
                    next_skill_idx += 1;
                    skill_intern.insert(s.as_str(), idx);
                    idx
                };
                ids.push(idx);
            }
            ids.sort_unstable();
            ids.dedup();
            direct_interned[node_idx] = ids;
        }

        let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
        for (pid, children) in &self.includes {
            let Some(&u) = id_to_idx.get(pid.as_str()) else {
                continue;
            };
            for child in children {
                if let Some(&v) = id_to_idx.get(child.as_str()) {
                    adj[u].push(v);
                }
            }
        }

        // Iterative Tarjan SCC emits strongly connected components in reverse
        // topological order (children SCCs before parent SCCs), handling both
        // valid DAGs and any defensive raw-SQL cycle without recursion.
        let mut disc: Vec<usize> = vec![usize::MAX; n];
        let mut low: Vec<usize> = vec![0; n];
        let mut on_stack: Vec<bool> = vec![false; n];
        let mut tarjan_stack: Vec<usize> = Vec::new();
        let mut scc_of: Vec<usize> = vec![usize::MAX; n];
        let mut sccs: Vec<Vec<usize>> = Vec::new();
        let mut timer = 0usize;

        for start in 0..n {
            if disc[start] != usize::MAX {
                continue;
            }
            let mut call_stack: Vec<(usize, usize)> = vec![(start, 0)];
            disc[start] = timer;
            low[start] = timer;
            timer += 1;
            tarjan_stack.push(start);
            on_stack[start] = true;

            while let Some((u, next_edge)) = call_stack.last_mut() {
                let u = *u;
                if *next_edge < adj[u].len() {
                    let v = adj[u][*next_edge];
                    *next_edge += 1;
                    if disc[v] == usize::MAX {
                        disc[v] = timer;
                        low[v] = timer;
                        timer += 1;
                        tarjan_stack.push(v);
                        on_stack[v] = true;
                        call_stack.push((v, 0));
                    } else if on_stack[v] {
                        low[u] = low[u].min(disc[v]);
                    }
                } else {
                    if low[u] == disc[u] {
                        let scc_id = sccs.len();
                        let mut members = Vec::new();
                        while let Some(w) = tarjan_stack.pop() {
                            on_stack[w] = false;
                            scc_of[w] = scc_id;
                            members.push(w);
                            if w == u {
                                break;
                            }
                        }
                        sccs.push(members);
                    }
                    call_stack.pop();
                    if let Some(&(parent, _)) = call_stack.last() {
                        low[parent] = low[parent].min(low[u]);
                    }
                }
            }
        }

        // Build deduplicated condensed DAG edges (`scc_children`) and exact
        // parent-consumer reference counts (`remaining_consumers`).
        let scc_count = sccs.len();
        let mut scc_children: Vec<Vec<usize>> = vec![Vec::new(); scc_count];
        let mut remaining_consumers: Vec<usize> = vec![0; scc_count];
        for (scc_id, members) in sccs.iter().enumerate() {
            let mut children = Vec::new();
            for &u in members {
                for &v in &adj[u] {
                    let child_scc = scc_of[v];
                    if child_scc != scc_id {
                        children.push(child_scc);
                    }
                }
            }
            children.sort_unstable();
            children.dedup();
            for &c in &children {
                remaining_consumers[c] += 1;
            }
            scc_children[scc_id] = children;
        }

        // Consume SCCs in bottom-up topological order (`0..scc_count`), moving
        // the largest last-referenced child set in O(1) and freeing every child
        // set as soon as its last parent consumer reads it.
        let mut memo: HashMap<usize, HashSet<u32>> = HashMap::new();
        let mut current_memo_elements = 0usize;
        let mut peak_memo_elements = 0usize;
        let mut counts: HashMap<String, usize> = HashMap::with_capacity(n);

        for (scc_id, members) in sccs.iter().enumerate() {
            let mut merged: HashSet<u32> = HashSet::new();
            for &child_scc in &scc_children[scc_id] {
                remaining_consumers[child_scc] -= 1;
                if remaining_consumers[child_scc] == 0 {
                    if let Some(mut child_set) = memo.remove(&child_scc) {
                        current_memo_elements = current_memo_elements.saturating_sub(child_set.len());
                        if child_set.len() > merged.len() {
                            std::mem::swap(&mut merged, &mut child_set);
                        }
                        merged.extend(child_set);
                    }
                } else if let Some(child_set) = memo.get(&child_scc) {
                    merged.reserve(child_set.len());
                    merged.extend(child_set.iter().copied());
                }
            }
            for &u in members {
                merged.extend(direct_interned[u].iter().copied());
            }

            let eff_count = merged.len();
            for &u in members {
                counts.insert(self.scenario_order[u].clone(), eff_count);
            }

            if remaining_consumers[scc_id] > 0 {
                current_memo_elements += merged.len();
                peak_memo_elements = peak_memo_elements.max(current_memo_elements);
                memo.insert(scc_id, merged);
            }
        }

        (counts, peak_memo_elements)
    }
}

/// Consistent single-transaction row describing one preset for list, tray, and
/// tree views (`CODEX-W9-W2-4`, `CODEX-W9-W2-8`).
#[derive(Debug, Clone)]
pub struct PresetListSnapshotItem {
    pub scenario: ScenarioRecord,
    pub active: bool,
    pub direct_skill_count: usize,
    pub effective_skill_count: usize,
    pub included_preset_ids: Vec<String>,
    pub included_by_preset_ids: Vec<String>,
    pub bound_target_count: usize,
}

/// Read scenarios, direct memberships, composition edges, active marker, and
/// target binding counts inside ONE SQLite read transaction (`BEGIN DEFERRED`)
/// so concurrent preset deletions can never produce phantom zero-skill entries
/// (`CODEX-W9-W2-8`), and without retaining `O(|V|^2)` transitive ancestor
/// vectors (`CODEX-W9-W2-4`).
pub fn load_preset_list_snapshot(
    store: &SkillStore,
) -> Result<Vec<PresetListSnapshotItem>, AppError> {
    let (active_id, graph, bound_counts) = store
        .in_read_transaction(|conn| {
            let active_id: Option<String> = if sqlite_table_exists(conn, "active_scenario")? {
                use rusqlite::OptionalExtension;
                conn.query_row(
                    "SELECT scenario_id FROM active_scenario WHERE key = 'current'",
                    [],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()?
                .flatten()
            } else {
                None
            };

            let graph = PresetGraphSnapshot::load_in_conn(conn)?;

            let mut bound_counts: HashMap<String, usize> = HashMap::new();
            if sqlite_table_exists(conn, "target_preset_bindings")? {
                let mut stmt = conn.prepare_cached(
                    "SELECT preset_id, COUNT(*) FROM target_preset_bindings GROUP BY preset_id",
                )?;
                let rows = stmt.query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
                })?;
                for row in rows {
                    let (pid, cnt) = row?;
                    bound_counts.insert(pid, cnt.max(0) as usize);
                }
            }

            Ok((active_id, graph, bound_counts))
        })
        .map_err(AppError::db)?;

    let effective_counts = graph.effective_skill_counts();
    let mut items = Vec::with_capacity(graph.scenario_order.len());
    for pid in &graph.scenario_order {
        let Some(scenario) = graph.presets_by_id.get(pid) else {
            continue;
        };
        let direct_skill_count = graph.direct_skills.get(pid).map(Vec::len).unwrap_or(0);
        let effective_skill_count = effective_counts
            .get(pid)
            .copied()
            .unwrap_or(direct_skill_count);
        items.push(PresetListSnapshotItem {
            active: active_id.as_deref() == Some(pid.as_str()),
            direct_skill_count,
            effective_skill_count,
            included_preset_ids: graph.includes.get(pid).cloned().unwrap_or_default(),
            included_by_preset_ids: graph.parents.get(pid).cloned().unwrap_or_default(),
            bound_target_count: bound_counts.get(pid).copied().unwrap_or(0),
            scenario: scenario.clone(),
        });
    }

    Ok(items)
}

// ── Public Resolution & Impact Helpers ──

pub fn resolve_preset_graph(
    store: &SkillStore,
    preset_id: &str,
) -> Result<ResolvedPresetGraph, AppError> {
    let snapshot = PresetGraphSnapshot::load(store)?;
    snapshot.resolve_single(preset_id)
}

/// Resolve every preset's composed graph from a single SQLite snapshot,
/// avoiding N+1 graph reloads in batch list/tree views (`AGY-W9-W2-7`,
/// `CODEX-W9-W2-8`).
pub fn resolve_all_preset_graphs(
    store: &SkillStore,
) -> Result<HashMap<String, ResolvedPresetGraph>, AppError> {
    let snapshot = PresetGraphSnapshot::load(store)?;
    let mut out = HashMap::with_capacity(snapshot.presets_by_id.len());
    for preset_id in snapshot.presets_by_id.keys() {
        out.insert(preset_id.clone(), snapshot.resolve_single(preset_id)?);
    }
    Ok(out)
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

#[cfg(test)]
std::thread_local! {
    /// Deterministic publication fault-injection counter for testing rollback
    /// recovery (`CODEX-W9-W1-1`): when set to `Some(n)`, the `n`-th (1-based)
    /// publication checkpoint returns a simulated I/O error.
    static TEST_FAIL_PUBLISH_AT_STEP: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
    static TEST_PUBLISH_STEP_COUNTER: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn check_test_publish_fault(step_label: &str) -> Result<()> {
    let fail_at = TEST_FAIL_PUBLISH_AT_STEP.with(std::cell::Cell::get);
    if let Some(target_step) = fail_at {
        let current = TEST_PUBLISH_STEP_COUNTER.with(|c| {
            let next = c.get() + 1;
            c.set(next);
            next
        });
        if current == target_step {
            bail!("simulated metadata publication failure at step {current} ({step_label})");
        }
    }
    Ok(())
}

#[cfg(not(test))]
#[inline]
fn check_test_publish_fault(_step_label: &str) -> Result<()> {
    Ok(())
}

#[derive(Debug, Clone, Serialize)]
pub struct BatchIncludeMutationResult {
    pub changed_preset_ids: Vec<String>,
    pub included_preset_ids: Vec<String>,
    pub effective_skill_count_before: usize,
    pub effective_skill_count_after: usize,
}

enum IncludeMutationOp<'a> {
    Set(&'a [String]),
    AddMany(&'a [String]),
    RemoveMany(&'a [String]),
}

/// Returns true when `meta` (obtained via `fs::symlink_metadata`) represents
/// a symlink or, on Windows, any NTFS reparse point (including directory
/// junctions).
fn is_symlink_or_reparse(meta: &fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Verify that a metadata directory, if present, is a plain real directory
/// (never a symlink, Windows junction/reparse point, or non-directory),
/// propagating any unexpected I/O error other than `NotFound`.
/// Returns `Ok(true)` if the real directory exists, `Ok(false)` if absent.
fn preflight_real_metadata_dir(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if is_symlink_or_reparse(&meta) || !meta.is_dir() {
                bail!(
                    "Refusing metadata operation: '{}' is a symlink, junction, or non-directory",
                    path.display()
                );
            }
            Ok(true)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err).with_context(|| format!("Failed to inspect '{}'", path.display())),
    }
}

/// Remove a regular file without following symlinks or reparse points.
/// Refuses to remove a symlink, junction, or directory.
fn remove_regular_file_no_follow(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if is_symlink_or_reparse(&meta) || !meta.is_file() {
                bail!(
                    "Refusing rollback removal: '{}' is not a regular file",
                    path.display()
                );
            }
            remove_if_present(path)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).with_context(|| format!("Failed to inspect '{}'", path.display())),
    }
}

/// Remove a real empty directory without following symlinks or reparse points.
fn remove_empty_dir_no_follow(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if is_symlink_or_reparse(&meta) || !meta.is_dir() {
                return Ok(());
            }
            match fs::remove_dir(path) {
                Ok(()) => Ok(()),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(_) => Ok(()),
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).with_context(|| format!("Failed to inspect '{}'", path.display())),
    }
}

/// Check whether `path` is absent on disk without following symlinks or
/// reparse points, propagating any unexpected I/O error other than `NotFound`.
/// Uses OS filesystem lookup (not lexical map comparison) so case-variant
/// pre-existing aliases on case-insensitive volumes return `Ok(false)`.
fn path_absent_no_follow(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(false),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(err) => Err(err).with_context(|| format!("Failed to inspect '{}'", path.display())),
    }
}

/// Snapshot raw file bytes for rollback if a multi-step metadata write fails
/// (`CODEX-W9-W1-1`). Missing files are recorded as `None` (removed on rollback).
/// Rejects symlinks, junctions/reparse points, and non-regular files fail-closed.
fn snapshot_regular_file(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if is_symlink_or_reparse(&meta) || !meta.is_file() {
                bail!(
                    "Refusing metadata operation: '{}' is a symlink, junction, or non-regular file",
                    path.display()
                );
            }
            Ok(Some(fs::read(path)?))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

fn restore_snapshot_file(path: &Path, prior: Option<&[u8]>) -> Result<()> {
    match prior {
        Some(bytes) => {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            if let Ok(meta) = fs::symlink_metadata(path) {
                if !is_symlink_or_reparse(&meta)
                    && meta.is_file()
                    && fs::read(path).ok().as_deref() == Some(bytes)
                {
                    return Ok(());
                }
            }
            let tmp = path.with_extension(format!("rollback.tmp.{}", uuid::Uuid::now_v7()));
            fs::write(&tmp, bytes)?;
            fs::rename(&tmp, path)?;
            Ok(())
        }
        None => remove_regular_file_no_follow(path),
    }
}

fn compute_include_mutation_plan(
    snapshot: &PresetGraphSnapshot,
    pid: &str,
    current_ids: &[String],
    op: &IncludeMutationOp<'_>,
) -> Result<(Vec<String>, Vec<String>, Vec<PresetIncludeEditOp>), AppError> {
    let mut changed_ids: Vec<String> = Vec::new();
    let (requested, deferred_ops): (Vec<String>, Vec<PresetIncludeEditOp>) = match *op {
        IncludeMutationOp::Set(ids) => {
            let mut seen = HashSet::new();
            let mut deduped = Vec::new();
            for raw in ids {
                let t = raw.trim();
                if !t.is_empty() && seen.insert(t.to_string()) {
                    deduped.push(t.to_string());
                }
            }
            for id in &deduped {
                if !current_ids.contains(id) {
                    changed_ids.push(id.clone());
                }
            }
            for id in current_ids {
                if !deduped.contains(id) {
                    changed_ids.push(id.clone());
                }
            }
            (
                deduped.clone(),
                vec![PresetIncludeEditOp::Set {
                    included_ids: deduped,
                }],
            )
        }
        IncludeMutationOp::AddMany(children) => {
            let mut next = current_ids.to_vec();
            let mut ops = Vec::new();
            let mut seen_req = HashSet::new();
            for child in children {
                let trimmed = child.trim().to_string();
                if trimmed.is_empty() || !seen_req.insert(trimmed.clone()) {
                    continue;
                }
                if !next.iter().any(|id| id == &trimmed) {
                    next.push(trimmed.clone());
                    changed_ids.push(trimmed.clone());
                }
                ops.push(PresetIncludeEditOp::Add {
                    included_preset_id: trimmed,
                });
            }
            (next, ops)
        }
        IncludeMutationOp::RemoveMany(children) => {
            let mut remove_set = HashSet::new();
            let mut ops = Vec::new();
            for child in children {
                let trimmed = child.trim().to_string();
                if trimmed.is_empty() || !remove_set.insert(trimmed.clone()) {
                    continue;
                }
                if current_ids.iter().any(|id| id == &trimmed) {
                    changed_ids.push(trimmed.clone());
                }
                ops.push(PresetIncludeEditOp::Remove {
                    included_preset_id: trimmed,
                });
            }
            let next: Vec<String> = current_ids
                .iter()
                .filter(|id| !remove_set.contains(id.as_str()))
                .cloned()
                .collect();
            (next, ops)
        }
    };

    let validated = validate_candidate_includes(snapshot, pid, &requested)?;
    let deferred_ops = match *op {
        IncludeMutationOp::Set(_) => vec![PresetIncludeEditOp::Set {
            included_ids: validated.clone(),
        }],
        _ => deferred_ops,
    };

    Ok((validated, changed_ids, deferred_ops))
}

fn projected_effective_skill_count(
    snapshot: &PresetGraphSnapshot,
    pid: &str,
    included_ids: &[String],
) -> usize {
    let mut eff: HashSet<String> = snapshot
        .direct_skills
        .get(pid)
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .collect();
    if !included_ids.is_empty() {
        let union = snapshot.resolve_union(included_ids);
        eff.extend(union.effective_skill_ids);
    }
    eff.len()
}

fn mutate_preset_includes_with_result(
    store: &SkillStore,
    preset_id: &str,
    op: IncludeMutationOp<'_>,
    dry_run: bool,
) -> Result<BatchIncludeMutationResult, AppError> {
    let pid = preset_id.to_string();

    if dry_run {
        let snapshot = PresetGraphSnapshot::load(store)?;
        let before_resolved = snapshot.resolve_single(&pid)?;
        let current_ids = before_resolved.included_preset_ids.clone();
        let (validated, changed_preset_ids, _) =
            compute_include_mutation_plan(&snapshot, &pid, &current_ids, &op)?;
        let effective_after = projected_effective_skill_count(&snapshot, &pid, &validated);
        return Ok(BatchIncludeMutationResult {
            changed_preset_ids,
            included_preset_ids: validated,
            effective_skill_count_before: before_resolved.effective_skill_ids.len(),
            effective_skill_count_after: effective_after,
        });
    }

    sync_metadata::with_repo_lock("mutate preset includes", || {
        let snapshot = PresetGraphSnapshot::load(store).map_err(|e| anyhow::anyhow!("{e}"))?;
        let before_resolved = snapshot
            .resolve_single(&pid)
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        let prior_edges =
            store.in_read_transaction(|conn| list_preset_includes_in_conn(conn, &pid))?;
        let current_ids: Vec<String> = prior_edges
            .iter()
            .map(|e| e.included_preset_id.clone())
            .collect();

        let (validated, changed_preset_ids, deferred_ops) =
            compute_include_mutation_plan(&snapshot, &pid, &current_ids, &op)
                .map_err(|e| anyhow::anyhow!("{e}"))?;

        // Snapshot prior disk state so a publication error leaves SQLite,
        // `.skills-manager/`, and `DeferredEdits` in the exact pre-edit state.
        let deferred_path = sync_metadata::deferred_edits_path();
        let prior_deferred = snapshot_regular_file(&deferred_path)?;
        let includes_path = includes_file_path(&pid)?;
        let prior_includes_file = snapshot_regular_file(&includes_path)?;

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

        let publish_res = check_test_publish_fault("preset_includes").and_then(|()| {
            sync_metadata::write_preset_includes_edits_unlocked(store, &pid, deferred_ops)
        });
        if let Err(pub_err) = publish_res {
            // Roll back SQLite and disk artifacts to exact pre-mutation state;
            // surface any rollback failure explicitly so compensation never fails silently (`CODEX-W9-W1-1`).
            let mut rollback_errs: Vec<String> = Vec::new();
            if let Err(err) = store.in_write_transaction(|conn| {
                conn.execute(
                    "DELETE FROM preset_includes WHERE preset_id = ?1",
                    params![pid],
                )?;
                for edge in &prior_edges {
                    conn.execute(
                        "INSERT INTO preset_includes (preset_id, included_preset_id, sort_order, created_at)
                         VALUES (?1, ?2, ?3, ?4)",
                        params![
                            edge.preset_id,
                            edge.included_preset_id,
                            edge.sort_order,
                            edge.created_at
                        ],
                    )?;
                }
                Ok(())
            }) {
                rollback_errs.push(format!("sqlite rollback failed: {err:#}"));
            }
            if let Err(err) = restore_snapshot_file(&includes_path, prior_includes_file.as_deref()) {
                rollback_errs.push(format!("includes file restore failed: {err:#}"));
            }
            if let Err(err) = restore_snapshot_file(&deferred_path, prior_deferred.as_deref()) {
                rollback_errs.push(format!("deferred edits restore failed: {err:#}"));
            }
            if !rollback_errs.is_empty() {
                return Err(anyhow::anyhow!(
                    "{pub_err:#}; rollback errors: {}",
                    rollback_errs.join("; ")
                ));
            }
            return Err(pub_err);
        }

        let effective_after = projected_effective_skill_count(&snapshot, &pid, &validated);
        Ok(BatchIncludeMutationResult {
            changed_preset_ids,
            included_preset_ids: validated,
            effective_skill_count_before: before_resolved.effective_skill_ids.len(),
            effective_skill_count_after: effective_after,
        })
    })
    .map_err(map_composition_err)
}

pub fn add_preset_includes(
    store: &SkillStore,
    preset_id: &str,
    included_preset_ids: &[String],
    dry_run: bool,
) -> Result<BatchIncludeMutationResult, AppError> {
    mutate_preset_includes_with_result(
        store,
        preset_id,
        IncludeMutationOp::AddMany(included_preset_ids),
        dry_run,
    )
}

pub fn remove_preset_includes(
    store: &SkillStore,
    preset_id: &str,
    included_preset_ids: &[String],
    dry_run: bool,
) -> Result<BatchIncludeMutationResult, AppError> {
    mutate_preset_includes_with_result(
        store,
        preset_id,
        IncludeMutationOp::RemoveMany(included_preset_ids),
        dry_run,
    )
}

pub fn add_preset_include(
    store: &SkillStore,
    preset_id: &str,
    included_preset_id: &str,
) -> Result<(), AppError> {
    let single = [included_preset_id.to_string()];
    add_preset_includes(store, preset_id, &single, false).map(|_| ())
}

pub fn remove_preset_include(
    store: &SkillStore,
    preset_id: &str,
    included_preset_id: &str,
) -> Result<(), AppError> {
    let single = [included_preset_id.to_string()];
    remove_preset_includes(store, preset_id, &single, false).map(|_| ())
}

pub fn set_preset_includes(
    store: &SkillStore,
    preset_id: &str,
    included_preset_ids: &[String],
) -> Result<(), AppError> {
    mutate_preset_includes_with_result(
        store,
        preset_id,
        IncludeMutationOp::Set(included_preset_ids),
        false,
    )
    .map(|_| ())
}

/// Atomically extract shared direct skills from `source_preset_ids` into a new
/// core preset and replace those direct memberships with `preset_includes`
/// edges while guaranteeing `Effective_before(source_i) == Effective_after(source_i)`
/// and full SQLite + `.skills-manager/` rollback on any publication failure
/// (`CODEX-W9-W1-1`, `CODEX-W9-W1-14`).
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
                inapplicable_reason: Some(format!(
                    "No direct skills appear in at least {min_overlap} of the selected source presets"
                )),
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

        let inapplicable_reason = if eligible_source_ids.len() < 2 {
            Some(format!(
                "Fewer than 2 selected source presets contain all {} shared skill(s) without altering effective membership; narrow the source presets or raise min_overlap",
                extracted_skill_ids.len()
            ))
        } else {
            None
        };

        Ok(ExtractCorePlan {
            extracted_skill_ids,
            eligible_source_ids,
            skipped_source_ids,
            removed_direct_membership_count,
            inapplicable_reason,
        })
    };

    if opts.dry_run {
        let snapshot = PresetGraphSnapshot::load(store)?;
        let planned = plan(&snapshot)?;
        return Ok(ExtractCorePresetResult {
            dry_run: true,
            applicable: planned.inapplicable_reason.is_none(),
            inapplicable_reason: planned.inapplicable_reason,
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
        let before_snapshot =
            PresetGraphSnapshot::load(store).map_err(|e| anyhow::anyhow!("{e}"))?;
        let planned = plan(&before_snapshot).map_err(|e| anyhow::anyhow!("{e}"))?;

        if let Some(reason) = planned.inapplicable_reason.as_deref() {
            bail!("{reason}");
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

        // Capture full pre-extraction SQLite rows & metadata files for touched
        // source presets so any publication failure rolls back SQLite, disk, and
        // DeferredEdits cleanly (`CODEX-W9-W1-1`).
        let extracted_set: HashSet<&str> = planned
            .extracted_skill_ids
            .iter()
            .map(String::as_str)
            .collect();
        let (prior_memberships, prior_toggles, prior_includes) = store.in_read_transaction(|conn| {
            let mut memberships: Vec<(String, String, i64, i32)> = Vec::new();
            let mut toggles: Vec<(String, String, String, i32, i64)> = Vec::new();
            let mut includes: BTreeMap<String, Vec<PresetIncludeRecord>> = BTreeMap::new();
            for sid in &planned.eligible_source_ids {
                let mut m_stmt = conn.prepare(
                    "SELECT scenario_id, skill_id, added_at, sort_order
                     FROM scenario_skills WHERE scenario_id = ?1",
                )?;
                let m_rows = m_stmt.query_map(params![sid], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, i32>(3)?,
                    ))
                })?;
                for row in m_rows {
                    let item = row?;
                    if extracted_set.contains(item.1.as_str()) {
                        memberships.push(item);
                    }
                }
                if sqlite_table_exists(conn, "scenario_skill_tools")? {
                    let mut t_stmt = conn.prepare(
                        "SELECT scenario_id, skill_id, tool, enabled, updated_at
                         FROM scenario_skill_tools WHERE scenario_id = ?1",
                    )?;
                    let t_rows = t_stmt.query_map(params![sid], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, i32>(3)?,
                            row.get::<_, i64>(4)?,
                        ))
                    })?;
                    for row in t_rows {
                        let item = row?;
                        if extracted_set.contains(item.1.as_str()) {
                            toggles.push(item);
                        }
                    }
                }
                includes.insert(sid.clone(), list_preset_includes_in_conn(conn, sid)?);
            }
            Ok((memberships, toggles, includes))
        })?;

        let meta_dir = sync_metadata::metadata_dir();
        let deferred_path = sync_metadata::deferred_edits_path();
        let prior_deferred = snapshot_regular_file(&deferred_path)?;

        // Fail-closed no-follow preflight on `.skills-manager`, `scenarios/`,
        // `scenario-skills/`, and every entry inside them BEFORE mutating SQLite
        // or writing any file. Rejects symlinks, Windows junctions/reparse points,
        // non-directories, and unreadable trees cleanly.
        let meta_dir_existed = preflight_real_metadata_dir(&meta_dir)?;
        let scenarios_dir = meta_dir.join("scenarios");
        let scenario_skills_dir = meta_dir.join("scenario-skills");
        let snapshot_roots = [scenarios_dir.clone(), scenario_skills_dir.clone()];

        let mut prior_tree_files: BTreeMap<PathBuf, Vec<u8>> = BTreeMap::new();
        for root in &snapshot_roots {
            if preflight_real_metadata_dir(root)? {
                for entry in walkdir::WalkDir::new(root)
                    .follow_links(false)
                    .follow_root_links(false)
                {
                    let entry = entry?;
                    let path = entry.path().to_path_buf();
                    let meta = fs::symlink_metadata(&path)
                        .with_context(|| format!("Failed to inspect '{}'", path.display()))?;
                    if is_symlink_or_reparse(&meta) {
                        bail!(
                            "Refusing metadata operation: '{}' is a symlink or junction",
                            path.display()
                        );
                    }
                    if meta.is_file() {
                        prior_tree_files.insert(path.clone(), fs::read(&path)?);
                    } else if !meta.is_dir() {
                        bail!(
                            "Refusing metadata operation: '{}' is not a regular file or directory",
                            path.display()
                        );
                    }
                }
            }
        }

        let mut prior_include_files: Vec<(PathBuf, Option<Vec<u8>>)> = Vec::new();
        let mut record_include_path = |p: PathBuf| -> Result<()> {
            if !prior_include_files.iter().any(|(existing, _)| existing == &p) {
                let snap = snapshot_regular_file(&p)?;
                prior_include_files.push((p, snap));
            }
            Ok(())
        };
        if meta_dir_existed {
            for entry in fs::read_dir(&meta_dir)? {
                let entry = entry?;
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                if name_str.starts_with(INCLUDES_FILE_PREFIX)
                    && name_str.ends_with(INCLUDES_FILE_SUFFIX)
                {
                    record_include_path(entry.path())?;
                }
            }
        }
        record_include_path(includes_file_path(&new_core_id)?)?;
        for sid in &planned.eligible_source_ids {
            record_include_path(includes_file_path(sid)?)?;
        }
        for pid in before_snapshot.presets_by_id.keys() {
            if let Ok(path) = includes_file_path(pid) {
                record_include_path(path)?;
            }
        }

        // Exact set of canonical `.json` files and directories that were
        // actually absent on disk (checked via no-follow `fs::symlink_metadata`
        // so case-variant pre-existing aliases like `scenarios/P-A.json` on
        // Windows/macOS are recognized as pre-existing and never marked for
        // deletion). Rollback removes ONLY these proven absent-before-mutation
        // paths and runs removals BEFORE restoring pre-existing snapshots.
        let mut absent_before_mutation_files: Vec<PathBuf> = Vec::new();
        let mut record_absent_file = |p: PathBuf| -> Result<()> {
            if !absent_before_mutation_files.contains(&p) && path_absent_no_follow(&p)? {
                absent_before_mutation_files.push(p);
            }
            Ok(())
        };
        record_absent_file(scenarios_dir.join(format!("{new_core_id}.json")))?;
        for pid in before_snapshot.presets_by_id.keys() {
            record_absent_file(scenarios_dir.join(format!("{pid}.json")))?;
        }
        for skid in &planned.extracted_skill_ids {
            record_absent_file(
                scenario_skills_dir
                    .join(&new_core_id)
                    .join(format!("{skid}.json")),
            )?;
        }
        for (pid, skills) in &before_snapshot.direct_skills {
            for skid in skills {
                record_absent_file(scenario_skills_dir.join(pid).join(format!("{skid}.json")))?;
            }
        }

        // Child directories first, then top-level roots, only if absent pre-op.
        let mut absent_before_mutation_dirs: Vec<PathBuf> = Vec::new();
        let mut record_absent_dir = |d: PathBuf| -> Result<()> {
            if !absent_before_mutation_dirs.contains(&d) && path_absent_no_follow(&d)? {
                absent_before_mutation_dirs.push(d);
            }
            Ok(())
        };
        record_absent_dir(scenario_skills_dir.join(&new_core_id))?;
        for pid in before_snapshot.presets_by_id.keys() {
            record_absent_dir(scenario_skills_dir.join(pid))?;
        }
        record_absent_dir(scenario_skills_dir.clone())?;
        record_absent_dir(scenarios_dir.clone())?;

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
                    .map_err(|e| {
                        rusqlite::Error::ToSqlConversionFailure(Box::new(std::io::Error::other(
                            e.to_string(),
                        )))
                    })?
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
        let publish_res = (|| -> Result<()> {
            check_test_publish_fault("extract:new_preset")?;
            sync_metadata::write_preset_edit_unlocked(
                store,
                sync_metadata::PresetEdit::Preset(&new_core_id),
            )?;
            check_test_publish_fault("extract:new_members")?;
            sync_metadata::write_preset_edit_unlocked(
                store,
                sync_metadata::PresetEdit::Members(&new_core_id, &planned.extracted_skill_ids),
            )?;
            for sid in &planned.eligible_source_ids {
                check_test_publish_fault("extract:source_members")?;
                sync_metadata::write_preset_edit_unlocked(
                    store,
                    sync_metadata::PresetEdit::Members(sid, &planned.extracted_skill_ids),
                )?;
                check_test_publish_fault("extract:source_includes")?;
                sync_metadata::write_preset_includes_edit_unlocked(
                    store,
                    sid,
                    PresetIncludeEditOp::Add {
                        included_preset_id: new_core_id.clone(),
                    },
                )?;
            }
            Ok(())
        })();

        if let Err(pub_err) = publish_res {
            let mut rollback_errs: Vec<String> = Vec::new();
            if let Err(err) = store.in_write_transaction(|conn| {
                conn.execute("DELETE FROM scenarios WHERE id = ?1", params![new_core_id])?;
                for (sid, skid, added_at, sort_order) in &prior_memberships {
                    conn.execute(
                        "INSERT OR REPLACE INTO scenario_skills (scenario_id, skill_id, added_at, sort_order)
                         VALUES (?1, ?2, ?3, ?4)",
                        params![sid, skid, added_at, sort_order],
                    )?;
                }
                if sqlite_table_exists(conn, "scenario_skill_tools")? {
                    for (sid, skid, tool, enabled, updated_at) in &prior_toggles {
                        conn.execute(
                            "INSERT OR REPLACE INTO scenario_skill_tools (scenario_id, skill_id, tool, enabled, updated_at)
                             VALUES (?1, ?2, ?3, ?4, ?5)",
                            params![sid, skid, tool, enabled, updated_at],
                        )?;
                    }
                }
                for (sid, edges) in &prior_includes {
                    conn.execute(
                        "DELETE FROM preset_includes WHERE preset_id = ?1",
                        params![sid],
                    )?;
                    for edge in edges {
                        conn.execute(
                            "INSERT INTO preset_includes (preset_id, included_preset_id, sort_order, created_at)
                             VALUES (?1, ?2, ?3, ?4)",
                            params![
                                edge.preset_id,
                                edge.included_preset_id,
                                edge.sort_order,
                                edge.created_at
                            ],
                        )?;
                    }
                }
                Ok(())
            }) {
                rollback_errs.push(format!("sqlite rollback failed: {err:#}"));
            }
            // Delete proven absent-before-mutation paths FIRST, then restore
            // pre-existing snapshots SECOND, so rollback can never remove a
            // restored pre-existing file on any case-insensitive volume.
            for path in &absent_before_mutation_files {
                if let Err(err) = remove_regular_file_no_follow(path) {
                    rollback_errs
                        .push(format!("remove created {} failed: {err:#}", path.display()));
                }
            }
            for dir in &absent_before_mutation_dirs {
                if let Err(err) = remove_empty_dir_no_follow(dir) {
                    rollback_errs
                        .push(format!("remove created dir {} failed: {err:#}", dir.display()));
                }
            }
            for (path, bytes) in &prior_tree_files {
                if let Err(err) = restore_snapshot_file(path, Some(bytes.as_slice())) {
                    rollback_errs.push(format!("restore {} failed: {err:#}", path.display()));
                }
            }
            for (path, prior) in &prior_include_files {
                if prior.is_none() {
                    if let Err(err) = restore_snapshot_file(path, None) {
                        rollback_errs.push(format!("remove {} failed: {err:#}", path.display()));
                    }
                }
            }
            for (path, prior) in &prior_include_files {
                if let Some(bytes) = prior.as_deref() {
                    if let Err(err) = restore_snapshot_file(path, Some(bytes)) {
                        rollback_errs.push(format!("restore {} failed: {err:#}", path.display()));
                    }
                }
            }
            if let Err(err) = restore_snapshot_file(&deferred_path, prior_deferred.as_deref()) {
                rollback_errs.push(format!("deferred edits restore failed: {err:#}"));
            }
            if !rollback_errs.is_empty() {
                return Err(anyhow::anyhow!(
                    "{pub_err:#}; rollback errors: {}",
                    rollback_errs.join("; ")
                ));
            }
            return Err(pub_err);
        }

        Ok(ExtractCorePresetResult {
            dry_run: false,
            applicable: true,
            inapplicable_reason: None,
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
    inapplicable_reason: Option<String>,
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
    write_preset_includes_entries_unlocked(preset_id, &edges, true)
}

pub(crate) fn write_preset_includes_entries_unlocked(
    preset_id: &str,
    edges: &[PresetIncludeRecord],
    deletions_allowed: bool,
) -> Result<()> {
    let path = includes_file_path(preset_id)?;
    if edges.is_empty() {
        if deletions_allowed {
            return remove_if_present(&path);
        }
        return Ok(());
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
    // Reuses `sync_metadata::atomic_write_json`, skipping byte-identical regular
    // files so auto-backup watchers are never re-armed on full flush (`CODEX-W9-W1-11`).
    sync_metadata::atomic_write_json(&path, &meta)
}

/// Write all current `preset_includes` files from SQLite and (when
/// `deletions_allowed` is true) remove files for presets with zero includes.
/// Preserves existing files when `!deletions_allowed` after a failed reindex
/// (`AGY-W9-W1-3`). Caller holds `RepoLock`.
pub(crate) fn write_all_preset_includes_files_unlocked(
    store: &SkillStore,
    deletions_allowed: bool,
) -> Result<()> {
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
        write_preset_includes_entries_unlocked(&preset.id, edges, deletions_allowed)?;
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
/// `deleted_preset_id` has been deleted: removes its own file and scrubs
/// `deleted_preset_id` ONLY from parent files on disk that actually reference
/// it, preserving every unrelated incoming file (`CODEX-W9-W1-10`).
/// Caller holds `RepoLock`.
pub(crate) fn on_preset_deleted_files_unlocked(deleted_preset_id: &str) -> Result<()> {
    if let Ok(path) = includes_file_path(deleted_preset_id) {
        remove_if_present(&path)?;
    }
    let dir = sync_metadata::metadata_dir();
    if !dir.is_dir() {
        return Ok(());
    }
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        let path = entry.path();
        let Ok(meta_fs) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta_fs.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        let Some(_parent_id) = parse_includes_file_name(&name) else {
            continue;
        };
        let Ok(raw) = fs::read(&path) else {
            continue;
        };
        let Ok(mut meta) = serde_json::from_slice::<PresetIncludesMetaFile>(&raw) else {
            continue;
        };
        let before_len = meta.includes.len();
        meta.includes.retain(|item| item.preset_id != deleted_preset_id);
        if meta.includes.len() != before_len {
            if meta.includes.is_empty() {
                remove_if_present(&path)?;
            } else {
                sync_metadata::atomic_write_json(&path, &meta)?;
            }
        }
    }
    Ok(())
}

/// Disk cleanup/rewrite plan produced by `reindex_preset_includes_into_db_unlocked`
/// and executed strictly AFTER `ReindexTransaction::commit()` succeeds and BEFORE
/// `DeferredEdits::settle()` clears tombstones (`AGY-W9-W1-4`, `CODEX-W9-W1-10`).
pub(crate) struct PresetIncludesReindexPlan {
    pub parents_to_rewrite: Vec<(String, Vec<PresetIncludeRecord>)>,
    pub deleted_presets_to_scrub: Vec<String>,
}

/// Reindex `preset_includes` from `.skills-manager/fork-preset-includes.*.json`
/// inside the active `ReindexTransaction` (pure DB writes only — zero disk
/// mutations before commit!), overlaying ordered deferred `PresetIncludeEditOp`s
/// and breaking any cross-device merged cycles deterministically without failing
/// startup (`AGY-W9-W1-4`, `AGY-W9-W1-6`, `CODEX-W9-W1-10`, `CODEX-W9-W1-17`).
pub(crate) fn reindex_preset_includes_into_db_unlocked(
    store: &SkillStore,
    valid_scenario_ids: &HashSet<String>,
    deferred_ops: &BTreeMap<String, Vec<PresetIncludeEditOp>>,
    deleted_presets: &BTreeSet<String>,
) -> Result<PresetIncludesReindexPlan> {
    let dir = sync_metadata::metadata_dir();
    let mut diagnostics: Vec<PresetCompositionDiagnostic> = Vec::new();
    let mut raw_by_parent: BTreeMap<String, Vec<(i32, String)>> = BTreeMap::new();
    let mut parents_affected_by_deleted: BTreeSet<String> = BTreeSet::new();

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
            // Reject mismatched `meta.preset_id != file_preset_id` instead of
            // clobbering another parent's entry (`AGY-W9-W1-6`).
            if !meta.preset_id.trim().is_empty() && meta.preset_id != file_preset_id {
                diagnostics.push(PresetCompositionDiagnostic {
                    preset_id: file_preset_id.clone(),
                    included_preset_id: None,
                    kind: "unreadable_file".to_string(),
                    message: format!(
                        "Skipped preset composition file {}: inner preset_id '{}' does not match filename '{}'",
                        path.display(),
                        meta.preset_id,
                        file_preset_id
                    ),
                });
                continue;
            }
            let parent_id = file_preset_id;
            let original_len = meta.includes.len();
            let mut children: Vec<(i32, String)> = meta
                .includes
                .into_iter()
                .filter(|item| !deleted_presets.contains(&item.preset_id))
                .map(|item| (item.sort_order, item.preset_id))
                .collect();
            if children.len() != original_len {
                parents_affected_by_deleted.insert(parent_id.clone());
            }
            children.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            raw_by_parent.insert(parent_id, children);
        }
    }

    // Replay ordered deferred `PresetIncludeEditOp`s on top of incoming disk
    // state so incremental `Add`/`Remove` edits preserve incoming siblings
    // (`CODEX-W9-W1-17`).
    for (parent_id, ops) in deferred_ops {
        if deleted_presets.contains(parent_id) {
            continue;
        }
        let incoming: Vec<String> = raw_by_parent
            .get(parent_id)
            .map(|list| list.iter().map(|(_, cid)| cid.clone()).collect())
            .unwrap_or_default();
        let replayed = sync_metadata::apply_preset_include_ops(&incoming, ops);
        let overlaid: Vec<(i32, String)> = replayed
            .into_iter()
            .filter(|cid| !deleted_presets.contains(cid))
            .enumerate()
            .map(|(idx, cid)| (idx as i32, cid))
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

    if !diagnostics.is_empty() {
        for diag in &diagnostics {
            log::warn!("preset composition reindex: {}", diag.message);
        }
    }

    // Build post-commit disk rewrite plan (deferred-edited parents + parents
    // whose on-disk files still referenced a deleted tombstone).
    let mut rewrite_ids: BTreeSet<String> = deferred_ops.keys().cloned().collect();
    rewrite_ids.extend(parents_affected_by_deleted);
    let mut parents_to_rewrite = Vec::new();
    for parent_id in rewrite_ids {
        if deleted_presets.contains(&parent_id) || !valid_scenario_ids.contains(&parent_id) {
            continue;
        }
        let valid_edges: Vec<PresetIncludeRecord> = accepted_rows
            .iter()
            .filter(|(p, _, _)| p == &parent_id)
            .map(|(p, c, order)| PresetIncludeRecord {
                preset_id: p.clone(),
                included_preset_id: c.clone(),
                sort_order: *order,
                created_at: now,
            })
            .collect();
        parents_to_rewrite.push((parent_id, valid_edges));
    }

    Ok(PresetIncludesReindexPlan {
        parents_to_rewrite,
        deleted_presets_to_scrub: deleted_presets.iter().cloned().collect(),
    })
}

/// Apply post-commit disk rewrites and deletion tombstone cleanup strictly
/// AFTER `ReindexTransaction::commit()` succeeds (`AGY-W9-W1-4`, `CODEX-W9-W1-10`).
pub(crate) fn flush_preset_includes_after_reindex_unlocked(
    plan: &PresetIncludesReindexPlan,
) -> Result<()> {
    for deleted_id in &plan.deleted_presets_to_scrub {
        on_preset_deleted_files_unlocked(deleted_id)?;
        super::curation_notes::on_preset_deleted_curation_note_unlocked(deleted_id)?;
    }
    for (parent_id, edges) in &plan.parents_to_rewrite {
        write_preset_includes_entries_unlocked(parent_id, edges, true)?;
    }
    Ok(())
}

/// First-connect clone carry helper called by `core/clone_metadata_carry.rs`:
/// carries local-only `fork-preset-includes.<id>.json` files into `theirs`,
/// remapping local preset IDs through `preset_id_map` (handling same-name merges)
/// while enforcing no-link protection (`AGY-W9-W1-6`) and surfacing unreadable
/// destination errors so clone rollback preserves original inputs cleanly
/// (`CODEX-W9-W1-18`).
pub(crate) fn carry_local_preset_includes(
    local_meta_dir: &Path,
    theirs_meta_dir: &Path,
    preset_id_map: &HashMap<String, (String, bool)>,
) -> Result<()> {
    match fs::symlink_metadata(local_meta_dir) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => bail!("{} is not a folder", local_meta_dir.display()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    }

    let mut local_files: Vec<(String, PathBuf)> = Vec::new();
    for entry in fs::read_dir(local_meta_dir)
        .with_context(|| format!("Failed to read {}", local_meta_dir.display()))?
    {
        let entry = entry.with_context(|| {
            format!(
                "Failed to read directory entry in {}",
                local_meta_dir.display()
            )
        })?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .with_context(|| format!("Failed to inspect {}", path.display()))?;
        if !meta.is_file() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if let Some(pid) = parse_includes_file_name(&name) {
            local_files.push((pid.to_string(), path));
        }
    }
    local_files.sort_by(|a, b| a.0.cmp(&b.0));

    for (file_preset_id, src_path) in local_files {
        let bytes = fs::read(&src_path)
            .with_context(|| format!("Failed to read {}", src_path.display()))?;
        let meta: PresetIncludesMetaFile = serde_json::from_slice(&bytes)
            .with_context(|| format!("Invalid preset composition file {}", src_path.display()))?;
        if !meta.preset_id.trim().is_empty() && meta.preset_id != file_preset_id {
            bail!(
                "Preset composition file {} has mismatched preset_id '{}' (expected '{}')",
                src_path.display(),
                meta.preset_id,
                file_preset_id
            );
        }
        let local_parent = file_preset_id;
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

        // Enforce no-link protection and strict destination parsing (`AGY-W9-W1-6`,
        // `CODEX-W9-W1-18`): never read or write through a symlink, and never
        // silently drop local children when the destination JSON is unreadable.
        let mut merged_entries: Vec<PresetIncludeMetaEntry> = match fs::symlink_metadata(&dst_path)
        {
            Ok(meta_fs) => {
                if !meta_fs.is_file() {
                    bail!(
                        "Refusing to merge preset composition into non-regular file {}",
                        dst_path.display()
                    );
                }
                let existing_raw = fs::read(&dst_path)
                    .with_context(|| format!("Failed to read {}", dst_path.display()))?;
                let existing: PresetIncludesMetaFile = serde_json::from_slice(&existing_raw)
                    .with_context(|| {
                        format!(
                            "Cannot merge local preset composition into unreadable clone file {}",
                            dst_path.display()
                        )
                    })?;
                if !existing.preset_id.trim().is_empty() && existing.preset_id != *mapped_parent {
                    bail!(
                        "Cannot merge local preset composition into {}: inner preset_id '{}' does not match '{}'",
                        dst_path.display(),
                        existing.preset_id,
                        mapped_parent
                    );
                }
                existing.includes
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("Failed to inspect {}", dst_path.display()));
            }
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
            sync_metadata::atomic_write_json(&dst_path, &out)?;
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

    /// Constructed BEFORE any `set_test_*_override` call or fallible setup step
    /// and stored LAST on the fixture struct so `store` and `tmp` drop first,
    /// overrides reset even on constructor panic unwind, and `_lock` drops last
    /// (`CODEX-W9-W1-15`).
    struct TestOverridesGuard {
        _lock: MutexGuard<'static, ()>,
    }

    impl TestOverridesGuard {
        fn acquire() -> Self {
            Self {
                _lock: central_repo::test_base_dir_lock(),
            }
        }
    }

    impl Drop for TestOverridesGuard {
        fn drop(&mut self) {
            central_repo::set_test_base_dir_override(None);
            central_repo::set_test_home_dir_override(None);
            central_repo::set_test_config_path_override(None);
        }
    }

    struct CompositionFixture {
        store: SkillStore,
        _tmp: TempDir,
        _guard: TestOverridesGuard,
    }

    impl CompositionFixture {
        fn new() -> Self {
            let guard = TestOverridesGuard::acquire();
            let tmp = tempfile::tempdir().unwrap();
            central_repo::set_test_home_dir_override(Some(tmp.path().join("home")));
            central_repo::set_test_config_path_override(Some(tmp.path().join("config/repo.json")));
            central_repo::set_test_base_dir_override(Some(tmp.path().join("library")));
            fs::create_dir_all(central_repo::skills_dir()).unwrap();
            let store = SkillStore::new(&central_repo::db_path()).unwrap();
            Self {
                store,
                _tmp: tmp,
                _guard: guard,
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
        sync_metadata::atomic_write_json(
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
        sync_metadata::atomic_write_json(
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

    #[test]
    fn r1_codex1_extract_and_set_includes_roll_back_cleanly_on_first_and_later_publish_failures() {
        struct FaultGuard;
        impl Drop for FaultGuard {
            fn drop(&mut self) {
                TEST_FAIL_PUBLISH_AT_STEP.with(|c| c.set(None));
                TEST_PUBLISH_STEP_COUNTER.with(|c| c.set(0));
            }
        }
        let _fault_guard = FaultGuard;

        let fx = CompositionFixture::new();
        for s in ["shared-1", "shared-2", "only-a", "only-b"] {
            fx.add_skill(s);
        }
        fx.add_preset("p-a", "Persona A", 0, &["shared-1", "shared-2", "only-a"]);
        fx.add_preset("p-b", "Persona B", 1, &["shared-1", "shared-2", "only-b"]);
        // Seed a real `scenario_skill_tools` row (`updated_at = 17`) so SQLite
        // rollback proves all 5 columns (including NOT NULL `updated_at`) restore
        // cleanly without silently failing (`CODEX-W9-W1-1`).
        fx.store
            .in_write_transaction(|conn| {
                conn.execute(
                    "INSERT INTO scenario_skill_tools (scenario_id, skill_id, tool, enabled, updated_at)
                     VALUES ('p-a', 'shared-1', 'claude_code', 1, 17)",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        sync_metadata::write_all_from_db(&fx.store).unwrap();

        // Rename `scenarios/p-a.json` to an uppercase case-variant spelling
        // (`scenarios/P-A.json`, via an intermediate temp name so NTFS/APFS
        // actually updates the directory entry casing) to prove rollback
        // preserves pre-existing case-variant filenames and bytes on
        // case-insensitive volumes (`wave9-w1-final-1file-signoff-codex.md`).
        let meta_root = sync_metadata::metadata_dir();
        let scenarios_dir = meta_root.join("scenarios");
        let canonical_pa = scenarios_dir.join("p-a.json");
        let tmp_pa = scenarios_dir.join("p-a.case-rename.tmp");
        let upper_pa = scenarios_dir.join("P-A.json");
        let pa_bytes = fs::read(&canonical_pa).unwrap();
        fs::rename(&canonical_pa, &tmp_pa).unwrap();
        fs::rename(&tmp_pa, &upper_pa).unwrap();

        // Relocate `p-a/shared-1`'s membership JSON to a supported non-canonical
        // 2-level path (`scenario-skills/imported/member.json`) to prove rollback
        // restores payload-identified non-canonical files byte-for-byte
        // (`CODEX-W9-W1-1`).
        let canonical_member = meta_root
            .join("scenario-skills")
            .join("p-a")
            .join("shared-1.json");
        let imported_dir = meta_root.join("scenario-skills").join("imported");
        let imported_member = imported_dir.join("member.json");
        fs::create_dir_all(&imported_dir).unwrap();
        let imported_bytes = fs::read(&canonical_member).unwrap();
        fs::write(&imported_member, &imported_bytes).unwrap();
        fs::remove_file(&canonical_member).unwrap();

        let snapshot_meta = || -> BTreeMap<String, Vec<u8>> {
            let root = sync_metadata::metadata_dir();
            let mut out = BTreeMap::new();
            if root.exists() {
                for entry in walkdir::WalkDir::new(&root) {
                    let entry = entry.unwrap();
                    if entry.file_type().is_file() {
                        let rel = entry
                            .path()
                            .strip_prefix(&root)
                            .unwrap()
                            .to_string_lossy()
                            .replace('\\', "/");
                        out.insert(rel, fs::read(entry.path()).unwrap());
                    }
                }
            }
            out
        };
        let baseline_meta = snapshot_meta();

        // 1. Fail set_preset_includes at publication step 1 -> SQLite & disk stay empty.
        TEST_PUBLISH_STEP_COUNTER.with(|c| c.set(0));
        TEST_FAIL_PUBLISH_AT_STEP.with(|c| c.set(Some(1)));
        assert!(set_preset_includes(&fx.store, "p-a", &["p-b".into()]).is_err());
        assert!(list_preset_includes(&fx.store, "p-a").unwrap().is_empty());
        assert!(!includes_file_path("p-a").unwrap().exists());

        // 2. Fail extract_shared_core_preset at step 1 (first file) AND step 4 (source includes,
        //    after new preset & memberships files were written) -> complete rollback!
        for fail_step in [1usize, 4usize] {
            TEST_PUBLISH_STEP_COUNTER.with(|c| c.set(0));
            TEST_FAIL_PUBLISH_AT_STEP.with(|c| c.set(Some(fail_step)));
            let err = extract_shared_core_preset(
                &fx.store,
                &ExtractCorePresetOptions {
                    name: "shared-core".to_string(),
                    description: None,
                    icon: None,
                    source_preset_ids: vec!["p-a".into(), "p-b".into()],
                    min_overlap: None,
                    dry_run: false,
                },
            )
            .unwrap_err();
            assert!(
                err.message.contains("simulated metadata publication failure"),
                "step {fail_step}: {err}"
            );
            assert!(
                !err.message.contains("rollback error"),
                "step {fail_step} rollback itself must succeed without error: {err}"
            );

            // Assert IMMEDIATELY BEFORE any reindex that SQLite scenarios,
            // direct memberships, `scenario_skill_tools` (including `updated_at = 17`),
            // `preset_includes`, and portable `.skills-manager/` files (including
            // non-canonical `scenario-skills/imported/member.json`) are all intact!
            TEST_FAIL_PUBLISH_AT_STEP.with(|c| c.set(None));
            assert_eq!(fx.store.get_all_scenarios().unwrap().len(), 2);
            let mem_a: BTreeSet<String> = fx
                .store
                .get_skill_ids_for_scenario("p-a")
                .unwrap()
                .into_iter()
                .collect();
            let mem_b: BTreeSet<String> = fx
                .store
                .get_skill_ids_for_scenario("p-b")
                .unwrap()
                .into_iter()
                .collect();
            assert_eq!(
                mem_a,
                BTreeSet::from(["shared-1".into(), "shared-2".into(), "only-a".into()])
            );
            assert_eq!(
                mem_b,
                BTreeSet::from(["shared-1".into(), "shared-2".into(), "only-b".into()])
            );
            assert!(list_all_preset_includes(&fx.store).unwrap().is_empty());
            let restored_toggle: (i64, i64) = fx
                .store
                .in_read_transaction(|conn| {
                    conn.query_row(
                        "SELECT enabled, updated_at FROM scenario_skill_tools
                         WHERE scenario_id = 'p-a' AND skill_id = 'shared-1' AND tool = 'claude_code'",
                        [],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                })
                .unwrap();
            assert_eq!(
                restored_toggle,
                (1, 17),
                "step {fail_step}: scenario_skill_tools row and updated_at must survive rollback"
            );
            let scenario_names: BTreeSet<String> = fs::read_dir(&scenarios_dir)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            assert!(
                scenario_names.contains("P-A.json"),
                "step {fail_step}: case-variant scenarios/P-A.json filename must survive rollback: {scenario_names:?}"
            );
            assert_eq!(
                fs::read(&upper_pa).unwrap(),
                pa_bytes,
                "step {fail_step}: case-variant scenarios/P-A.json bytes must survive rollback"
            );
            assert_eq!(
                fs::read(&imported_member).unwrap(),
                imported_bytes,
                "step {fail_step}: non-canonical scenario-skills/imported/member.json must restore byte-for-byte"
            );
            assert_eq!(
                snapshot_meta(),
                baseline_meta,
                "step {fail_step}: portable .skills-manager/ files must roll back byte-for-byte"
            );
        }

        // 2b. Verify a reindex on the rolled-back state still retains `p-a/shared-1`
        //     from the restored non-canonical `scenario-skills/imported/member.json`.
        sync_metadata::reindex_from_metadata(&fx.store).unwrap();
        let mem_a_after_reindex: BTreeSet<String> = fx
            .store
            .get_skill_ids_for_scenario("p-a")
            .unwrap()
            .into_iter()
            .collect();
        assert!(
            mem_a_after_reindex.contains("shared-1"),
            "p-a must retain shared-1 after reindex following rollback: {mem_a_after_reindex:?}"
        );

        // 2c. Trigger one more step-4 failure and IMMEDIATELY retry with the same
        //     name WITHOUT running reindex in between!
        TEST_PUBLISH_STEP_COUNTER.with(|c| c.set(0));
        TEST_FAIL_PUBLISH_AT_STEP.with(|c| c.set(Some(4)));
        assert!(extract_shared_core_preset(
            &fx.store,
            &ExtractCorePresetOptions {
                name: "shared-core".to_string(),
                description: None,
                icon: None,
                source_preset_ids: vec!["p-a".into(), "p-b".into()],
                min_overlap: None,
                dry_run: false,
            },
        )
        .is_err());
        TEST_FAIL_PUBLISH_AT_STEP.with(|c| c.set(None));

        // 3. Immediate same-name retry (WITHOUT running reindex in between!) converges cleanly.
        let ok = extract_shared_core_preset(
            &fx.store,
            &ExtractCorePresetOptions {
                name: "shared-core".to_string(),
                description: None,
                icon: None,
                source_preset_ids: vec!["p-a".into(), "p-b".into()],
                min_overlap: None,
                dry_run: false,
            },
        )
        .unwrap();
        assert!(ok.applicable);
        assert!(ok.created_preset_id.is_some());
        sync_metadata::reindex_from_metadata(&fx.store).unwrap();
        assert_eq!(fx.store.get_all_scenarios().unwrap().len(), 3);
        assert_eq!(
            resolve_preset_effective_skills(&fx.store, "p-a")
                .unwrap()
                .into_iter()
                .collect::<BTreeSet<_>>(),
            BTreeSet::from(["shared-1".into(), "shared-2".into(), "only-a".into()])
        );
    }

    #[test]
    fn r1_agy4_codex9_concurrent_incremental_add_and_remove_serialize_under_repo_lock() {
        let fx = CompositionFixture::new();
        for p in ["p-a", "p-b", "p-c", "p-d"] {
            fx.add_preset(p, p, 0, &[]);
        }
        sync_metadata::write_all_from_db(&fx.store).unwrap();
        let db_path = central_repo::db_path();

        // Interleave concurrent add(p-a, p-b) and add(p-a, p-c) on two separate connections.
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            let db1 = db_path.clone();
            let db2 = db_path.clone();
            let b = &barrier;
            let h1 = scope.spawn(move || {
                let s = SkillStore::new(&db1).unwrap();
                b.wait();
                add_preset_include(&s, "p-a", "p-b").unwrap();
            });
            let h2 = scope.spawn(move || {
                let s = SkillStore::new(&db2).unwrap();
                b.wait();
                add_preset_include(&s, "p-a", "p-c").unwrap();
            });
            h1.join().unwrap();
            h2.join().unwrap();
        });

        let after_adds: BTreeSet<String> = list_preset_includes(&fx.store, "p-a")
            .unwrap()
            .into_iter()
            .map(|e| e.included_preset_id)
            .collect();
        assert_eq!(after_adds, BTreeSet::from(["p-b".into(), "p-c".into()]));

        // Interleave concurrent add(p-a, p-d) and remove(p-a, p-b).
        let barrier2 = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            let db1 = db_path.clone();
            let db2 = db_path.clone();
            let b = &barrier2;
            let h1 = scope.spawn(move || {
                let s = SkillStore::new(&db1).unwrap();
                b.wait();
                add_preset_include(&s, "p-a", "p-d").unwrap();
            });
            let h2 = scope.spawn(move || {
                let s = SkillStore::new(&db2).unwrap();
                b.wait();
                remove_preset_include(&s, "p-a", "p-b").unwrap();
            });
            h1.join().unwrap();
            h2.join().unwrap();
        });

        let after_mix: BTreeSet<String> = list_preset_includes(&fx.store, "p-a")
            .unwrap()
            .into_iter()
            .map(|e| e.included_preset_id)
            .collect();
        assert_eq!(after_mix, BTreeSet::from(["p-c".into(), "p-d".into()]));
        let raw_file: PresetIncludesMetaFile =
            serde_json::from_slice(&fs::read(includes_file_path("p-a").unwrap()).unwrap()).unwrap();
        let file_ids: BTreeSet<String> = raw_file.includes.into_iter().map(|i| i.preset_id).collect();
        assert_eq!(file_ids, after_mix);
    }

    #[test]
    fn r1_agy4_codex17_deferred_incremental_edits_replay_over_incoming_siblings_across_restart() {
        let fx = CompositionFixture::new();
        for p in ["p-a", "p-b", "p-c", "p-d"] {
            fx.add_preset(p, p, 0, &[]);
        }
        add_preset_include(&fx.store, "p-a", "p-b").unwrap();
        sync_metadata::write_all_from_db(&fx.store).unwrap();

        // Simulate deferred reindex window with an incoming remote file holding [p-b, p-d].
        crate::core::reindex_guard::record_reindex_deferred("test deferred");
        let path_a = includes_file_path("p-a").unwrap();
        sync_metadata::atomic_write_json(
            &path_a,
            &PresetIncludesMetaFile {
                schema_version: 1,
                preset_id: "p-a".into(),
                includes: vec![
                    PresetIncludeMetaEntry {
                        preset_id: "p-b".into(),
                        sort_order: 0,
                    },
                    PresetIncludeMetaEntry {
                        preset_id: "p-d".into(),
                        sort_order: 1,
                    },
                ],
            },
        )
        .unwrap();

        // Owner issues incremental Add(p-c) while deferred: must NOT overwrite incoming disk file!
        add_preset_include(&fx.store, "p-a", "p-c").unwrap();
        let disk_while_deferred: PresetIncludesMetaFile =
            serde_json::from_slice(&fs::read(&path_a).unwrap()).unwrap();
        let disk_ids: Vec<String> = disk_while_deferred
            .includes
            .into_iter()
            .map(|e| e.preset_id)
            .collect();
        assert_eq!(disk_ids, ["p-b", "p-d"], "incoming disk file must stay intact while deferred");

        // Reopen DB (simulating restart) and run reindex -> must produce union [p-b, p-d, p-c]!
        let reopened = SkillStore::new(&central_repo::db_path()).unwrap();
        sync_metadata::reindex_from_metadata(&reopened).unwrap();
        let merged: Vec<String> = list_preset_includes(&reopened, "p-a")
            .unwrap()
            .into_iter()
            .map(|e| e.included_preset_id)
            .collect();
        assert_eq!(merged, ["p-b", "p-d", "p-c"]);

        // Now test incremental Remove(p-b) during another deferred window -> leaves [p-d, p-c].
        crate::core::reindex_guard::record_reindex_deferred("test deferred");
        remove_preset_include(&reopened, "p-a", "p-b").unwrap();
        sync_metadata::reindex_from_metadata(&reopened).unwrap();
        let after_remove: Vec<String> = list_preset_includes(&reopened, "p-a")
            .unwrap()
            .into_iter()
            .map(|e| e.included_preset_id)
            .collect();
        assert_eq!(after_remove, ["p-d", "p-c"]);
    }

    #[test]
    fn r1_agy3_codex10_codex11_agy6_reindex_guard_tombstone_byte_skip_and_mismatch() {
        let fx = CompositionFixture::new();
        for p in ["p-parent", "p-child", "p-other"] {
            fx.add_preset(p, p, 0, &[]);
        }
        add_preset_include(&fx.store, "p-parent", "p-child").unwrap();
        sync_metadata::write_all_from_db(&fx.store).unwrap();

        // CODEX-W9-W1-11: repeat full flush keeps unchanged file mtime stable.
        let parent_path = includes_file_path("p-parent").unwrap();
        let mtime_before = fs::metadata(&parent_path).unwrap().modified().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(25));
        sync_metadata::write_all_from_db(&fx.store).unwrap();
        let mtime_after = fs::metadata(&parent_path).unwrap().modified().unwrap();
        assert_eq!(
            mtime_before, mtime_after,
            "byte-identical include file must not be rewritten on full flush"
        );

        // AGY-W9-W1-3: when !deletions_allowed() (reindex-failed marker present),
        // write_all_from_db must NOT delete an existing fork-preset-includes file whose DB rows are empty.
        let other_path = includes_file_path("p-other").unwrap();
        sync_metadata::atomic_write_json(
            &other_path,
            &PresetIncludesMetaFile {
                schema_version: 1,
                preset_id: "p-other".into(),
                includes: vec![PresetIncludeMetaEntry {
                    preset_id: "p-child".into(),
                    sort_order: 0,
                }],
            },
        )
        .unwrap();
        let failed: Result<()> = Err(anyhow::anyhow!("failed reindex"));
        crate::core::reindex_guard::record_reindex_outcome(&failed);
        sync_metadata::write_all_from_db(&fx.store).unwrap();
        assert!(
            other_path.is_file(),
            "fork-preset-includes file must survive full write while !deletions_allowed()"
        );

        // AGY-W9-W1-6: mismatched inner preset_id is recorded as unreadable_file without clobbering.
        let bad_path = includes_file_path("p-bogus").unwrap();
        sync_metadata::atomic_write_json(
            &bad_path,
            &PresetIncludesMetaFile {
                schema_version: 1,
                preset_id: "p-parent".into(),
                includes: vec![],
            },
        )
        .unwrap();
        sync_metadata::reindex_from_metadata(&fx.store).unwrap();
        let diags = list_composition_diagnostics(&fx.store).unwrap();
        assert!(
            diags
                .iter()
                .any(|d| d.kind == "unreadable_file" && d.preset_id == "p-bogus"),
            "mismatched inner preset_id must emit unreadable_file: {diags:?}"
        );
        assert_eq!(
            list_preset_includes(&fx.store, "p-parent").unwrap().len(),
            1,
            "p-parent must not be clobbered by mismatched p-bogus file"
        );
        let _ = fs::remove_file(&bad_path);

        // CODEX-W9-W1-10: deleting p-child during an incomplete scenario snapshot settles its
        // tombstone on reindex, removing p-child's file and scrubbing p-child from parents cleanly.
        fx.add_preset("p-leaf", "p-leaf", 3, &[]);
        add_preset_include(&fx.store, "p-child", "p-leaf").unwrap();
        sync_metadata::write_all_from_db(&fx.store).unwrap();
        let child_path = includes_file_path("p-child").unwrap();
        assert!(child_path.is_file());
        crate::core::reindex_guard::record_reindex_deferred("test deferred");
        // Simulate incomplete snapshot by temporarily removing scenario-skills folder.
        let ss_dir = sync_metadata::metadata_dir().join("scenario-skills");
        let ss_backup = sync_metadata::metadata_dir().join("scenario-skills-bak");
        fs::rename(&ss_dir, &ss_backup).unwrap();
        crate::commands::presets::delete_preset_internal(&fx.store, "p-child").unwrap();
        // Restore scenario-skills snapshot and run reindex (settling tombstone).
        fs::rename(&ss_backup, &ss_dir).unwrap();
        sync_metadata::reindex_from_metadata(&fx.store).unwrap();
        assert!(!child_path.exists(), "deleted preset file must be removed before tombstone settles");
        assert!(!parent_path.exists(), "parent file referencing only deleted child must be removed");
        // Repeat reindex after tombstone is gone: stays clean!
        sync_metadata::reindex_from_metadata(&fx.store).unwrap();
        assert!(list_preset_includes(&fx.store, "p-parent").unwrap().is_empty());
    }

    #[test]
    fn r1_codex13_codex14_codex19_deep_chain_complete_suppliers_and_extract_preview_parity() {
        let fx = CompositionFixture::new();
        fx.add_skill("leaf-skill");

        // CODEX-W9-W1-19: 400-node deep sparse chain resolves iteratively without stack overflow.
        let depth = 400usize;
        for i in 0..depth {
            let pid = format!("chain-{i:03}");
            let skills: &[&str] = if i == depth - 1 { &["leaf-skill"] } else { &[] };
            fx.add_preset(&pid, &pid, i as i32, skills);
        }
        fx.store
            .in_write_transaction(|conn| {
                for i in 0..(depth - 1) {
                    conn.execute(
                        "INSERT INTO preset_includes (preset_id, included_preset_id, sort_order, created_at)
                         VALUES (?1, ?2, 0, 1)",
                        params![format!("chain-{i:03}"), format!("chain-{:03}", i + 1)],
                    )?;
                }
                Ok(())
            })
            .unwrap();
        let deep = resolve_preset_graph(&fx.store, "chain-000").unwrap();
        assert_eq!(deep.effective_skill_ids, ["leaf-skill"]);
        assert_eq!(deep.inherited_skills.len(), 1);
        assert_eq!(deep.inherited_skills[0].via_chains[0].len(), depth - 1);

        // CODEX-W9-W1-13: 9 direct presets supplying one shared skill all appear in
        // `supplying_root_preset_ids_by_skill` even though example chains cap at 8.
        fx.add_skill("shared-9");
        let mut nine_ids = Vec::new();
        for i in 0..9 {
            let pid = format!("direct-{i}");
            fx.add_preset(&pid, &format!("Direct {i}"), i, &["shared-9"]);
            nine_ids.push(pid);
        }
        let union = resolve_presets_union_with_provenance(&fx.store, &nine_ids).unwrap();
        assert_eq!(
            union.supplying_root_preset_ids_by_skill.get("shared-9"),
            Some(&nine_ids)
        );
        assert_eq!(
            union.skill_sources.get("shared-9").map(Vec::len),
            Some(MAX_PROVENANCE_PATHS_PER_SKILL)
        );

        // CODEX-W9-W1-14: preview & apply agree on non-applicable extraction cases.
        fx.add_skill("sx");
        fx.add_skill("sy");
        fx.add_preset("ex-a", "Ex A", 0, &["sx", "sy"]);
        fx.add_preset("ex-b", "Ex B", 1, &["sx"]);
        fx.add_preset("ex-c", "Ex C", 2, &["sy"]);
        let partial_opts = ExtractCorePresetOptions {
            name: "inapplicable-core".into(),
            description: None,
            icon: None,
            source_preset_ids: vec!["ex-a".into(), "ex-b".into(), "ex-c".into()],
            min_overlap: Some(2),
            dry_run: true,
        };
        let preview = extract_shared_core_preset(&fx.store, &partial_opts).unwrap();
        assert!(!preview.applicable);
        assert!(preview.inapplicable_reason.is_some());
        let apply_err = extract_shared_core_preset(
            &fx.store,
            &ExtractCorePresetOptions {
                dry_run: false,
                ..partial_opts
            },
        )
        .unwrap_err();
        assert!(apply_err.message.contains("Fewer than 2"));

        let disjoint_opts = ExtractCorePresetOptions {
            name: "empty-core".into(),
            description: None,
            icon: None,
            source_preset_ids: vec!["ex-b".into(), "ex-c".into()],
            min_overlap: Some(2),
            dry_run: true,
        };
        let empty_preview = extract_shared_core_preset(&fx.store, &disjoint_opts).unwrap();
        assert!(!empty_preview.applicable);
        assert!(empty_preview.inapplicable_reason.is_some());
        assert!(extract_shared_core_preset(
            &fx.store,
            &ExtractCorePresetOptions {
                dry_run: false,
                ..disjoint_opts
            }
        )
        .is_err());
    }

    #[test]
    fn r2_item_g_test_overrides_guard_resets_all_overrides_on_setup_panic_unwind() {
        let tmp = tempfile::tempdir().unwrap();
        let panic_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = TestOverridesGuard::acquire();
            central_repo::set_test_home_dir_override(Some(tmp.path().join("home")));
            central_repo::set_test_config_path_override(Some(tmp.path().join("config/repo.json")));
            central_repo::set_test_base_dir_override(Some(tmp.path().join("library")));
            assert!(central_repo::base_dir_override_active());
            assert!(central_repo::runtime_home_dir_override().is_some());
            panic!("simulated setup panic after installing test overrides");
        }));
        assert!(panic_res.is_err());

        // Re-acquire lock and verify ALL 3 overrides were reset cleanly by Drop.
        let _lock = central_repo::test_base_dir_lock();
        assert!(
            !central_repo::base_dir_override_active(),
            "base_dir override must be reset after setup panic unwind"
        );
        assert!(
            central_repo::runtime_home_dir_override().is_none(),
            "home_dir override must be reset after setup panic unwind"
        );
        // With base_dir + config_path overrides cleared, `base_dir()` hits the
        // `sm-bcw` live-profile guard on `config folder`.
        let config_panic = std::panic::catch_unwind(central_repo::base_dir);
        assert!(
            config_panic.is_err(),
            "config_path override must be reset after setup panic unwind"
        );
    }

    fn create_dir_link_for_test(src: &Path, dst: &Path) {
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_dir(src, dst).is_err() {
                junction::create(src, dst).unwrap();
            }
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(src, dst).unwrap();
        }
    }

    #[test]
    fn r2_part3_extract_rejects_linked_metadata_roots_and_preserves_outside_files() {
        struct FaultGuard;
        impl Drop for FaultGuard {
            fn drop(&mut self) {
                TEST_FAIL_PUBLISH_AT_STEP.with(|c| c.set(None));
                TEST_PUBLISH_STEP_COUNTER.with(|c| c.set(0));
            }
        }
        let _fault_guard = FaultGuard;

        // Exercise linked `scenario-skills`, linked `scenarios`, AND a nested
        // linked subdirectory inside `scenario-skills`.
        for case in ["scenario-skills", "scenarios", "nested-subdir"] {
            let fx = CompositionFixture::new();
            for s in ["shared-1", "shared-2", "only-a", "only-b"] {
                fx.add_skill(s);
            }
            fx.add_preset("p-a", "Persona A", 0, &["shared-1", "shared-2", "only-a"]);
            fx.add_preset("p-b", "Persona B", 1, &["shared-1", "shared-2", "only-b"]);
            sync_metadata::write_all_from_db(&fx.store).unwrap();

            let outside_dir = fx._tmp.path().join(format!("outside-{case}"));
            fs::create_dir_all(&outside_dir).unwrap();
            let outside_txt = outside_dir.join("outside.txt");
            let outside_json = outside_dir.join("outside.json");
            let txt_bytes = b"do not delete external text\n";
            let json_bytes = br#"{"external":true}"#;
            fs::write(&outside_txt, txt_bytes).unwrap();
            fs::write(&outside_json, json_bytes).unwrap();

            let meta_dir = sync_metadata::metadata_dir();
            let link_path = match case {
                "scenario-skills" => {
                    let p = meta_dir.join("scenario-skills");
                    fs::remove_dir_all(&p).unwrap();
                    p
                }
                "scenarios" => {
                    let p = meta_dir.join("scenarios");
                    fs::remove_dir_all(&p).unwrap();
                    p
                }
                "nested-subdir" => meta_dir.join("scenario-skills").join("linked-sub"),
                _ => unreachable!(),
            };
            create_dir_link_for_test(&outside_dir, &link_path);
            let link_meta_before = fs::symlink_metadata(&link_path).unwrap();
            assert!(
                is_symlink_or_reparse(&link_meta_before),
                "case {case}: fixture link must be symlink or reparse point"
            );

            // Even with step-1 publish fault armed, preflight must fail BEFORE
            // touching SQLite or entering publication (`counter == 0`).
            TEST_PUBLISH_STEP_COUNTER.with(|c| c.set(0));
            TEST_FAIL_PUBLISH_AT_STEP.with(|c| c.set(Some(1)));
            let err = extract_shared_core_preset(
                &fx.store,
                &ExtractCorePresetOptions {
                    name: "shared-core".to_string(),
                    description: None,
                    icon: None,
                    source_preset_ids: vec!["p-a".into(), "p-b".into()],
                    min_overlap: None,
                    dry_run: false,
                },
            )
            .unwrap_err();
            assert!(
                err.message.contains("symlink") || err.message.contains("junction"),
                "case {case}: expected linked-root refusal, got: {err}"
            );
            assert_eq!(
                TEST_PUBLISH_STEP_COUNTER.with(|c| c.get()),
                0,
                "case {case}: preflight must fail before SQLite commit or publish step"
            );

            // Link itself, external files behind it, and all SQLite tables stay 100% intact.
            let link_meta_after = fs::symlink_metadata(&link_path).unwrap();
            assert!(
                is_symlink_or_reparse(&link_meta_after),
                "case {case}: link must remain intact"
            );
            assert_eq!(fs::read(&outside_txt).unwrap(), txt_bytes);
            assert_eq!(fs::read(&outside_json).unwrap(), json_bytes);
            assert_eq!(fx.store.get_all_scenarios().unwrap().len(), 2);
            assert!(list_all_preset_includes(&fx.store).unwrap().is_empty());
            assert_eq!(
                fx.store
                    .get_skill_ids_for_scenario("p-a")
                    .unwrap()
                    .into_iter()
                    .collect::<BTreeSet<_>>(),
                BTreeSet::from(["shared-1".into(), "shared-2".into(), "only-a".into()])
            );
            assert_eq!(
                fx.store
                    .get_skill_ids_for_scenario("p-b")
                    .unwrap()
                    .into_iter()
                    .collect::<BTreeSet<_>>(),
                BTreeSet::from(["shared-1".into(), "shared-2".into(), "only-b".into()])
            );
        }
    }

    #[test]
    fn w2_r1_codex1_batch_incremental_includes_preserve_concurrent_and_incoming_siblings() {
        let fx = CompositionFixture::new();
        fx.add_skill("s-root");
        fx.add_skill("s-inc");
        fx.add_skill("s-c1");
        fx.add_skill("s-c2");
        fx.add_preset("parent", "Parent", 0, &["s-root"]);
        fx.add_preset("incoming", "Incoming", 1, &["s-inc"]);
        fx.add_preset("child-1", "Child 1", 2, &["s-c1"]);
        fx.add_preset("child-2", "Child 2", 3, &["s-c2"]);
        sync_metadata::write_all_from_db(&fx.store).unwrap();

        // Dry-run validates and projects counts with zero DB/lock writes.
        let lock_path = central_repo::base_dir().join(".skills-manager.lock");
        let _ = fs::remove_file(&lock_path);
        let dry = add_preset_includes(
            &fx.store,
            "parent",
            &["child-1".to_string(), "child-2".to_string()],
            true,
        )
        .unwrap();
        assert_eq!(dry.effective_skill_count_before, 1);
        assert_eq!(dry.effective_skill_count_after, 3);
        assert!(list_preset_includes(&fx.store, "parent").unwrap().is_empty());
        assert!(!lock_path.exists());

        // Simulate deferred reindex with an incoming sibling `incoming` on disk,
        // then run batch `add_preset_includes` + `remove_preset_includes`.
        crate::core::reindex_guard::record_reindex_deferred("test deferred");
        let parent_file = includes_file_path("parent").unwrap();
        sync_metadata::atomic_write_json(
            &parent_file,
            &serde_json::json!({
                "schema_version": 1,
                "preset_id": "parent",
                "includes": [{ "preset_id": "incoming", "sort_order": 0 }]
            }),
        )
        .unwrap();

        add_preset_includes(
            &fx.store,
            "parent",
            &["child-1".to_string(), "child-2".to_string()],
            false,
        )
        .unwrap();
        remove_preset_includes(&fx.store, "parent", &["child-1".to_string()], false).unwrap();

        sync_metadata::reindex_from_metadata(&fx.store).unwrap();

        // Reindex replayed ordered Add(child-1), Add(child-2), Remove(child-1)
        // over incoming `[incoming]` -> `[incoming, child-2]` (preserving incoming!).
        let ids: Vec<String> = list_preset_includes(&fx.store, "parent")
            .unwrap()
            .into_iter()
            .map(|e| e.included_preset_id)
            .collect();
        assert_eq!(ids, vec!["incoming", "child-2"]);

        // Concurrent independent writers adding disjoint children under RepoLock
        // preserve both additions without lost updates.
        fx.add_preset("conc-a", "Conc A", 4, &[]);
        fx.add_preset("conc-b", "Conc B", 5, &[]);
        let db = central_repo::db_path();
        let db_a = db.clone();
        let db_b = db.clone();
        let t1 = std::thread::spawn(move || {
            let s = SkillStore::new(&db_a).unwrap();
            add_preset_includes(&s, "parent", &["conc-a".to_string()], false).unwrap();
        });
        let t2 = std::thread::spawn(move || {
            let s = SkillStore::new(&db_b).unwrap();
            add_preset_includes(&s, "parent", &["conc-b".to_string()], false).unwrap();
        });
        t1.join().unwrap();
        t2.join().unwrap();

        let after_conc: HashSet<String> = list_preset_includes(&fx.store, "parent")
            .unwrap()
            .into_iter()
            .map(|e| e.included_preset_id)
            .collect();
        assert!(after_conc.contains("incoming"));
        assert!(after_conc.contains("child-2"));
        assert!(after_conc.contains("conc-a"));
        assert!(after_conc.contains("conc-b"));
    }

    #[test]
    fn w2_r2_codex8_load_preset_list_snapshot_is_atomic_across_concurrent_deletions() {
        let fx = CompositionFixture::new();
        fx.add_skill("s-snap");
        for i in 0..20 {
            fx.add_preset(&format!("p-snap-{i:02}"), &format!("Snap {i:02}"), i, &["s-snap"]);
        }

        // Verify single graph load for all 20 presets.
        reset_test_graph_load_count();
        let initial = load_preset_list_snapshot(&fx.store).unwrap();
        assert_eq!(initial.len(), 20);
        assert_eq!(test_graph_load_count(), 1);
        assert!(initial.iter().all(|it| it.direct_skill_count == 1 && it.effective_skill_count == 1));

        // Concurrently delete presets from a second SQLite connection while
        // repeatedly calling `load_preset_list_snapshot`: EVERY observed row
        // must belong wholly before (direct_skill_count == 1) or wholly after
        // (absent) — NEVER a phantom row with `direct_skill_count == 0`!
        let db = central_repo::db_path();
        let db_writer = db.clone();
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let done_writer = done.clone();
        let writer = std::thread::spawn(move || {
            let w_store = SkillStore::new(&db_writer).unwrap();
            for i in 0..20 {
                let _ = w_store.delete_scenario(&format!("p-snap-{i:02}"));
                std::thread::yield_now();
            }
            done_writer.store(true, std::sync::atomic::Ordering::Release);
        });

        let mut snapshots_checked = 0usize;
        while !done.load(std::sync::atomic::Ordering::Acquire) || snapshots_checked < 10 {
            let snap = load_preset_list_snapshot(&fx.store).unwrap();
            for item in &snap {
                assert_eq!(
                    item.direct_skill_count, 1,
                    "phantom zero-skill row observed for {} during concurrent delete",
                    item.scenario.id
                );
                assert_eq!(item.effective_skill_count, 1);
            }
            snapshots_checked += 1;
            if snapshots_checked > 500 {
                break;
            }
        }
        writer.join().unwrap();

        let after = load_preset_list_snapshot(&fx.store).unwrap();
        assert!(after.is_empty());
    }

    #[test]
    fn w2_r3_codex4_effective_skill_counts_keeps_linear_peak_memory_on_2048_distinct_skill_chain() {
        let n = 2048usize;
        let mut scenario_order = Vec::with_capacity(n);
        let mut presets_by_id = HashMap::with_capacity(n);
        let mut direct_skills = HashMap::with_capacity(n);
        let mut includes = HashMap::with_capacity(n);
        let mut parents = HashMap::with_capacity(n);

        for i in 0..n {
            let pid = format!("chain-{i:04}");
            let sid = format!("skill-{i:04}");
            scenario_order.push(pid.clone());
            presets_by_id.insert(
                pid.clone(),
                ScenarioRecord {
                    id: pid.clone(),
                    name: format!("Chain {i:04}"),
                    description: None,
                    icon: None,
                    sort_order: i as i32,
                    created_at: 1,
                    updated_at: 1,
                },
            );
            direct_skills.insert(pid.clone(), vec![sid]);
            if i + 1 < n {
                let child = format!("chain-{:04}", i + 1);
                includes.insert(pid.clone(), vec![child.clone()]);
                parents.insert(child, vec![pid]);
            }
        }

        let snapshot = PresetGraphSnapshot {
            scenario_order,
            presets_by_id,
            direct_skills,
            includes,
            parents,
        };
        let (counts, peak_memo_elements) = snapshot.effective_skill_counts_with_peak_memo();
        assert_eq!(counts.len(), n);
        for i in 0..n {
            let pid = format!("chain-{i:04}");
            assert_eq!(
                counts.get(&pid).copied(),
                Some(n - i),
                "wrong effective count at {pid}"
            );
        }
        assert!(
            peak_memo_elements <= n,
            "peak retained memo elements on {n}-node distinct-skill chain must stay O(n) <= {n}, got {peak_memo_elements}"
        );
    }
}
