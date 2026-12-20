//! CLI handlers for composable presets (`B-4`) and device-local preset-to-target
//! bindings, exclusions, drift inspection, reconciliation, and binding suggestions (`B-5`).

use anyhow::{anyhow, bail, Result};
use app_lib::core::error::AppError;
use app_lib::core::preset_bindings::{
    self, SuggestedTargetPresetBinding, TargetPresetBindingRecord, TargetPresetDriftReport,
    TargetReconcileImpactPreview, TargetReconcileOptions, TargetReconcileResult,
    UnbindPresetResult,
};
use app_lib::core::preset_composition::{
    self, ExtractCorePresetOptions, ExtractCorePresetResult, PresetDeleteImpact,
    PresetProvenanceSkill, PresetSummaryRef, ResolvedPresetGraph,
};
use app_lib::core::skill_store::{ScenarioRecord, SkillRecord, SkillStore};
use app_lib::core::target_deploy::{
    self, BatchTargetDeployOutcome, TargetDeployOptions, TargetUndeployOptions,
    TargetUndeployOutcome,
};
use app_lib::core::target_registry::{self, DeploymentTargetRecord, SHARED_USER_AGENTS_TARGET_ID};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use super::targets_cli;

fn map_err(err: AppError) -> anyhow::Error {
    anyhow!(err.message)
}

pub(crate) fn resolve_preset_ref(store: &SkillStore, reference: &str) -> Result<ScenarioRecord> {
    let trimmed = reference.trim();
    if trimmed.is_empty() {
        bail!("preset reference must not be empty");
    }
    let scenarios = store.get_all_scenarios()?;
    if let Some(exact_id) = scenarios.iter().find(|s| s.id == trimmed) {
        return Ok(exact_id.clone());
    }
    if let Some(exact_name) = scenarios.iter().find(|s| s.name == trimmed) {
        return Ok(exact_name.clone());
    }
    let ci_matches: Vec<ScenarioRecord> = scenarios
        .into_iter()
        .filter(|s| s.name.eq_ignore_ascii_case(trimmed))
        .collect();
    match ci_matches.len() {
        1 => Ok(ci_matches.into_iter().next().unwrap()),
        0 => bail!("preset not found: {trimmed}"),
        _ => {
            let names: Vec<String> = ci_matches
                .iter()
                .map(|s| format!("{} ({})", s.name, s.id))
                .collect();
            bail!(
                "ambiguous preset reference '{trimmed}'; matches: {}",
                names.join(", ")
            )
        }
    }
}

pub(crate) fn resolve_skill_ref(store: &SkillStore, reference: &str) -> Result<SkillRecord> {
    let trimmed = reference.trim();
    if trimmed.is_empty() {
        bail!("skill reference must not be empty");
    }
    let skills = store.get_all_skills()?;
    if let Some(exact_id) = skills.iter().find(|s| s.id == trimmed) {
        return Ok(exact_id.clone());
    }
    let folder_slug = |s: &SkillRecord| -> String {
        app_lib::core::skill_identity::folder_slug_from_path(&s.central_path, &s.name)
    };
    let exact_name: Vec<&SkillRecord> = skills
        .iter()
        .filter(|s| s.name == trimmed || folder_slug(s) == trimmed)
        .collect();
    if exact_name.len() == 1 {
        return Ok(exact_name[0].clone());
    }
    let ci_matches: Vec<&SkillRecord> = skills
        .iter()
        .filter(|s| {
            s.name.eq_ignore_ascii_case(trimmed) || folder_slug(s).eq_ignore_ascii_case(trimmed)
        })
        .collect();
    match ci_matches.len() {
        1 => Ok(ci_matches[0].clone()),
        0 => bail!("skill not found: {trimmed}"),
        _ => {
            let names: Vec<String> = ci_matches
                .iter()
                .map(|s| format!("{} ({})", s.name, s.id))
                .collect();
            bail!(
                "ambiguous skill reference '{trimmed}'; matches: {}",
                names.join(", ")
            )
        }
    }
}

pub(crate) fn resolve_target_refs(
    store: &SkillStore,
    refs: &[String],
    allow_unseeded_shared: bool,
) -> Result<Vec<DeploymentTargetRecord>> {
    let mut out = Vec::with_capacity(refs.len());
    let mut seen = HashSet::new();
    for raw in refs {
        let target = if allow_unseeded_shared {
            targets_cli::resolve_deploy_target_ref(store, raw)?
        } else {
            targets_cli::resolve_target_ref(store, raw)?
        };
        if seen.insert(target.id.clone()) {
            out.push(target);
        }
    }
    Ok(out)
}

fn ensure_shared_target_if_live(
    store: &SkillStore,
    target: &DeploymentTargetRecord,
    dry_run: bool,
) -> Result<()> {
    if !dry_run
        && target.id == SHARED_USER_AGENTS_TARGET_ID
        && store.get_deployment_target(&target.id)?.is_none()
    {
        target_registry::ensure_shared_user_agents_target(store)?;
    }
    Ok(())
}

fn emit_json<T: Serialize>(value: &T, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string(value)?);
    } else {
        println!("{}", serde_json::to_string_pretty(value)?);
    }
    Ok(())
}

// ── Enriched Show / List / Tree / Delete / Current DTOs ──

#[derive(Debug, Clone, Serialize)]
pub(crate) struct PresetSkillBrief {
    pub skill_id: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct PresetBoundTargetSummary {
    pub target_id: String,
    pub target_display_name: String,
    pub target_kind: String,
    pub reachability: String,
    pub in_sync_count: usize,
    pub missing_count: usize,
    pub excluded_present_count: usize,
    pub blocked_count: usize,
    pub ad_hoc_extra_count: usize,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct PresetShowReport {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub icon: Option<String>,
    pub sort_order: i32,
    pub skill_count: usize,
    pub direct_skill_count: usize,
    pub effective_skill_count: usize,
    pub active: bool,
    pub direct_skills: Vec<PresetSkillBrief>,
    pub inherited_skills: Vec<PresetProvenanceSkill>,
    pub included_presets: Vec<PresetSummaryRef>,
    pub included_by_presets: Vec<PresetSummaryRef>,
    pub bound_targets: Vec<PresetBoundTargetSummary>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct PresetTreeNode {
    pub preset_id: String,
    pub name: String,
    pub direct_skill_count: usize,
    pub effective_skill_count: usize,
    pub bound_target_count: usize,
    pub children: Vec<PresetTreeNode>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct PresetTreeReport {
    pub roots: Vec<PresetTreeNode>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct PresetIncludeMutationReport {
    pub ok: bool,
    pub action: String,
    pub dry_run: bool,
    pub preset_id: String,
    pub preset_name: String,
    pub changed_preset_ids: Vec<String>,
    pub included_preset_ids: Vec<String>,
    pub effective_skill_count_before: usize,
    pub effective_skill_count_after: usize,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct PresetCurrentCompatReport {
    pub active: Option<String>,
    pub deprecated: bool,
    pub replacement: String,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct PresetBindItemReport {
    pub target_id: String,
    pub target_display_name: String,
    pub preset_id: String,
    pub preset_name: String,
    pub dry_run: bool,
    pub already_bound: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub binding: Option<TargetPresetBindingRecord>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reconcile: Option<TargetReconcileResult>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct PresetExclusionItemReport {
    pub target_id: String,
    pub target_display_name: String,
    pub skill_id: String,
    pub skill_name: String,
    pub excluded: bool,
    pub dry_run: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reconcile: Option<TargetReconcileResult>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct PresetSyncReport {
    pub ok: bool,
    pub dry_run: bool,
    pub prune_extras: bool,
    pub results: Vec<TargetReconcileResult>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub impacts: Vec<TargetReconcileImpactPreview>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct PresetSuggestBindingsCliReport {
    pub dry_run: bool,
    pub applied: bool,
    pub applied_bindings: usize,
    pub applied_exclusions: usize,
    pub suggestions: Vec<SuggestedTargetPresetBinding>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct PresetTargetDeployItem {
    pub target_id: String,
    pub target_display_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deploy: Option<BatchTargetDeployOutcome>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub undeploy: Vec<TargetUndeployOutcome>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct PresetTargetDeployReport {
    pub ok: bool,
    pub action: String,
    pub dry_run: bool,
    pub preset_id: String,
    pub preset_name: String,
    pub effective_skill_count: usize,
    pub targets: Vec<PresetTargetDeployItem>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct PresetTargetStatusItem {
    pub target_id: String,
    pub target_display_name: String,
    pub target_kind: String,
    pub bound: bool,
    pub deployed: usize,
    pub total: usize,
    pub missing: usize,
    pub excluded: usize,
    pub status: String,
}

// ── Composition & Show / Tree Handlers ──

pub(crate) fn build_preset_show_report(
    store: &SkillStore,
    reference: &str,
) -> Result<PresetShowReport> {
    let preset = resolve_preset_ref(store, reference)?;
    let graph = preset_composition::resolve_preset_graph(store, &preset.id).map_err(map_err)?;
    let all_presets: HashMap<String, PresetSummaryRef> = store
        .get_all_scenarios()?
        .into_iter()
        .map(|s| {
            (
                s.id.clone(),
                PresetSummaryRef {
                    id: s.id,
                    name: s.name,
                    icon: s.icon,
                },
            )
        })
        .collect();
    let skill_name_by_id: HashMap<String, String> = store
        .get_all_skills()?
        .into_iter()
        .map(|s| (s.id, s.name))
        .collect();

    let direct_skills: Vec<PresetSkillBrief> = graph
        .direct_skill_ids
        .iter()
        .map(|sid| PresetSkillBrief {
            skill_id: sid.clone(),
            name: skill_name_by_id
                .get(sid)
                .cloned()
                .unwrap_or_else(|| sid.clone()),
        })
        .collect();

    let summary_or_id = |id: &String| -> PresetSummaryRef {
        all_presets.get(id).cloned().unwrap_or_else(|| PresetSummaryRef {
            id: id.clone(),
            name: id.clone(),
            icon: None,
        })
    };
    let included_presets = graph.included_preset_ids.iter().map(summary_or_id).collect();
    let included_by_presets = graph
        .included_by_preset_ids
        .iter()
        .map(summary_or_id)
        .collect();

    let bindings =
        preset_bindings::list_target_preset_bindings(store, None, Some(&preset.id))
            .map_err(map_err)?;
    let mut bound_targets = Vec::with_capacity(bindings.len());
    for b in bindings {
        if let Ok(drift) = preset_bindings::evaluate_target_preset_drift(store, &b.target_id) {
            bound_targets.push(PresetBoundTargetSummary {
                target_id: drift.target_id,
                target_display_name: drift.target_display_name,
                target_kind: drift.target_kind.as_str().to_string(),
                reachability: drift.reachability,
                in_sync_count: drift.in_sync_count,
                missing_count: drift.missing_count,
                excluded_present_count: drift.excluded_present_count,
                blocked_count: drift.blocked_disabled_count + drift.blocked_foreign_count,
                ad_hoc_extra_count: drift.ad_hoc_extra_count,
            });
        }
    }

    let active = store.get_active_scenario_id()?.as_deref() == Some(preset.id.as_str());
    Ok(PresetShowReport {
        id: preset.id,
        name: preset.name,
        description: preset.description,
        icon: preset.icon,
        sort_order: preset.sort_order,
        skill_count: graph.direct_skill_ids.len(),
        direct_skill_count: graph.direct_skill_ids.len(),
        effective_skill_count: graph.effective_skill_ids.len(),
        active,
        direct_skills,
        inherited_skills: graph.inherited_skills,
        included_presets,
        included_by_presets,
        bound_targets,
    })
}

pub(crate) fn run_presets_show(store: &SkillStore, reference: &str, json: bool) -> Result<()> {
    let report = build_preset_show_report(store, reference)?;
    emit_json(&report, json)
}

pub(crate) fn build_preset_tree_report(
    store: &SkillStore,
    reference: Option<&str>,
) -> Result<PresetTreeReport> {
    let scenarios = store.get_all_scenarios()?;
    let bindings =
        preset_bindings::list_target_preset_bindings(store, None, None).map_err(map_err)?;
    let mut bound_counts: HashMap<String, usize> = HashMap::new();
    for b in bindings {
        *bound_counts.entry(b.preset_id).or_insert(0) += 1;
    }

    let mut graphs: HashMap<String, ResolvedPresetGraph> = HashMap::with_capacity(scenarios.len());
    let mut names: HashMap<String, String> = HashMap::with_capacity(scenarios.len());
    for s in &scenarios {
        names.insert(s.id.clone(), s.name.clone());
        if let Ok(g) = preset_composition::resolve_preset_graph(store, &s.id) {
            graphs.insert(s.id.clone(), g);
        }
    }

    fn build_node(
        id: &str,
        names: &HashMap<String, String>,
        graphs: &HashMap<String, ResolvedPresetGraph>,
        bound_counts: &HashMap<String, usize>,
        stack: &mut HashSet<String>,
    ) -> PresetTreeNode {
        let name = names.get(id).cloned().unwrap_or_else(|| id.to_string());
        let g = graphs.get(id);
        let direct_skill_count = g.map(|r| r.direct_skill_ids.len()).unwrap_or(0);
        let effective_skill_count = g.map(|r| r.effective_skill_ids.len()).unwrap_or(0);
        let bound_target_count = bound_counts.get(id).copied().unwrap_or(0);
        let mut children = Vec::new();
        if stack.insert(id.to_string()) {
            if let Some(resolved) = g {
                for child_id in &resolved.included_preset_ids {
                    children.push(build_node(child_id, names, graphs, bound_counts, stack));
                }
            }
            stack.remove(id);
        }
        PresetTreeNode {
            preset_id: id.to_string(),
            name,
            direct_skill_count,
            effective_skill_count,
            bound_target_count,
            children,
        }
    }

    let root_ids: Vec<String> = if let Some(r) = reference {
        vec![resolve_preset_ref(store, r)?.id]
    } else {
        let top_level: Vec<String> = scenarios
            .iter()
            .filter(|s| {
                graphs
                    .get(&s.id)
                    .map(|g| g.included_by_preset_ids.is_empty())
                    .unwrap_or(true)
            })
            .map(|s| s.id.clone())
            .collect();
        if top_level.is_empty() {
            scenarios.iter().map(|s| s.id.clone()).collect()
        } else {
            top_level
        }
    };

    let mut roots = Vec::with_capacity(root_ids.len());
    for rid in root_ids {
        let mut stack = HashSet::new();
        roots.push(build_node(&rid, &names, &graphs, &bound_counts, &mut stack));
    }
    Ok(PresetTreeReport { roots })
}

fn render_tree_node(node: &PresetTreeNode, indent: usize, out: &mut String) {
    use std::fmt::Write;
    let pad = "  ".repeat(indent);
    let prefix = if indent == 0 { "" } else { "└─ " };
    let bound_part = if node.bound_target_count > 0 {
        format!(" · {} bound target(s)", node.bound_target_count)
    } else {
        String::new()
    };
    let _ = writeln!(
        out,
        "{pad}{prefix}{} [{}] ({} direct, {} effective{bound_part})",
        node.name,
        node.preset_id,
        node.direct_skill_count,
        node.effective_skill_count
    );
    for child in &node.children {
        render_tree_node(child, indent + 1, out);
    }
}

pub(crate) fn run_presets_tree(
    store: &SkillStore,
    reference: Option<&str>,
    json: bool,
) -> Result<()> {
    let report = build_preset_tree_report(store, reference)?;
    if json {
        println!("{}", serde_json::to_string(&report)?);
    } else if report.roots.is_empty() {
        println!("No presets found.");
    } else {
        let mut out = String::new();
        for node in &report.roots {
            render_tree_node(node, 0, &mut out);
        }
        print!("{out}");
    }
    Ok(())
}

pub(crate) fn run_presets_include(
    store: &SkillStore,
    preset_ref: &str,
    child_refs: &[String],
    include: bool,
    dry_run: bool,
    json: bool,
) -> Result<()> {
    let parent = resolve_preset_ref(store, preset_ref)?;
    let mut children = Vec::with_capacity(child_refs.len());
    let mut seen = HashSet::new();
    for raw in child_refs {
        let child = resolve_preset_ref(store, raw)?;
        if seen.insert(child.id.clone()) {
            children.push(child);
        }
    }

    let before_graph =
        preset_composition::resolve_preset_graph(store, &parent.id).map_err(map_err)?;
    let mut next_includes = before_graph.included_preset_ids.clone();
    let mut changed_ids = Vec::new();

    if include {
        for child in &children {
            if child.id == parent.id {
                bail!("Cycle detected: preset '{}' cannot include itself", parent.name);
            }
            let child_graph =
                preset_composition::resolve_preset_graph(store, &child.id).map_err(map_err)?;
            if child_graph.included_preset_ids.contains(&parent.id)
                || child_reaches_parent(store, &child.id, &parent.id)?
            {
                bail!(
                    "Cycle detected: including '{}' in '{}' would create a cycle",
                    child.name,
                    parent.name
                );
            }
            if !next_includes.contains(&child.id) {
                next_includes.push(child.id.clone());
                changed_ids.push(child.id.clone());
            }
        }
    } else {
        let remove_set: HashSet<&str> = children.iter().map(|c| c.id.as_str()).collect();
        for child in &children {
            if next_includes.contains(&child.id) {
                changed_ids.push(child.id.clone());
            }
        }
        next_includes.retain(|id| !remove_set.contains(id.as_str()));
    }

    let effective_after = if dry_run {
        // Compute projected effective skill count cleanly in memory:
        // direct(parent) ∪ union(next_includes).
        let mut eff: BTreeSet<String> = before_graph.direct_skill_ids.iter().cloned().collect();
        if !next_includes.is_empty() {
            let union =
                preset_composition::resolve_presets_union_with_provenance(store, &next_includes)
                    .map_err(map_err)?;
            eff.extend(union.effective_skill_ids);
        }
        eff.len()
    } else {
        preset_composition::set_preset_includes(store, &parent.id, &next_includes)
            .map_err(map_err)?;
        preset_composition::resolve_preset_effective_skills(store, &parent.id)
            .map_err(map_err)?
            .len()
    };

    let report = PresetIncludeMutationReport {
        ok: true,
        action: if include { "include" } else { "uninclude" }.to_string(),
        dry_run,
        preset_id: parent.id,
        preset_name: parent.name,
        changed_preset_ids: changed_ids,
        included_preset_ids: next_includes,
        effective_skill_count_before: before_graph.effective_skill_ids.len(),
        effective_skill_count_after: effective_after,
    };
    emit_json(&report, json)
}

fn child_reaches_parent(store: &SkillStore, child_id: &str, parent_id: &str) -> Result<bool> {
    let mut visited = HashSet::new();
    let mut stack = vec![child_id.to_string()];
    while let Some(cur) = stack.pop() {
        if cur == parent_id {
            return Ok(true);
        }
        if !visited.insert(cur.clone()) {
            continue;
        }
        let inc = preset_composition::list_preset_includes(store, &cur).map_err(map_err)?;
        for edge in inc {
            stack.push(edge.included_preset_id);
        }
    }
    Ok(false)
}

pub(crate) fn preview_delete_impact(
    store: &SkillStore,
    preset_id: &str,
) -> Result<PresetDeleteImpact> {
    preset_composition::preview_delete_preset_impact(store, preset_id).map_err(map_err)
}

pub(crate) fn run_presets_extract_core(
    store: &SkillStore,
    new_name: &str,
    from_refs: &[String],
    description: Option<&str>,
    icon: Option<&str>,
    min_overlap: Option<usize>,
    dry_run: bool,
    json: bool,
) -> Result<()> {
    if from_refs.len() < 2 {
        bail!("--from requires at least 2 source presets");
    }
    let mut source_preset_ids = Vec::with_capacity(from_refs.len());
    let mut seen = HashSet::new();
    for raw in from_refs {
        let preset = resolve_preset_ref(store, raw)?;
        if seen.insert(preset.id.clone()) {
            source_preset_ids.push(preset.id);
        }
    }
    let result: ExtractCorePresetResult = preset_composition::extract_shared_core_preset(
        store,
        &ExtractCorePresetOptions {
            name: new_name.to_string(),
            description: description.map(str::to_string),
            icon: icon.map(str::to_string),
            source_preset_ids,
            min_overlap,
            dry_run,
        },
    )
    .map_err(map_err)?;
    emit_json(&result, json)
}

// ── Target Bindings, Exclusions, Drift, Sync & Suggest Handlers ──

pub(crate) fn run_presets_bind(
    store: &SkillStore,
    preset_ref: &str,
    target_refs: &[String],
    sync: bool,
    dry_run: bool,
    json: bool,
) -> Result<()> {
    let preset = resolve_preset_ref(store, preset_ref)?;
    let targets = resolve_target_refs(store, target_refs, true)?;
    let mut results = Vec::with_capacity(targets.len());

    for target in targets {
        ensure_shared_target_if_live(store, &target, dry_run)?;
        let existing =
            preset_bindings::list_target_preset_bindings(store, Some(&target.id), Some(&preset.id))
                .map_err(map_err)?;
        let already_bound = !existing.is_empty();
        if dry_run {
            results.push(PresetBindItemReport {
                target_id: target.id,
                target_display_name: target.display_name,
                preset_id: preset.id.clone(),
                preset_name: preset.name.clone(),
                dry_run: true,
                already_bound,
                binding: existing.into_iter().next(),
                reconcile: None,
            });
        } else {
            let binding = preset_bindings::bind_preset_to_target(store, &target.id, &preset.id)
                .map_err(map_err)?;
            let reconcile = if sync {
                Some(
                    preset_bindings::reconcile_target_presets(
                        store,
                        &target.id,
                        TargetReconcileOptions::default(),
                    )
                    .map_err(map_err)?,
                )
            } else {
                None
            };
            results.push(PresetBindItemReport {
                target_id: target.id,
                target_display_name: target.display_name,
                preset_id: preset.id.clone(),
                preset_name: preset.name.clone(),
                dry_run: false,
                already_bound,
                binding: Some(binding),
                reconcile,
            });
        }
    }
    emit_json(&results, json)
}

pub(crate) fn run_presets_unbind(
    store: &SkillStore,
    preset_ref: &str,
    target_refs: &[String],
    keep_deployed: bool,
    allow_discard_copy_edits: bool,
    dry_run: bool,
    json: bool,
) -> Result<()> {
    let preset = resolve_preset_ref(store, preset_ref)?;
    let targets = resolve_target_refs(store, target_refs, false)?;
    let mut results: Vec<UnbindPresetResult> = Vec::with_capacity(targets.len());
    for target in targets {
        let res = preset_bindings::unbind_preset_from_target(
            store,
            &target.id,
            &preset.id,
            keep_deployed,
            allow_discard_copy_edits,
            dry_run,
        )
        .map_err(map_err)?;
        results.push(res);
    }
    emit_json(&results, json)
}

pub(crate) fn run_presets_exclude(
    store: &SkillStore,
    skill_ref: &str,
    target_refs: &[String],
    excluded: bool,
    reason: Option<&str>,
    sync: bool,
    dry_run: bool,
    json: bool,
) -> Result<()> {
    let skill = resolve_skill_ref(store, skill_ref)?;
    let targets = resolve_target_refs(store, target_refs, true)?;
    let mut results = Vec::with_capacity(targets.len());

    for target in targets {
        ensure_shared_target_if_live(store, &target, dry_run)?;
        let reconcile = if dry_run {
            None
        } else {
            preset_bindings::set_target_skill_exclusion(
                store,
                &target.id,
                &skill.id,
                excluded,
                reason,
            )
            .map_err(map_err)?;
            if sync {
                Some(
                    preset_bindings::reconcile_target_presets(
                        store,
                        &target.id,
                        TargetReconcileOptions::default(),
                    )
                    .map_err(map_err)?,
                )
            } else {
                None
            }
        };
        results.push(PresetExclusionItemReport {
            target_id: target.id,
            target_display_name: target.display_name,
            skill_id: skill.id.clone(),
            skill_name: skill.name.clone(),
            excluded,
            dry_run,
            reason: reason.map(str::to_string),
            reconcile,
        });
    }
    emit_json(&results, json)
}

pub(crate) fn run_presets_drift(
    store: &SkillStore,
    target_refs: &[String],
    preset_ref: Option<&str>,
    json: bool,
) -> Result<()> {
    let reports: Vec<TargetPresetDriftReport> = if !target_refs.is_empty() {
        let targets = resolve_target_refs(store, target_refs, false)?;
        let mut out = Vec::with_capacity(targets.len());
        for target in targets {
            out.push(
                preset_bindings::evaluate_target_preset_drift(store, &target.id)
                    .map_err(map_err)?,
            );
        }
        out
    } else if let Some(pref) = preset_ref {
        let preset = resolve_preset_ref(store, pref)?;
        let bindings =
            preset_bindings::list_target_preset_bindings(store, None, Some(&preset.id))
                .map_err(map_err)?;
        let mut target_ids: BTreeSet<String> = bindings.into_iter().map(|b| b.target_id).collect();
        let mut out = Vec::with_capacity(target_ids.len());
        for tid in std::mem::take(&mut target_ids) {
            out.push(preset_bindings::evaluate_target_preset_drift(store, &tid).map_err(map_err)?);
        }
        out
    } else {
        preset_bindings::evaluate_all_target_preset_drifts(store).map_err(map_err)?
    };

    if json {
        println!("{}", serde_json::to_string(&reports)?);
    } else if reports.is_empty() {
        println!("No bound targets found.");
    } else {
        for r in &reports {
            let preset_names: Vec<&str> =
                r.bound_presets.iter().map(|p| p.name.as_str()).collect();
            let blocked = r.blocked_disabled_count + r.blocked_foreign_count;
            println!(
                "{} [{}] ({}): presets=[{}] · in_sync={} missing={} excluded_present={} blocked={} ad_hoc={}",
                r.target_display_name,
                r.target_id,
                r.reachability,
                preset_names.join(", "),
                r.in_sync_count,
                r.missing_count,
                r.excluded_present_count,
                blocked,
                r.ad_hoc_extra_count
            );
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_presets_sync(
    store: &SkillStore,
    target_refs: &[String],
    preset_ref: Option<&str>,
    _all: bool,
    prune_extras: bool,
    allow_discard_copy_edits: bool,
    impact: bool,
    dry_run: bool,
    json: bool,
) -> Result<()> {
    let target_ids: Vec<String> = if !target_refs.is_empty() {
        resolve_target_refs(store, target_refs, false)?
            .into_iter()
            .map(|t| t.id)
            .collect()
    } else if let Some(pref) = preset_ref {
        let preset = resolve_preset_ref(store, pref)?;
        let bindings =
            preset_bindings::list_target_preset_bindings(store, None, Some(&preset.id))
                .map_err(map_err)?;
        bindings
            .into_iter()
            .map(|b| b.target_id)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    } else {
        let bindings =
            preset_bindings::list_target_preset_bindings(store, None, None).map_err(map_err)?;
        bindings
            .into_iter()
            .map(|b| b.target_id)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    };

    let mut impacts = Vec::new();
    if impact {
        for tid in &target_ids {
            impacts.push(
                preset_bindings::preview_target_reconcile_impact(store, tid, prune_extras)
                    .map_err(map_err)?,
            );
        }
    }

    let opts = TargetReconcileOptions {
        prune_extras,
        allow_discard_copy_edits,
        dry_run,
    };
    let mut results = Vec::with_capacity(target_ids.len());
    for tid in &target_ids {
        results.push(
            preset_bindings::reconcile_target_presets(store, tid, opts.clone()).map_err(map_err)?,
        );
    }

    let ok = results.iter().all(|r| r.ok);
    let report = PresetSyncReport {
        ok,
        dry_run,
        prune_extras,
        results,
        impacts,
    };
    emit_json(&report, json)
}

pub(crate) fn run_presets_suggest_bindings(
    store: &SkillStore,
    target_refs: &[String],
    apply: bool,
    dry_run: bool,
    json: bool,
) -> Result<()> {
    let suggestions: Vec<SuggestedTargetPresetBinding> = if target_refs.is_empty() {
        preset_bindings::suggest_target_preset_bindings(store, None).map_err(map_err)?
    } else {
        let targets = resolve_target_refs(store, target_refs, false)?;
        let mut out = Vec::new();
        for target in targets {
            out.extend(
                preset_bindings::suggest_target_preset_bindings(store, Some(&target.id))
                    .map_err(map_err)?,
            );
        }
        out
    };

    let mut applied_bindings = 0usize;
    let mut applied_exclusions = 0usize;
    let do_apply = apply && !dry_run;
    if do_apply {
        for suggestion in &suggestions {
            preset_bindings::bind_preset_to_target(
                store,
                &suggestion.target_id,
                &suggestion.preset_id,
            )
            .map_err(map_err)?;
            applied_bindings += 1;
            for skill_id in &suggestion.suggested_exclusions {
                preset_bindings::set_target_skill_exclusion(
                    store,
                    &suggestion.target_id,
                    skill_id,
                    true,
                    Some("suggested from existing target deployments"),
                )
                .map_err(map_err)?;
                applied_exclusions += 1;
            }
        }
    }

    let report = PresetSuggestBindingsCliReport {
        dry_run,
        applied: do_apply,
        applied_bindings,
        applied_exclusions,
        suggestions,
    };
    emit_json(&report, json)
}

pub(crate) fn run_preset_deploy_to_targets(
    store: &SkillStore,
    preset_ref: &str,
    target_refs: &[String],
    deploy: bool,
    dry_run: bool,
    json: bool,
) -> Result<()> {
    let preset = resolve_preset_ref(store, preset_ref)?;
    let skill_ids =
        preset_composition::resolve_preset_effective_skills(store, &preset.id).map_err(map_err)?;
    let targets = resolve_target_refs(store, target_refs, deploy)?;

    let mut items = Vec::with_capacity(targets.len());
    let mut all_ok = true;

    for target in targets {
        ensure_shared_target_if_live(store, &target, dry_run)?;
        if deploy {
            let outcome = target_deploy::batch_deploy_to_target(
                store,
                &skill_ids,
                &target.id,
                TargetDeployOptions {
                    dry_run,
                    ..Default::default()
                },
            )
            .map_err(map_err)?;
            if !outcome.ok {
                all_ok = false;
            }
            items.push(PresetTargetDeployItem {
                target_id: target.id,
                target_display_name: target.display_name,
                deploy: Some(outcome),
                undeploy: Vec::new(),
            });
        } else {
            let mut outcomes = Vec::new();
            for sid in &skill_ids {
                match target_deploy::undeploy_skill_from_target(
                    store,
                    sid,
                    &target.id,
                    TargetUndeployOptions {
                        dry_run,
                        allow_discard_unpushed_copy_edits: false,
                    },
                ) {
                    Ok(o) => {
                        if o.changed {
                            outcomes.push(o);
                        }
                    }
                    Err(err) => {
                        return Err(map_err(err));
                    }
                }
            }
            items.push(PresetTargetDeployItem {
                target_id: target.id,
                target_display_name: target.display_name,
                deploy: None,
                undeploy: outcomes,
            });
        }
    }

    let report = PresetTargetDeployReport {
        ok: all_ok,
        action: if deploy { "deploy" } else { "undeploy" }.to_string(),
        dry_run,
        preset_id: preset.id,
        preset_name: preset.name,
        effective_skill_count: skill_ids.len(),
        targets: items,
    };
    emit_json(&report, json)
}

pub(crate) fn collect_preset_target_statuses(
    store: &SkillStore,
    preset_id: &str,
    effective_skill_ids: &[String],
    requested_targets: &[String],
) -> Result<Vec<PresetTargetStatusItem>> {
    let bindings =
        preset_bindings::list_target_preset_bindings(store, None, Some(preset_id))
            .map_err(map_err)?;
    let bound_set: HashSet<String> = bindings.iter().map(|b| b.target_id.clone()).collect();

    let targets: Vec<DeploymentTargetRecord> = if !requested_targets.is_empty() {
        resolve_target_refs(store, requested_targets, false)?
    } else {
        let mut map: BTreeMap<String, DeploymentTargetRecord> = BTreeMap::new();
        for tid in &bound_set {
            if let Some(t) = store.get_deployment_target(tid)? {
                map.insert(t.id.clone(), t);
            }
        }
        map.into_values().collect()
    };

    let mut out = Vec::with_capacity(targets.len());
    for target in targets {
        let deployments = store.list_deployments_for_target(&target.id)?;
        let active_skills: HashSet<String> = deployments
            .into_iter()
            .filter(|d| d.enabled && d.status == "ok")
            .map(|d| d.skill_id)
            .collect();
        let exclusions: HashSet<String> =
            preset_bindings::list_target_preset_exclusions(store, Some(&target.id))
                .map_err(map_err)?
                .into_iter()
                .map(|e| e.skill_id)
                .collect();

        let total = effective_skill_ids.len();
        let excluded = effective_skill_ids
            .iter()
            .filter(|sid| exclusions.contains(*sid))
            .count();
        let desired = total.saturating_sub(excluded);
        let deployed = effective_skill_ids
            .iter()
            .filter(|sid| !exclusions.contains(*sid) && active_skills.contains(*sid))
            .count();
        let missing = desired.saturating_sub(deployed);
        let status = if desired == 0 {
            "empty"
        } else if deployed == 0 {
            "inactive"
        } else if missing == 0 {
            "active"
        } else {
            "partial"
        };
        out.push(PresetTargetStatusItem {
            bound: bound_set.contains(&target.id),
            target_id: target.id,
            target_display_name: target.display_name,
            target_kind: target.kind.as_str().to_string(),
            deployed,
            total: desired,
            missing,
            excluded,
            status: status.to_string(),
        });
    }
    Ok(out)
}

pub(crate) fn run_presets_current_compat(json: bool) -> Result<()> {
    if json {
        let report = PresetCurrentCompatReport {
            active: None,
            deprecated: true,
            replacement: "presets drift".to_string(),
        };
        println!("{}", serde_json::to_string(&report)?);
    } else {
        println!(
            "No global active preset (deprecated in v12; use `presets drift` or `presets bind <preset> --target <target>` instead)."
        );
    }
    Ok(())
}
