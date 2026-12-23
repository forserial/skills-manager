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
    PresetListSnapshotItem, PresetProvenanceSkill, PresetSummaryRef,
};
use app_lib::core::skill_identity;
use app_lib::core::skill_store::{ScenarioRecord, SkillRecord, SkillStore};
use app_lib::core::target_deploy::{
    self, BatchTargetDeployOutcome, TargetDeployOptions, TargetUndeployOptions,
    TargetUndeployOutcome,
};
use app_lib::core::target_registry::{
    self, hermes_profiles, DeploymentTargetRecord, SHARED_USER_AGENTS_TARGET_ID,
};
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

/// Maximum inline nesting depth for `PresetTreeNode` (`CODEX-W9-W2-4`).
/// Keeps `serde_json` serialization well below its 128-level recursion limit
/// and keeps default `Drop` stack depth strictly bounded while preserving full
/// DAG coverage via `PresetTreeReport::continuations`.
pub(crate) const MAX_TREE_INLINE_DEPTH: usize = 32;
const MAX_TEXT_INDENT_DEPTH: usize = 12;

#[derive(Debug, Clone, Serialize)]
pub(crate) struct PresetTreeNode {
    pub preset_id: String,
    pub name: String,
    pub direct_skill_count: usize,
    pub effective_skill_count: usize,
    pub bound_target_count: usize,
    /// True when this preset's subtree was already expanded earlier in the
    /// same tree output (diamond/shared descendant reference), bounding tree
    /// size linearly to `O(|V| + |E|)` (`CODEX-W9-W2-4`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub already_expanded: bool,
    /// True when inline nesting hit `MAX_TREE_INLINE_DEPTH` and unexpanded
    /// children were moved to `PresetTreeReport::continuations` (`CODEX-W9-W2-4`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub depth_truncated: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub truncated_child_ids: Vec<String>,
    /// True DAG depth of a continuation root inside `PresetTreeReport::continuations`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continued_from_depth: Option<usize>,
    pub children: Vec<PresetTreeNode>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct PresetTreeReport {
    pub roots: Vec<PresetTreeNode>,
    /// Flat depth-bounded continuation subtrees for chains deeper than
    /// `MAX_TREE_INLINE_DEPTH`, keeping every preset visible while bounding
    /// JSON nesting and stack depth (`CODEX-W9-W2-4`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub continuations: Vec<PresetTreeNode>,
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
    pub ok: bool,
    pub policy_written: bool,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct PresetExclusionItemReport {
    pub ok: bool,
    pub policy_written: bool,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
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
pub(crate) struct PresetTargetUndeployFailure {
    pub skill_id: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct PresetTargetDeployItem {
    pub ok: bool,
    pub target_id: String,
    pub target_display_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deploy: Option<BatchTargetDeployOutcome>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub undeploy: Vec<TargetUndeployOutcome>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failed: Vec<PresetTargetUndeployFailure>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_agents: Option<serde_json::Value>,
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
    let bound_target_ids: Vec<String> = bindings.into_iter().map(|b| b.target_id).collect();
    let drifts = preset_bindings::evaluate_target_preset_drifts_for_targets(store, &bound_target_ids)
        .map_err(map_err)?;
    let bound_targets: Vec<PresetBoundTargetSummary> = drifts
        .into_iter()
        .map(|drift| PresetBoundTargetSummary {
            target_id: drift.target_id,
            target_display_name: drift.target_display_name,
            target_kind: drift.target_kind.as_str().to_string(),
            reachability: drift.reachability,
            in_sync_count: drift.in_sync_count,
            missing_count: drift.missing_count,
            excluded_present_count: drift.excluded_present_count,
            blocked_count: drift.blocked_disabled_count + drift.blocked_foreign_count,
            ad_hoc_extra_count: drift.ad_hoc_extra_count,
        })
        .collect();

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

fn resolve_preset_ref_in_snapshot<'a>(
    items: &'a [PresetListSnapshotItem],
    reference: &str,
) -> Result<&'a PresetListSnapshotItem> {
    let trimmed = reference.trim();
    if trimmed.is_empty() {
        bail!("preset reference must not be empty");
    }
    if let Some(exact_id) = items.iter().find(|it| it.scenario.id == trimmed) {
        return Ok(exact_id);
    }
    if let Some(exact_name) = items.iter().find(|it| it.scenario.name == trimmed) {
        return Ok(exact_name);
    }
    let ci_matches: Vec<&PresetListSnapshotItem> = items
        .iter()
        .filter(|it| it.scenario.name.eq_ignore_ascii_case(trimmed))
        .collect();
    match ci_matches.len() {
        1 => Ok(ci_matches[0]),
        0 => bail!("preset not found: {trimmed}"),
        _ => {
            let names: Vec<String> = ci_matches
                .iter()
                .map(|it| format!("{} ({})", it.scenario.name, it.scenario.id))
                .collect();
            bail!(
                "ambiguous preset reference '{trimmed}'; matches: {}",
                names.join(", ")
            )
        }
    }
}

pub(crate) fn build_preset_tree_report(
    store: &SkillStore,
    reference: Option<&str>,
) -> Result<PresetTreeReport> {
    // Load all scenarios, direct/effective counts, direct include edges, and
    // binding counts in ONE atomic SQLite read transaction without building
    // `O(|V|^2)` transitive ancestor vectors (`CODEX-W9-W2-4`, `CODEX-W9-W2-8`).
    let snapshot_items: Vec<PresetListSnapshotItem> =
        preset_composition::load_preset_list_snapshot(store).map_err(map_err)?;
    let by_id: HashMap<&str, &PresetListSnapshotItem> = snapshot_items
        .iter()
        .map(|item| (item.scenario.id.as_str(), item))
        .collect();

    // Resolve any requested preset reference directly against the captured
    // snapshot rows instead of issuing a second store read.
    let root_ids: Vec<String> = if let Some(r) = reference {
        vec![resolve_preset_ref_in_snapshot(&snapshot_items, r)?
            .scenario
            .id
            .clone()]
    } else {
        let top_level: Vec<String> = snapshot_items
            .iter()
            .filter(|item| item.included_by_preset_ids.is_empty())
            .map(|item| item.scenario.id.clone())
            .collect();
        if top_level.is_empty() {
            snapshot_items
                .iter()
                .map(|item| item.scenario.id.clone())
                .collect()
        } else {
            top_level
        }
    };

    // Iterative explicit-stack tree builder with BOTH global DAG deduplication
    // AND bounded inline nesting depth (`MAX_TREE_INLINE_DEPTH = 32`), moving
    // deeper chain segments into flat `continuations` so `serde_json`
    // serialization, default `Drop`, and total memory stay strictly linear and
    // stack-safe on both dense diamonds and 300+ deep chains (`CODEX-W9-W2-4`).
    struct BuildFrame {
        preset_id: String,
        inline_depth: usize,
        actual_depth: usize,
        continued_from_depth: Option<usize>,
        already_expanded: bool,
        depth_truncated: bool,
        truncated_child_ids: Vec<String>,
        child_ids: Vec<String>,
        next_child_idx: usize,
        built_children: Vec<PresetTreeNode>,
    }

    let mut expanded_globally: HashSet<String> = HashSet::new();
    let mut pending_continuations: std::collections::VecDeque<(String, usize)> =
        std::collections::VecDeque::new();

    let make_frame = |id: &str,
                      inline_depth: usize,
                      actual_depth: usize,
                      continued_from_depth: Option<usize>,
                      expanded: &mut HashSet<String>,
                      continuations: &mut std::collections::VecDeque<(String, usize)>|
     -> BuildFrame {
        let first_time = expanded.insert(id.to_string());
        let raw_children: Vec<String> = if first_time {
            by_id
                .get(id)
                .map(|item| item.included_preset_ids.clone())
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let (child_ids, depth_truncated, truncated_child_ids) =
            if !raw_children.is_empty() && inline_depth >= MAX_TREE_INLINE_DEPTH {
                for cid in &raw_children {
                    continuations.push_back((cid.clone(), actual_depth + 1));
                }
                (Vec::new(), true, raw_children)
            } else {
                (raw_children, false, Vec::new())
            };
        BuildFrame {
            preset_id: id.to_string(),
            inline_depth,
            actual_depth,
            continued_from_depth,
            already_expanded: !first_time,
            depth_truncated,
            truncated_child_ids,
            child_ids,
            next_child_idx: 0,
            built_children: Vec::new(),
        }
    };

    let finish_frame = |frame: BuildFrame| -> PresetTreeNode {
        let item = by_id.get(frame.preset_id.as_str()).copied();
        PresetTreeNode {
            preset_id: frame.preset_id.clone(),
            name: item
                .map(|it| it.scenario.name.clone())
                .unwrap_or(frame.preset_id),
            direct_skill_count: item.map(|it| it.direct_skill_count).unwrap_or(0),
            effective_skill_count: item.map(|it| it.effective_skill_count).unwrap_or(0),
            bound_target_count: item.map(|it| it.bound_target_count).unwrap_or(0),
            already_expanded: frame.already_expanded,
            depth_truncated: frame.depth_truncated,
            truncated_child_ids: frame.truncated_child_ids,
            continued_from_depth: frame.continued_from_depth,
            children: frame.built_children,
        }
    };

    let build_subtree = |start_id: &str,
                         start_actual_depth: usize,
                         continued_from_depth: Option<usize>,
                         expanded: &mut HashSet<String>,
                         continuations: &mut std::collections::VecDeque<(String, usize)>|
     -> PresetTreeNode {
        let mut stack: Vec<BuildFrame> = vec![make_frame(
            start_id,
            0,
            start_actual_depth,
            continued_from_depth,
            expanded,
            continuations,
        )];
        loop {
            let next_child = {
                let top = stack.last_mut().expect("non-empty tree stack");
                if top.next_child_idx < top.child_ids.len() {
                    let cid = top.child_ids[top.next_child_idx].clone();
                    top.next_child_idx += 1;
                    Some((cid, top.inline_depth + 1, top.actual_depth + 1))
                } else {
                    None
                }
            };
            if let Some((child_id, next_inline, next_actual)) = next_child {
                stack.push(make_frame(
                    &child_id,
                    next_inline,
                    next_actual,
                    None,
                    expanded,
                    continuations,
                ));
            } else {
                let finished = finish_frame(stack.pop().expect("non-empty tree stack"));
                if let Some(parent) = stack.last_mut() {
                    parent.built_children.push(finished);
                } else {
                    return finished;
                }
            }
        }
    };

    let mut roots = Vec::with_capacity(root_ids.len());
    for rid in root_ids {
        roots.push(build_subtree(
            &rid,
            0,
            None,
            &mut expanded_globally,
            &mut pending_continuations,
        ));
    }

    let mut continuations = Vec::new();
    while let Some((cont_id, start_depth)) = pending_continuations.pop_front() {
        if expanded_globally.contains(&cont_id) {
            continue;
        }
        continuations.push(build_subtree(
            &cont_id,
            start_depth,
            Some(start_depth),
            &mut expanded_globally,
            &mut pending_continuations,
        ));
    }

    Ok(PresetTreeReport {
        roots,
        continuations,
    })
}

pub(crate) fn render_preset_tree_text(report: &PresetTreeReport) -> String {
    use std::fmt::Write;
    if report.roots.is_empty() {
        return "No presets found.\n".to_string();
    }
    let mut out = String::new();
    // Explicit-stack iterative preorder traversal with capped visual indent
    // (`MAX_TEXT_INDENT_DEPTH`) so deep chains emit strictly linear `O(N)`
    // bytes instead of `O(N^2)` spaces (`CODEX-W9-W2-4`).
    let mut stack: Vec<(&PresetTreeNode, usize)> = Vec::new();
    for node in report.continuations.iter().rev() {
        let base_depth = node.continued_from_depth.unwrap_or(0);
        stack.push((node, base_depth));
    }
    for node in report.roots.iter().rev() {
        stack.push((node, 0usize));
    }
    while let Some((node, actual_depth)) = stack.pop() {
        let capped_indent = actual_depth.min(MAX_TEXT_INDENT_DEPTH);
        let pad = "  ".repeat(capped_indent);
        let prefix = if actual_depth == 0 { "" } else { "└─ " };
        let depth_tag = if actual_depth > MAX_TEXT_INDENT_DEPTH {
            format!("[depth={actual_depth}] ")
        } else {
            String::new()
        };
        let bound_part = if node.bound_target_count > 0 {
            format!(" · {} bound target(s)", node.bound_target_count)
        } else {
            String::new()
        };
        let shared_part = if node.already_expanded {
            " (shared, already expanded)"
        } else if node.depth_truncated {
            " (continued below)"
        } else {
            ""
        };
        let _ = writeln!(
            out,
            "{pad}{prefix}{depth_tag}{} [{}] ({} direct, {} effective{bound_part}){shared_part}",
            node.name,
            node.preset_id,
            node.direct_skill_count,
            node.effective_skill_count
        );
        for child in node.children.iter().rev() {
            stack.push((child, actual_depth + 1));
        }
    }
    out
}

pub(crate) fn run_presets_tree(
    store: &SkillStore,
    reference: Option<&str>,
    json: bool,
) -> Result<()> {
    let report = build_preset_tree_report(store, reference)?;
    if json {
        println!("{}", serde_json::to_string(&report)?);
    } else {
        print!("{}", render_preset_tree_text(&report));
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
    let mut child_ids = Vec::with_capacity(child_refs.len());
    let mut seen = HashSet::new();
    for raw in child_refs {
        let child = resolve_preset_ref(store, raw)?;
        if seen.insert(child.id.clone()) {
            child_ids.push(child.id);
        }
    }

    // Perform read-validate-write under ONE RepoLock with incremental
    // `PresetIncludeEditOp::Add` / `Remove` deferred semantics (`CODEX-W9-W2-1`).
    let outcome = if include {
        preset_composition::add_preset_includes(store, &parent.id, &child_ids, dry_run)
            .map_err(map_err)?
    } else {
        preset_composition::remove_preset_includes(store, &parent.id, &child_ids, dry_run)
            .map_err(map_err)?
    };

    let report = PresetIncludeMutationReport {
        ok: true,
        action: if include { "include" } else { "uninclude" }.to_string(),
        dry_run,
        preset_id: parent.id,
        preset_name: parent.name,
        changed_preset_ids: outcome.changed_preset_ids,
        included_preset_ids: outcome.included_preset_ids,
        effective_skill_count_before: outcome.effective_skill_count_before,
        effective_skill_count_after: outcome.effective_skill_count_after,
    };
    emit_json(&report, json)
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

pub(crate) fn execute_presets_bind(
    store: &SkillStore,
    preset_ref: &str,
    target_refs: &[String],
    sync: bool,
    dry_run: bool,
) -> Result<Vec<PresetBindItemReport>> {
    hermes_profiles::with_wsl_probe_pass(|| {
        if dry_run {
            skill_identity::with_physical_path_cache(|| {
                execute_presets_bind_in_pass(store, preset_ref, target_refs, sync, dry_run)
            })
        } else {
            execute_presets_bind_in_pass(store, preset_ref, target_refs, sync, dry_run)
        }
    })
}

fn execute_presets_bind_in_pass(
    store: &SkillStore,
    preset_ref: &str,
    target_refs: &[String],
    sync: bool,
    dry_run: bool,
) -> Result<Vec<PresetBindItemReport>> {
    let preset = resolve_preset_ref(store, preset_ref)?;
    let targets = resolve_target_refs(store, target_refs, true)?;
    let mut results = Vec::with_capacity(targets.len());

    // Never short-circuit mid-batch with `?` on per-target policy-write or
    // reconcile hard errors: convert each target error into a structured
    // receipt distinguishing policy-write success from reconcile failure,
    // finish remaining targets, emit the full report, then exit non-zero
    // (`CODEX-W9-W2-3`).
    for target in targets {
        if let Err(err) = ensure_shared_target_if_live(store, &target, dry_run) {
            results.push(PresetBindItemReport {
                ok: false,
                policy_written: false,
                target_id: target.id,
                target_display_name: target.display_name,
                preset_id: preset.id.clone(),
                preset_name: preset.name.clone(),
                dry_run,
                already_bound: false,
                binding: None,
                reconcile: None,
                error: Some(format!("{err:#}")),
            });
            continue;
        }
        let existing_all =
            match preset_bindings::list_target_preset_bindings(store, Some(&target.id), None) {
                Ok(rows) => rows,
                Err(err) => {
                    results.push(PresetBindItemReport {
                        ok: false,
                        policy_written: false,
                        target_id: target.id,
                        target_display_name: target.display_name,
                        preset_id: preset.id.clone(),
                        preset_name: preset.name.clone(),
                        dry_run,
                        already_bound: false,
                        binding: None,
                        reconcile: None,
                        error: Some(err.message),
                    });
                    continue;
                }
            };
        let existing_for_preset = existing_all
            .iter()
            .find(|b| b.preset_id == preset.id)
            .cloned();
        let already_bound = existing_for_preset.is_some();

        if dry_run {
            let mut item_ok = true;
            let mut item_err = None;
            let reconcile = if sync {
                let mut projected_bindings: Vec<String> =
                    existing_all.into_iter().map(|b| b.preset_id).collect();
                if !projected_bindings.iter().any(|id| id == &preset.id) {
                    projected_bindings.push(preset.id.clone());
                }
                match preset_bindings::list_target_preset_exclusions(store, Some(&target.id)) {
                    Ok(excl_rows) => {
                        let projected_exclusions: Vec<(String, Option<String>)> = excl_rows
                            .into_iter()
                            .map(|e| (e.skill_id, e.reason))
                            .collect();
                        match preset_bindings::preview_reconcile_target_with_projected_policy(
                            store,
                            &target.id,
                            &projected_bindings,
                            &projected_exclusions,
                            TargetReconcileOptions::default(),
                        ) {
                            Ok(rec) => {
                                item_ok = rec.ok;
                                Some(rec)
                            }
                            Err(err) => {
                                item_ok = false;
                                item_err = Some(err.message);
                                None
                            }
                        }
                    }
                    Err(err) => {
                        item_ok = false;
                        item_err = Some(err.message);
                        None
                    }
                }
            } else {
                None
            };
            results.push(PresetBindItemReport {
                ok: item_ok,
                policy_written: false,
                target_id: target.id,
                target_display_name: target.display_name,
                preset_id: preset.id.clone(),
                preset_name: preset.name.clone(),
                dry_run: true,
                already_bound,
                binding: existing_for_preset,
                reconcile,
                error: item_err,
            });
        } else {
            let binding =
                match preset_bindings::bind_preset_to_target(store, &target.id, &preset.id) {
                    Ok(b) => b,
                    Err(err) => {
                        results.push(PresetBindItemReport {
                            ok: false,
                            policy_written: false,
                            target_id: target.id,
                            target_display_name: target.display_name,
                            preset_id: preset.id.clone(),
                            preset_name: preset.name.clone(),
                            dry_run: false,
                            already_bound,
                            binding: None,
                            reconcile: None,
                            error: Some(err.message),
                        });
                        continue;
                    }
                };
            let (item_ok, reconcile, item_err) = if sync {
                match preset_bindings::reconcile_target_presets(
                    store,
                    &target.id,
                    TargetReconcileOptions::default(),
                ) {
                    Ok(rec) => (rec.ok, Some(rec), None),
                    Err(err) => (false, None, Some(err.message)),
                }
            } else {
                (true, None, None)
            };
            results.push(PresetBindItemReport {
                ok: item_ok,
                policy_written: true,
                target_id: target.id,
                target_display_name: target.display_name,
                preset_id: preset.id.clone(),
                preset_name: preset.name.clone(),
                dry_run: false,
                already_bound,
                binding: Some(binding),
                reconcile,
                error: item_err,
            });
        }
    }
    Ok(results)
}

pub(crate) fn run_presets_bind(
    store: &SkillStore,
    preset_ref: &str,
    target_refs: &[String],
    sync: bool,
    dry_run: bool,
    json: bool,
) -> Result<()> {
    let results = execute_presets_bind(store, preset_ref, target_refs, sync, dry_run)?;
    emit_json(&results, json)?;
    if !dry_run {
        let failed = results.iter().filter(|r| !r.ok).count();
        if failed > 0 {
            bail!("preset bind failed for {failed} target(s)");
        }
    }
    Ok(())
}

pub(crate) fn execute_presets_unbind(
    store: &SkillStore,
    preset_ref: &str,
    target_refs: &[String],
    keep_deployed: bool,
    allow_discard_copy_edits: bool,
    dry_run: bool,
) -> Result<Vec<UnbindPresetResult>> {
    hermes_profiles::with_wsl_probe_pass(|| {
        if dry_run {
            skill_identity::with_physical_path_cache(|| {
                execute_presets_unbind_in_pass(
                    store,
                    preset_ref,
                    target_refs,
                    keep_deployed,
                    allow_discard_copy_edits,
                    dry_run,
                )
            })
        } else {
            execute_presets_unbind_in_pass(
                store,
                preset_ref,
                target_refs,
                keep_deployed,
                allow_discard_copy_edits,
                dry_run,
            )
        }
    })
}

fn execute_presets_unbind_in_pass(
    store: &SkillStore,
    preset_ref: &str,
    target_refs: &[String],
    keep_deployed: bool,
    allow_discard_copy_edits: bool,
    dry_run: bool,
) -> Result<Vec<UnbindPresetResult>> {
    let preset = resolve_preset_ref(store, preset_ref)?;
    let targets = resolve_target_refs(store, target_refs, false)?;
    let mut results: Vec<UnbindPresetResult> = Vec::with_capacity(targets.len());
    for target in targets {
        match preset_bindings::unbind_preset_from_target(
            store,
            &target.id,
            &preset.id,
            keep_deployed,
            allow_discard_copy_edits,
            dry_run,
        ) {
            Ok(res) => results.push(res),
            Err(err) => results.push(UnbindPresetResult {
                ok: false,
                dry_run,
                target_id: target.id,
                preset_id: preset.id.clone(),
                keep_deployed,
                was_bound: true,
                status: "error".to_string(),
                status_reason: Some(err.message),
                binding_retained: true,
                undeployed_skill_ids: Vec::new(),
                undeployed_paths: Vec::new(),
                preserved_shared_skill_ids: Vec::new(),
                blocked: Vec::new(),
                failed: Vec::new(),
            }),
        }
    }
    Ok(results)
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
    let results = execute_presets_unbind(
        store,
        preset_ref,
        target_refs,
        keep_deployed,
        allow_discard_copy_edits,
        dry_run,
    )?;
    emit_json(&results, json)?;
    if !dry_run {
        let failed = results
            .iter()
            .filter(|r| !r.ok || r.binding_retained)
            .count();
        if failed > 0 {
            bail!("preset unbind failed or retained binding for {failed} target(s)");
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn execute_presets_exclude(
    store: &SkillStore,
    skill_ref: &str,
    target_refs: &[String],
    excluded: bool,
    reason: Option<&str>,
    sync: bool,
    dry_run: bool,
) -> Result<Vec<PresetExclusionItemReport>> {
    hermes_profiles::with_wsl_probe_pass(|| {
        if dry_run {
            skill_identity::with_physical_path_cache(|| {
                execute_presets_exclude_in_pass(
                    store,
                    skill_ref,
                    target_refs,
                    excluded,
                    reason,
                    sync,
                    dry_run,
                )
            })
        } else {
            execute_presets_exclude_in_pass(
                store,
                skill_ref,
                target_refs,
                excluded,
                reason,
                sync,
                dry_run,
            )
        }
    })
}

#[allow(clippy::too_many_arguments)]
fn execute_presets_exclude_in_pass(
    store: &SkillStore,
    skill_ref: &str,
    target_refs: &[String],
    excluded: bool,
    reason: Option<&str>,
    sync: bool,
    dry_run: bool,
) -> Result<Vec<PresetExclusionItemReport>> {
    let skill = resolve_skill_ref(store, skill_ref)?;
    let targets = resolve_target_refs(store, target_refs, true)?;
    let mut results = Vec::with_capacity(targets.len());

    for target in targets {
        if let Err(err) = ensure_shared_target_if_live(store, &target, dry_run) {
            results.push(PresetExclusionItemReport {
                ok: false,
                policy_written: false,
                target_id: target.id,
                target_display_name: target.display_name,
                skill_id: skill.id.clone(),
                skill_name: skill.name.clone(),
                excluded,
                dry_run,
                reason: reason.map(str::to_string),
                reconcile: None,
                error: Some(format!("{err:#}")),
            });
            continue;
        }
        if dry_run {
            let mut item_ok = true;
            let mut item_err = None;
            let reconcile = if sync {
                match (
                    preset_bindings::list_target_preset_bindings(store, Some(&target.id), None),
                    preset_bindings::list_target_preset_exclusions(store, Some(&target.id)),
                ) {
                    (Ok(b_rows), Ok(e_rows)) => {
                        let current_bindings: Vec<String> =
                            b_rows.into_iter().map(|b| b.preset_id).collect();
                        let mut projected_exclusions: Vec<(String, Option<String>)> = e_rows
                            .into_iter()
                            .filter(|e| e.skill_id != skill.id)
                            .map(|e| (e.skill_id, e.reason))
                            .collect();
                        if excluded {
                            projected_exclusions.push((skill.id.clone(), reason.map(str::to_string)));
                        }
                        match preset_bindings::preview_reconcile_target_with_projected_policy(
                            store,
                            &target.id,
                            &current_bindings,
                            &projected_exclusions,
                            TargetReconcileOptions::default(),
                        ) {
                            Ok(rec) => {
                                item_ok = rec.ok;
                                Some(rec)
                            }
                            Err(err) => {
                                item_ok = false;
                                item_err = Some(err.message);
                                None
                            }
                        }
                    }
                    (Err(err), _) | (_, Err(err)) => {
                        item_ok = false;
                        item_err = Some(err.message);
                        None
                    }
                }
            } else {
                None
            };
            results.push(PresetExclusionItemReport {
                ok: item_ok,
                policy_written: false,
                target_id: target.id,
                target_display_name: target.display_name,
                skill_id: skill.id.clone(),
                skill_name: skill.name.clone(),
                excluded,
                dry_run: true,
                reason: reason.map(str::to_string),
                reconcile,
                error: item_err,
            });
        } else {
            if let Err(err) = preset_bindings::set_target_skill_exclusion(
                store,
                &target.id,
                &skill.id,
                excluded,
                reason,
            ) {
                results.push(PresetExclusionItemReport {
                    ok: false,
                    policy_written: false,
                    target_id: target.id,
                    target_display_name: target.display_name,
                    skill_id: skill.id.clone(),
                    skill_name: skill.name.clone(),
                    excluded,
                    dry_run: false,
                    reason: reason.map(str::to_string),
                    reconcile: None,
                    error: Some(err.message),
                });
                continue;
            }
            let (item_ok, reconcile, item_err) = if sync {
                match preset_bindings::reconcile_target_presets(
                    store,
                    &target.id,
                    TargetReconcileOptions::default(),
                ) {
                    Ok(rec) => (rec.ok, Some(rec), None),
                    Err(err) => (false, None, Some(err.message)),
                }
            } else {
                (true, None, None)
            };
            results.push(PresetExclusionItemReport {
                ok: item_ok,
                policy_written: true,
                target_id: target.id,
                target_display_name: target.display_name,
                skill_id: skill.id.clone(),
                skill_name: skill.name.clone(),
                excluded,
                dry_run: false,
                reason: reason.map(str::to_string),
                reconcile,
                error: item_err,
            });
        }
    }
    Ok(results)
}

#[allow(clippy::too_many_arguments)]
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
    let results =
        execute_presets_exclude(store, skill_ref, target_refs, excluded, reason, sync, dry_run)?;
    emit_json(&results, json)?;
    if !dry_run {
        let failed = results.iter().filter(|r| !r.ok).count();
        if failed > 0 {
            let verb = if excluded { "exclude" } else { "unexclude" };
            bail!("preset {verb} failed for {failed} target(s)");
        }
    }
    Ok(())
}

pub(crate) fn run_presets_drift(
    store: &SkillStore,
    target_refs: &[String],
    preset_ref: Option<&str>,
    json: bool,
) -> Result<()> {
    hermes_profiles::with_wsl_probe_pass(|| {
        run_presets_drift_in_pass(store, target_refs, preset_ref, json)
    })
}

fn run_presets_drift_in_pass(
    store: &SkillStore,
    target_refs: &[String],
    preset_ref: Option<&str>,
    json: bool,
) -> Result<()> {
    if !target_refs.is_empty() && preset_ref.is_some() {
        bail!("--target and --preset cannot be combined on `presets drift`");
    }

    let reports: Vec<TargetPresetDriftReport> = if !target_refs.is_empty() {
        let target_ids: Vec<String> = resolve_target_refs(store, target_refs, false)?
            .into_iter()
            .map(|t| t.id)
            .collect();
        preset_bindings::evaluate_target_preset_drifts_for_targets(store, &target_ids)
            .map_err(map_err)?
    } else if let Some(pref) = preset_ref {
        let preset = resolve_preset_ref(store, pref)?;
        let bindings =
            preset_bindings::list_target_preset_bindings(store, None, Some(&preset.id))
                .map_err(map_err)?;
        let target_ids: Vec<String> = bindings
            .into_iter()
            .map(|b| b.target_id)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        preset_bindings::evaluate_target_preset_drifts_for_targets(store, &target_ids)
            .map_err(map_err)?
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
pub(crate) fn execute_presets_sync(
    store: &SkillStore,
    target_refs: &[String],
    preset_ref: Option<&str>,
    all: bool,
    prune_extras: bool,
    allow_discard_copy_edits: bool,
    impact: bool,
    dry_run: bool,
) -> Result<PresetSyncReport> {
    hermes_profiles::with_wsl_probe_pass(|| {
        // Share one read-only physical cache across `--impact --dry-run`; in
        // live mode never share pre-lock impact preview observations with
        // locked reconcile (`CODEX-SMD1J-1`).
        if dry_run {
            skill_identity::with_physical_path_cache(|| {
                execute_presets_sync_in_pass(
                    store,
                    target_refs,
                    preset_ref,
                    all,
                    prune_extras,
                    allow_discard_copy_edits,
                    impact,
                    dry_run,
                )
            })
        } else {
            execute_presets_sync_in_pass(
                store,
                target_refs,
                preset_ref,
                all,
                prune_extras,
                allow_discard_copy_edits,
                impact,
                dry_run,
            )
        }
    })
}

#[allow(clippy::too_many_arguments)]
fn execute_presets_sync_in_pass(
    store: &SkillStore,
    target_refs: &[String],
    preset_ref: Option<&str>,
    all: bool,
    prune_extras: bool,
    allow_discard_copy_edits: bool,
    impact: bool,
    dry_run: bool,
) -> Result<PresetSyncReport> {
    let selector_count =
        usize::from(!target_refs.is_empty()) + usize::from(preset_ref.is_some()) + usize::from(all);
    if selector_count > 1 {
        bail!("--target, --preset, and --all are mutually exclusive on `presets sync`");
    }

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
    let mut impact_errors: HashMap<String, String> = HashMap::new();
    if impact {
        for tid in &target_ids {
            match preset_bindings::preview_target_reconcile_impact(store, tid, prune_extras) {
                Ok(preview) => impacts.push(preview),
                Err(err) => {
                    impact_errors.insert(tid.clone(), err.message);
                }
            }
        }
    }

    let opts = TargetReconcileOptions {
        prune_extras,
        allow_discard_copy_edits,
        dry_run,
    };
    let mut results = Vec::with_capacity(target_ids.len());
    for tid in &target_ids {
        match preset_bindings::reconcile_target_presets(store, tid, opts.clone()) {
            Ok(mut res) => {
                if let Some(imp_err) = impact_errors.get(tid) {
                    res.ok = false;
                    res.status_reason = Some(match res.status_reason {
                        Some(prev) => format!("{prev}; impact preview error: {imp_err}"),
                        None => format!("impact preview error: {imp_err}"),
                    });
                }
                results.push(res);
            }
            Err(err) => {
                let display_name = store
                    .get_deployment_target(tid)
                    .ok()
                    .flatten()
                    .map(|t| t.display_name)
                    .unwrap_or_else(|| tid.clone());
                results.push(TargetReconcileResult {
                    ok: false,
                    dry_run,
                    target_id: tid.clone(),
                    target_display_name: display_name,
                    status: "error".to_string(),
                    status_reason: Some(err.message),
                    deployed: Vec::new(),
                    undeployed: Vec::new(),
                    pruned: Vec::new(),
                    blocked: Vec::new(),
                    failed: Vec::new(),
                    identity_warnings: Vec::new(),
                });
            }
        }
    }

    let ok = results.iter().all(|r| r.ok);
    Ok(PresetSyncReport {
        ok,
        dry_run,
        prune_extras,
        results,
        impacts,
    })
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_presets_sync(
    store: &SkillStore,
    target_refs: &[String],
    preset_ref: Option<&str>,
    all: bool,
    prune_extras: bool,
    allow_discard_copy_edits: bool,
    impact: bool,
    dry_run: bool,
    json: bool,
) -> Result<()> {
    let report = execute_presets_sync(
        store,
        target_refs,
        preset_ref,
        all,
        prune_extras,
        allow_discard_copy_edits,
        impact,
        dry_run,
    )?;
    let ok = report.ok;
    let failed_count = report.results.iter().filter(|r| !r.ok).count();
    emit_json(&report, json)?;
    if !dry_run && !ok {
        bail!("preset sync failed for {failed_count} target(s)");
    }
    Ok(())
}

pub(crate) fn run_presets_suggest_bindings(
    store: &SkillStore,
    target_refs: &[String],
    apply: bool,
    dry_run: bool,
    json: bool,
) -> Result<()> {
    hermes_profiles::with_wsl_probe_pass(|| {
        run_presets_suggest_bindings_in_pass(store, target_refs, apply, dry_run, json)
    })
}

fn run_presets_suggest_bindings_in_pass(
    store: &SkillStore,
    target_refs: &[String],
    apply: bool,
    dry_run: bool,
    json: bool,
) -> Result<()> {
    let target_ids: Option<Vec<String>> = if target_refs.is_empty() {
        None
    } else {
        Some(
            resolve_target_refs(store, target_refs, false)?
                .into_iter()
                .map(|t| t.id)
                .collect(),
        )
    };

    let do_apply = apply && !dry_run;
    let (suggestions, applied_bindings, applied_exclusions) = if do_apply {
        let applied = preset_bindings::apply_suggested_target_preset_bindings_for_targets(
            store,
            target_ids.as_deref(),
        )
        .map_err(map_err)?;
        (
            applied.suggestions,
            applied.applied_bindings,
            applied.applied_exclusions,
        )
    } else {
        let suggestions = match target_ids.as_deref() {
            None => preset_bindings::suggest_target_preset_bindings(store, None).map_err(map_err)?,
            Some(ids) => {
                let mut out = Vec::new();
                for tid in ids {
                    out.extend(
                        preset_bindings::suggest_target_preset_bindings(store, Some(tid))
                            .map_err(map_err)?,
                    );
                }
                out
            }
        };
        (suggestions, 0, 0)
    };

    let report = PresetSuggestBindingsCliReport {
        dry_run,
        applied: do_apply,
        applied_bindings,
        applied_exclusions,
        suggestions,
    };
    emit_json(&report, json)
}

pub(crate) fn execute_preset_deploy_to_resolved_targets(
    store: &SkillStore,
    preset: &ScenarioRecord,
    skill_ids: &[String],
    targets: Vec<DeploymentTargetRecord>,
    deploy: bool,
    dry_run: bool,
    fallback_agents: Option<(serde_json::Value, bool)>,
) -> Result<PresetTargetDeployReport> {
    hermes_profiles::with_wsl_probe_pass(|| {
        if dry_run {
            skill_identity::with_physical_path_cache(|| {
                execute_preset_deploy_to_resolved_targets_in_pass(
                    store,
                    preset,
                    skill_ids,
                    targets,
                    deploy,
                    dry_run,
                    fallback_agents,
                )
            })
        } else {
            execute_preset_deploy_to_resolved_targets_in_pass(
                store,
                preset,
                skill_ids,
                targets,
                deploy,
                dry_run,
                fallback_agents,
            )
        }
    })
}

fn execute_preset_deploy_to_resolved_targets_in_pass(
    store: &SkillStore,
    preset: &ScenarioRecord,
    skill_ids: &[String],
    targets: Vec<DeploymentTargetRecord>,
    deploy: bool,
    dry_run: bool,
    fallback_agents: Option<(serde_json::Value, bool)>,
) -> Result<PresetTargetDeployReport> {
    let mut items = Vec::with_capacity(targets.len());
    let mut all_ok = fallback_agents.as_ref().map(|(_, ok)| *ok).unwrap_or(true);

    for target in targets {
        if let Err(err) = ensure_shared_target_if_live(store, &target, dry_run) {
            all_ok = false;
            items.push(PresetTargetDeployItem {
                ok: false,
                target_id: target.id,
                target_display_name: target.display_name,
                deploy: None,
                undeploy: Vec::new(),
                failed: vec![PresetTargetUndeployFailure {
                    skill_id: String::new(),
                    message: format!("{err:#}"),
                }],
            });
            continue;
        }
        if deploy {
            match target_deploy::batch_deploy_to_target(
                store,
                skill_ids,
                &target.id,
                TargetDeployOptions {
                    dry_run,
                    ..Default::default()
                },
            ) {
                Ok(outcome) => {
                    let target_ok = outcome.ok;
                    if !target_ok {
                        all_ok = false;
                    }
                    items.push(PresetTargetDeployItem {
                        ok: target_ok,
                        target_id: target.id,
                        target_display_name: target.display_name,
                        deploy: Some(outcome),
                        undeploy: Vec::new(),
                        failed: Vec::new(),
                    });
                }
                Err(err) => {
                    all_ok = false;
                    items.push(PresetTargetDeployItem {
                        ok: false,
                        target_id: target.id,
                        target_display_name: target.display_name,
                        deploy: None,
                        undeploy: Vec::new(),
                        failed: vec![PresetTargetUndeployFailure {
                            skill_id: String::new(),
                            message: err.message,
                        }],
                    });
                }
            }
        } else {
            // Never short-circuit mid-batch on a single skill/target undeploy
            // failure; preserve every completed receipt before returning
            // non-zero (`AGY-W9-W2-4`, `CODEX-W9-W2-3`). Hold one continuous
            // `RepoLock` + fresh post-lock cache per target batch in live mode
            // (and a shared read-only cache in dry-run) so disjoint rows are
            // not re-resolved `K * N` times (`CODEX-SMD1J-4`).
            let mut outcomes = Vec::new();
            let mut failures = Vec::new();
            if !skill_ids.is_empty() {
                if let Err(err) = target_deploy::with_target_undeploy_batch_scope(
                    dry_run,
                    "undeploy preset from target",
                    || {
                        for sid in skill_ids {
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
                                    all_ok = false;
                                    failures.push(PresetTargetUndeployFailure {
                                        skill_id: sid.clone(),
                                        message: err.message,
                                    });
                                }
                            }
                        }
                    },
                ) {
                    all_ok = false;
                    failures.push(PresetTargetUndeployFailure {
                        skill_id: String::new(),
                        message: err.message,
                    });
                }
            }
            let target_ok = failures.is_empty();
            items.push(PresetTargetDeployItem {
                ok: target_ok,
                target_id: target.id,
                target_display_name: target.display_name,
                deploy: None,
                undeploy: outcomes,
                failed: failures,
            });
        }
    }

    Ok(PresetTargetDeployReport {
        ok: all_ok,
        action: if deploy { "deploy" } else { "undeploy" }.to_string(),
        dry_run,
        preset_id: preset.id.clone(),
        preset_name: preset.name.clone(),
        effective_skill_count: skill_ids.len(),
        targets: items,
        fallback_agents: fallback_agents.map(|(v, _)| v),
    })
}

pub(crate) fn run_preset_deploy_to_resolved_targets(
    store: &SkillStore,
    preset: &ScenarioRecord,
    skill_ids: &[String],
    targets: Vec<DeploymentTargetRecord>,
    deploy: bool,
    dry_run: bool,
    fallback_agents: Option<(serde_json::Value, bool)>,
    json: bool,
) -> Result<()> {
    let report = execute_preset_deploy_to_resolved_targets(
        store,
        preset,
        skill_ids,
        targets,
        deploy,
        dry_run,
        fallback_agents,
    )?;
    let ok = report.ok;
    let action = report.action.clone();
    emit_json(&report, json)?;
    if !dry_run && !ok {
        bail!("preset {action} failed for one or more targets");
    }
    Ok(())
}

pub(crate) fn run_preset_deploy_to_targets(
    store: &SkillStore,
    preset_ref: &str,
    target_refs: &[String],
    deploy: bool,
    dry_run: bool,
    json: bool,
) -> Result<()> {
    hermes_profiles::with_wsl_probe_pass(|| {
        let preset = resolve_preset_ref(store, preset_ref)?;
        let skill_ids =
            preset_composition::resolve_preset_effective_skills(store, &preset.id)
                .map_err(map_err)?;
        let targets = resolve_target_refs(store, target_refs, deploy)?;
        run_preset_deploy_to_resolved_targets(
            store, &preset, &skill_ids, targets, deploy, dry_run, None, json,
        )
    })
}

pub(crate) fn collect_preset_target_statuses(
    store: &SkillStore,
    preset_id: &str,
    effective_skill_ids: &[String],
    requested_targets: &[String],
) -> Result<Vec<PresetTargetStatusItem>> {
    hermes_profiles::with_wsl_probe_pass(|| {
        collect_preset_target_statuses_in_pass(
            store,
            preset_id,
            effective_skill_ids,
            requested_targets,
        )
    })
}

fn collect_preset_target_statuses_in_pass(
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
