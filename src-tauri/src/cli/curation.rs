//! Stage 2 Track 4 CLI curation surfaces (`sm-9ts.2`):
//! - `packs` command group (`list`, `show`, `deploy`, `remove-dormant`)
//! - `notes` command group (`list`, `get`, `set`, `clear`, `prune-packs`)
//! - Shared enrichment, filter, and sort helpers for `skills list`, `skills status`,
//!   and library-wide `skills watch list`.

use std::collections::{HashMap, HashSet};

use anyhow::{anyhow, bail, Result};
use app_lib::commands::curation as curation_cmd;
use app_lib::core::curation_notes::{
    self, CurationNoteRecord, CurationNoteScope, MAX_CURATION_NOTE_CHARS,
};
use app_lib::core::packs::{self, PackSummaryDto};
use app_lib::core::skill_store::{SkillRecord, SkillStore};
use app_lib::core::tag_facets::{self, TagFacet};
use app_lib::core::target_registry::SkillDeploymentProjection;
use app_lib::core::usage_signals::{self, HermesUsageSummary};
use app_lib::core::{pinning, watched_upstreams};
use clap::{Args, Subcommand, ValueEnum};
use serde::Serialize;

use super::*;

// ── Shared CLI curation DTOs & filters ────────────────────────────────────

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SkillListSortArg {
    Name,
    Updated,
    Grade,
    #[value(name = "hermes-used")]
    HermesUsed,
    Dormant,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ListedEvaluationSummary {
    pub grade: Option<String>,
    pub score_value: Option<f64>,
    pub score_max: Option<f64>,
    pub verdict: Option<String>,
    pub stale: bool,
    pub evaluated_at: i64,
    pub agent: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ListedWatchSummary {
    pub count: usize,
    pub moved_count: usize,
    pub moved: bool,
    pub upstream_url: Option<String>,
    pub tracked_commit: Option<String>,
    pub latest_remote_commit: Option<String>,
    pub last_checked_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct LibraryWatchedSkillReport {
    pub skill_id: String,
    pub skill_name: String,
    pub pack_key: String,
    pub moved_count: usize,
    pub watches: Vec<watched_upstreams::WatchedUpstream>,
}

/// Load latest evaluation summaries enriched with `verdict` and `agent` in one
/// pass over evaluated skills only.
pub(crate) fn load_listed_evaluations(
    store: &SkillStore,
) -> Result<HashMap<String, ListedEvaluationSummary>> {
    let summaries = store.latest_evaluation_summaries()?;
    let mut map = HashMap::with_capacity(summaries.len());
    for summary in summaries {
        let record = store.get_evaluation(&summary.evaluation_id).ok().flatten();
        let verdict = record
            .as_ref()
            .and_then(|r| r.result.as_ref())
            .map(|res| res.verdict.clone());
        let agent = record.map(|r| r.agent);
        map.insert(
            summary.skill_id,
            ListedEvaluationSummary {
                grade: summary.grade,
                score_value: summary.score_value,
                score_max: summary.score_max,
                verdict,
                stale: summary.stale,
                evaluated_at: summary.finished_at,
                agent,
            },
        );
    }
    Ok(map)
}

/// Build a compact watch summary for one skill without hitting the network.
pub(crate) fn build_watch_summary(skill_id: &str) -> Option<ListedWatchSummary> {
    let watches = watched_upstreams::list(skill_id).ok()?;
    if watches.is_empty() {
        return None;
    }
    let moved_count = watches.iter().filter(|w| w.moved).count();
    let featured = watches
        .iter()
        .find(|w| w.moved)
        .or_else(|| watches.first());
    Some(ListedWatchSummary {
        count: watches.len(),
        moved_count,
        moved: moved_count > 0,
        upstream_url: featured.map(|w| w.git_url.clone()),
        tracked_commit: featured.and_then(|w| w.last_seen_revision.clone()),
        latest_remote_commit: featured.and_then(|w| w.remote_revision.clone()),
        last_checked_at: featured.and_then(|w| w.checked_at),
    })
}

/// Collect library-wide watched skills (`skills watch list --all [--moved] [--check]`).
pub(crate) fn collect_library_watched_skills(
    store: &SkillStore,
    moved_only: bool,
    check: bool,
    proxy_url: Option<&str>,
) -> Result<Vec<LibraryWatchedSkillReport>> {
    let mut skills = store.get_all_skills()?;
    skills.sort_by(|a, b| {
        a.name
            .to_ascii_lowercase()
            .cmp(&b.name.to_ascii_lowercase())
            .then_with(|| a.id.cmp(&b.id))
    });
    let mut rows: Vec<LibraryWatchedSkillReport> = Vec::new();
    for skill in skills {
        let stored = watched_upstreams::list(&skill.id).map_err(map_app_err)?;
        if stored.is_empty() {
            continue;
        }
        let mut list = if check {
            watched_upstreams::check(&skill.id, proxy_url).map_err(map_app_err)?
        } else {
            stored
        };
        if moved_only {
            list.retain(|w| w.moved);
        }
        if list.is_empty() {
            continue;
        }
        let moved_count = list.iter().filter(|w| w.moved).count();
        let pack_key = packs::derive_skill_pack(&skill).pack_key;
        rows.push(LibraryWatchedSkillReport {
            skill_id: skill.id,
            skill_name: skill.name,
            pack_key,
            moved_count,
            watches: list,
        });
    }
    Ok(rows)
}

/// Load skill curation notes as a `skill_id -> note` map (best-effort warning on
/// invalid individual files so listing never crashes on an unrelated hand-edited note).
pub(crate) fn load_skill_curation_notes_map() -> HashMap<String, String> {
    match curation_notes::list_curation_notes_with_diagnostics(Some(CurationNoteScope::Skill)) {
        Ok((records, diagnostics)) => {
            for diag in diagnostics {
                eprintln!("warning: {diag}");
            }
            records
                .into_iter()
                .map(|rec| (rec.target_key, rec.note))
                .collect()
        }
        Err(err) => {
            eprintln!("warning: failed to read skill curation notes: {err:#}");
            HashMap::new()
        }
    }
}

pub(crate) fn validate_grade_filter(spec: &str) -> Result<String> {
    let norm = spec.trim().to_ascii_lowercase();
    match norm.as_str() {
        "a" | "b" | "c" | "d" | "f" | "ungraded" | "stale" => Ok(norm),
        other => bail!(
            "invalid --grade filter {other:?} (expected A, B, C, D, F, ungraded, or stale)"
        ),
    }
}

pub(crate) fn matches_grade_filter(
    eval: Option<&ListedEvaluationSummary>,
    normalized_filter: &str,
) -> bool {
    match normalized_filter {
        "ungraded" => eval.is_none(),
        "stale" => eval.is_some_and(|e| e.stale),
        letter => eval
            .and_then(|e| e.grade.as_deref())
            .map(|g| g.trim().to_ascii_lowercase())
            .is_some_and(|g| g.starts_with(letter)),
    }
}

pub(crate) fn validate_facet_filter(spec: &str) -> Result<FacetFilter> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        bail!("--facet filter cannot be empty");
    }
    if trimmed.contains(':') {
        let parsed = tag_facets::parse_tag(trimmed).ok_or_else(|| {
            anyhow!("invalid --facet filter {trimmed:?} (expected <facet>:<value>)")
        })?;
        return Ok(FacetFilter::Exact {
            facet: parsed.facet,
            custom_facet: parsed.custom_facet,
            value_lower: parsed.value.to_ascii_lowercase(),
        });
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "domain" => Ok(FacetFilter::Facet(TagFacet::Domain)),
        "workflow" => Ok(FacetFilter::Facet(TagFacet::Workflow)),
        "origin" => Ok(FacetFilter::Facet(TagFacet::Origin)),
        "custom" => Ok(FacetFilter::Facet(TagFacet::Custom)),
        "unfaceted" => Ok(FacetFilter::Unfaceted),
        other => bail!(
            "unknown --facet filter {other:?} (expected domain, workflow, origin, custom, unfaceted, or facet:value)"
        ),
    }
}

#[derive(Debug, Clone)]
pub(crate) enum FacetFilter {
    Facet(TagFacet),
    Unfaceted,
    Exact {
        facet: TagFacet,
        custom_facet: Option<String>,
        value_lower: String,
    },
}

impl FacetFilter {
    pub(crate) fn matches(&self, tags: &[String]) -> bool {
        tags.iter().any(|raw| {
            let Some(parsed) = tag_facets::parse_tag(raw) else {
                return false;
            };
            match self {
                Self::Facet(want) => parsed.facet == *want,
                Self::Unfaceted => !parsed.is_prefixed,
                Self::Exact {
                    facet,
                    custom_facet,
                    value_lower,
                } => {
                    parsed.facet == *facet
                        && parsed.custom_facet == *custom_facet
                        && parsed.value.to_ascii_lowercase() == *value_lower
                }
            }
        })
    }
}

pub(crate) fn grade_sort_rank(grade: Option<&str>) -> (u8, u8) {
    let Some(raw) = grade.map(str::trim).filter(|g| !g.is_empty()) else {
        return (99, 99);
    };
    let upper = raw.to_ascii_uppercase();
    let letter_rank = match upper.as_bytes().first().copied() {
        Some(b'A') => 0,
        Some(b'B') => 1,
        Some(b'C') => 2,
        Some(b'D') => 3,
        Some(b'F') => 4,
        _ => 50,
    };
    let mod_rank = if upper.ends_with('+') {
        0
    } else if upper.ends_with('-') {
        2
    } else {
        1
    };
    (letter_rank, mod_rank)
}

/// Resolve a user-supplied `--pack` filter against live skills: exact
/// `pack_key` match wins, else unique case-insensitive `pack_key` or `pack_label`
/// match. Returns the canonical `pack_key` (or trimmed input if no live skill
/// matched, so callers filtering a list simply return 0 matches).
pub(crate) fn resolve_pack_filter_key(skills: &[SkillRecord], raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("--pack filter cannot be empty");
    }
    let mut keys: Vec<(String, String)> = Vec::new();
    let mut seen = HashSet::new();
    for skill in skills {
        let id = packs::derive_skill_pack(skill);
        if seen.insert(id.pack_key.clone()) {
            keys.push((id.pack_key, id.pack_label));
        }
    }
    if keys.iter().any(|(k, _)| k == trimmed) {
        return Ok(trimmed.to_string());
    }
    let lower = trimmed.to_ascii_lowercase();
    let ci_key: Vec<&String> = keys
        .iter()
        .filter(|(k, _)| k.to_ascii_lowercase() == lower)
        .map(|(k, _)| k)
        .collect();
    if ci_key.len() == 1 {
        return Ok(ci_key[0].clone());
    }
    let ci_label: Vec<&String> = keys
        .iter()
        .filter(|(_, lbl)| lbl.to_ascii_lowercase() == lower)
        .map(|(k, _)| k)
        .collect();
    if ci_label.len() == 1 {
        return Ok(ci_label[0].clone());
    }
    if ci_label.len() > 1 {
        bail!(
            "pack reference {trimmed:?} is ambiguous ({}); pass the full canonical pack_key",
            ci_label.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")
        );
    }
    Ok(trimmed.to_string())
}

// ── `packs` top-level CLI command group (`B-9`) ───────────────────────────

#[derive(Args, Debug)]
pub(crate) struct PacksArgs {
    #[command(subcommand)]
    pub command: PacksCommand,
}

#[derive(Subcommand, Debug)]
pub(crate) enum PacksCommand {
    /// List canonical source packs with deployment, preset, dormancy, eval, watch, and Hermes usage counts.
    List {
        /// Show only packs with at least one truly dormant skill.
        #[arg(long)]
        dormant_only: bool,
    },
    /// Show one pack's summary, curation note, and member skills.
    Show {
        /// Canonical `pack_key` (e.g. `repo:github.com/owner/repo`) or unique pack label.
        pack_key: String,
    },
    /// Deploy all skills in a pack to one or more unified deployment targets.
    Deploy {
        /// Canonical `pack_key` or unique pack label.
        pack_key: String,
        /// Target ref(s): `global:*`, `shared`, `instance:*`, `project:*`, `<agent>:<instance>`, or unique display name.
        #[arg(long = "target", value_name = "TARGET", required = true)]
        targets: Vec<String>,
        /// Deployment mode (`auto`, `symlink`, `junction`, or `copy`).
        #[arg(long, value_name = "MODE")]
        mode: Option<String>,
        /// Optional POSIX category subdirectory inside recursive targets.
        #[arg(long, value_name = "REL_DIR")]
        category: Option<String>,
        /// Overwrite existing managed copy deployments even when they have unpushed target edits.
        #[arg(long)]
        force_overwrite_diverged: bool,
        /// Preview per-skill target deploy plan without writing to disk or SQLite.
        #[arg(long)]
        dry_run: bool,
    },
    /// Remove ONLY truly dormant, unpinned skills in a pack (preserving `fork-pack-note`).
    RemoveDormant {
        /// Canonical `pack_key` or unique pack label.
        pack_key: String,
        /// Preview which skills would be removed vs skipped without modifying disk or SQLite.
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Debug, Serialize)]
pub(crate) struct PackListRow {
    #[serde(flatten)]
    pub summary: PackSummaryDto,
    pub hermes_use_count: u64,
}

#[derive(Debug, Serialize)]
pub(crate) struct PackMemberDto {
    pub id: String,
    pub name: String,
    pub deployment_count: usize,
    pub in_any_preset: bool,
    pub dormant: bool,
    pub pinned: bool,
    pub update_status: String,
    pub grade: Option<String>,
    pub hermes_usage: Option<HermesUsageSummary>,
    pub curation_note: Option<String>,
}

#[derive(Debug, Serialize)]
pub(crate) struct PackShowReport {
    #[serde(flatten)]
    pub summary: PackSummaryDto,
    pub hermes_use_count: u64,
    pub skills: Vec<PackMemberDto>,
}

fn normalize_pack_deploy_mode(raw: Option<String>) -> Result<Option<String>> {
    let Some(mode) = raw else {
        return Ok(None);
    };
    match mode.trim().to_ascii_lowercase().as_str() {
        "" | "auto" => Ok(None),
        "copy" => Ok(Some("copy".to_string())),
        "symlink" => Ok(Some("symlink".to_string())),
        "junction" => {
            #[cfg(windows)]
            {
                Ok(Some("symlink".to_string()))
            }
            #[cfg(not(windows))]
            {
                bail!("deploy mode 'junction' is only supported on Windows; use 'symlink', 'copy', or 'auto'")
            }
        }
        other => bail!(
            "invalid --mode {other:?} (expected auto, symlink, junction, or copy)"
        ),
    }
}

fn resolve_pack_from_summaries(
    summaries: &[PackSummaryDto],
    pack_notes: &HashMap<String, String>,
    requested: &str,
) -> Result<(String, Option<PackSummaryDto>)> {
    let trimmed = requested.trim();
    if trimmed.is_empty() {
        bail!("pack key cannot be empty");
    }

    if let Some(found) = summaries.iter().find(|s| s.pack_key == trimmed) {
        return Ok((found.pack_key.clone(), Some(found.clone())));
    }
    if pack_notes.contains_key(trimmed) {
        return Ok((trimmed.to_string(), None));
    }

    let lower = trimmed.to_ascii_lowercase();
    let ci_key: Vec<&PackSummaryDto> = summaries
        .iter()
        .filter(|s| s.pack_key.to_ascii_lowercase() == lower)
        .collect();
    if ci_key.len() == 1 {
        return Ok((ci_key[0].pack_key.clone(), Some(ci_key[0].clone())));
    }
    let ci_label: Vec<&PackSummaryDto> = summaries
        .iter()
        .filter(|s| s.pack_label.to_ascii_lowercase() == lower)
        .collect();
    if ci_label.len() == 1 {
        return Ok((ci_label[0].pack_key.clone(), Some(ci_label[0].clone())));
    }
    if ci_label.len() > 1 {
        bail!(
            "pack reference {trimmed:?} is ambiguous ({}); pass the full canonical pack_key",
            ci_label
                .iter()
                .map(|s| s.pack_key.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }

    let ci_note_keys: Vec<&String> = pack_notes
        .keys()
        .filter(|k| k.to_ascii_lowercase() == lower)
        .collect();
    if ci_note_keys.len() == 1 {
        return Ok((ci_note_keys[0].clone(), None));
    }

    Err(map_app_err(AppError::not_found(format!(
        "Pack not found: {trimmed}"
    ))))
}

pub(crate) fn run_packs(args: PacksArgs, store: &SkillStore, json: bool) -> Result<()> {
    match args.command {
        PacksCommand::List { dormant_only } => {
            let skills = store.get_all_skills()?;
            let usage_map = usage_signals::collect_hermes_usage_for_skills(store, &skills);
            let mut summaries = packs::summarize_packs(store)?;
            if dormant_only {
                summaries.retain(|p| p.dormant_count > 0);
            }
            let rows: Vec<PackListRow> = summaries
                .into_iter()
                .map(|summary| {
                    let hermes_use_count: u64 = summary
                        .skill_ids
                        .iter()
                        .filter_map(|id| usage_map.get(id))
                        .map(|u| u.use_count)
                        .sum();
                    PackListRow {
                        summary,
                        hermes_use_count,
                    }
                })
                .collect();
            print_json(&rows, json);
            Ok(())
        }
        PacksCommand::Show { pack_key } => {
            let skills = store.get_all_skills()?;
            let summaries = packs::summarize_packs(store)?;
            let pack_notes = curation_notes::curation_notes_map_strict(CurationNoteScope::Pack)?;
            let (resolved_key, summary_opt) =
                resolve_pack_from_summaries(&summaries, &pack_notes, &pack_key)?;

            let Some(summary) = summary_opt else {
                // Zero-skill pack that still carries a preserved `fork-pack-note`.
                let note = pack_notes.get(&resolved_key).cloned();
                let empty_summary = PackSummaryDto {
                    pack_key: resolved_key.clone(),
                    pack_label: resolved_key,
                    pack_kind: packs::PackKind::Unknown,
                    total_count: 0,
                    deployed_count: 0,
                    undeployed_count: 0,
                    in_preset_count: 0,
                    dormant_count: 0,
                    error_count: 0,
                    evaluated_count: 0,
                    watched_moved_count: 0,
                    hermes_used_count: 0,
                    curation_note: note,
                    skill_ids: Vec::new(),
                };
                print_json(
                    &PackShowReport {
                        summary: empty_summary,
                        hermes_use_count: 0,
                        skills: Vec::new(),
                    },
                    json,
                );
                return Ok(());
            };

            let projections = store.list_all_skill_deployment_projections()?;
            let mut deployments_by_skill: HashMap<String, Vec<SkillDeploymentProjection>> =
                HashMap::new();
            for proj in projections {
                deployments_by_skill
                    .entry(proj.skill_id.clone())
                    .or_default()
                    .push(proj);
            }
            let in_any_preset = packs::compute_skills_in_any_preset(store)?;
            let eval_map = load_listed_evaluations(store)?;
            let usage_map = usage_signals::collect_hermes_usage_for_skills(store, &skills);
            let skill_notes = load_skill_curation_notes_map();
            let member_set: HashSet<&str> = summary.skill_ids.iter().map(String::as_str).collect();

            let mut members: Vec<PackMemberDto> = skills
                .into_iter()
                .filter(|s| member_set.contains(s.id.as_str()))
                .map(|skill| {
                    let deps = deployments_by_skill
                        .get(&skill.id)
                        .map(Vec::as_slice)
                        .unwrap_or(&[]);
                    let deployment_count = deps
                        .iter()
                        .filter(|d| packs::is_deployment_active(d))
                        .count();
                    let in_preset = in_any_preset.contains(&skill.id);
                    let dormant = packs::is_skill_truly_dormant(deployment_count > 0, in_preset);
                    let pinned = pinning::holds_for(&skill.id, &skill.source_type);
                    PackMemberDto {
                        grade: eval_map.get(&skill.id).and_then(|e| e.grade.clone()),
                        hermes_usage: usage_map.get(&skill.id).cloned(),
                        curation_note: skill_notes.get(&skill.id).cloned(),
                        id: skill.id,
                        name: skill.name,
                        deployment_count,
                        in_any_preset: in_preset,
                        dormant,
                        pinned,
                        update_status: skill.update_status,
                    }
                })
                .collect();
            members.sort_by(|a, b| {
                a.name
                    .to_ascii_lowercase()
                    .cmp(&b.name.to_ascii_lowercase())
                    .then_with(|| a.id.cmp(&b.id))
            });
            let hermes_use_count: u64 = members
                .iter()
                .filter_map(|m| m.hermes_usage.as_ref())
                .map(|u| u.use_count)
                .sum();

            print_json(
                &PackShowReport {
                    summary,
                    hermes_use_count,
                    skills: members,
                },
                json,
            );
            Ok(())
        }
        PacksCommand::Deploy {
            pack_key,
            targets,
            mode,
            category,
            force_overwrite_diverged,
            dry_run,
        } => {
            let mode_override = normalize_pack_deploy_mode(mode)?;
            let summaries = packs::summarize_packs(store)?;
            let pack_notes = curation_notes::curation_notes_map_strict(CurationNoteScope::Pack)?;
            let (resolved_key, summary_opt) =
                resolve_pack_from_summaries(&summaries, &pack_notes, &pack_key)?;
            let Some(summary) = summary_opt.filter(|s| !s.skill_ids.is_empty()) else {
                return Err(map_app_err(AppError::not_found(format!(
                    "Pack has no live skills to deploy: {resolved_key}"
                ))));
            };

            let report = run_skill_target_deployment(
                store,
                &summary.skill_ids,
                &[],
                &targets,
                TargetDeployOptions {
                    category_rel_dir: category,
                    mode_override,
                    dry_run,
                    force_overwrite_diverged,
                },
            )?;
            print_skill_target_deploy_report(&report, json);
            if report.failed_count > 0 {
                bail!(
                    "pack deploy failed for {} item(s) in {resolved_key}; see report above for details",
                    report.failed_count
                );
            }
            Ok(())
        }
        PacksCommand::RemoveDormant { pack_key, dry_run } => {
            let report = run_pack_remove_dormant(store, &pack_key, dry_run)?;
            print_json(&report, json);
            if !report.errors.is_empty() {
                bail!(
                    "packs remove-dormant failed for {} skill(s) in {}",
                    report.errors.len(),
                    report.pack_key
                );
            }
            Ok(())
        }
    }
}

fn run_pack_remove_dormant(
    store: &SkillStore,
    pack_key: &str,
    dry_run: bool,
) -> Result<curation_cmd::PackRemoveDormantReport> {
    let summaries = packs::summarize_packs(store)?;
    let pack_notes = curation_notes::curation_notes_map_strict(CurationNoteScope::Pack)?;
    let (resolved_key, summary_opt) =
        resolve_pack_from_summaries(&summaries, &pack_notes, pack_key)?;
    if summary_opt.as_ref().is_none_or(|s| s.skill_ids.is_empty()) {
        return Err(map_app_err(AppError::not_found(format!(
            "Pack has no live skills: {resolved_key}"
        ))));
    }
    let pack_note_preserved = pack_notes.contains_key(&resolved_key);
    curation_cmd::remove_dormant_skills_in_pack_internal(
        store,
        &resolved_key,
        pack_note_preserved,
        dry_run,
    )
    .map_err(map_app_err)
}

// ── `notes` top-level CLI command group (`B-14`) ──────────────────────────

#[derive(Args, Debug)]
pub(crate) struct NotesArgs {
    #[command(subcommand)]
    pub command: NotesCommand,
}

#[derive(Subcommand, Debug)]
pub(crate) enum NotesCommand {
    /// List portable curation notes across all scopes or one scope (`skill`, `pack`, `preset`).
    List {
        /// Optional scope filter (`skill`, `pack`, or `preset`).
        #[arg(long)]
        scope: Option<String>,
    },
    /// Read one curation note by scope and reference (skill ref, preset ref, or pack key).
    Get {
        /// Scope: `skill`, `pack`, or `preset`.
        scope: String,
        /// Skill ref (id/name/slug), preset ref (id/name), or canonical `pack_key`.
        reference: String,
    },
    /// Write or update one portable curation note (`1..=4000` chars).
    Set {
        /// Scope: `skill`, `pack`, or `preset`.
        scope: String,
        /// Skill ref (id/name/slug), preset ref (id/name), or canonical `pack_key`.
        reference: String,
        /// Note body text (`1..=4000` chars).
        text: String,
        /// Validate target, ownership, and note length without writing to disk.
        #[arg(long)]
        dry_run: bool,
    },
    /// Remove one portable curation note.
    Clear {
        /// Scope: `skill`, `pack`, or `preset`.
        scope: String,
        /// Skill ref (id/name/slug), preset ref (id/name), or canonical `pack_key`.
        reference: String,
        /// Check whether a note exists and passes ownership verification without deleting it.
        #[arg(long)]
        dry_run: bool,
    },
    /// Preview or prune unused pack curation notes whose pack has zero live skills.
    PrunePacks {
        /// Preview which unused pack notes would be removed without deleting files.
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Debug, Serialize)]
struct NoteGetReport {
    scope: CurationNoteScope,
    target_key: String,
    found: bool,
    record: Option<CurationNoteRecord>,
}

#[derive(Debug, Serialize)]
struct NoteSetReport {
    ok: bool,
    dry_run: bool,
    scope: CurationNoteScope,
    target_key: String,
    existed: bool,
    note: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    record: Option<CurationNoteRecord>,
}

#[derive(Debug, Serialize)]
struct NoteClearReport {
    ok: bool,
    dry_run: bool,
    scope: CurationNoteScope,
    target_key: String,
    existed: bool,
    removed: bool,
}

fn resolve_note_target_key(
    store: &SkillStore,
    scope: CurationNoteScope,
    reference: &str,
    allow_unlisted_pack: bool,
) -> Result<String> {
    let trimmed = reference.trim();
    if trimmed.is_empty() {
        bail!("note target reference cannot be empty");
    }
    match scope {
        CurationNoteScope::Skill => Ok(resolve_skill(store, trimmed)?.id),
        CurationNoteScope::Preset => Ok(resolve_scenario(store, trimmed)?.id),
        CurationNoteScope::Pack => {
            let skills = store.get_all_skills()?;
            let resolved = resolve_pack_filter_key(&skills, trimmed)?;
            if !allow_unlisted_pack {
                return Ok(resolved);
            }
            Ok(resolved)
        }
    }
}

pub(crate) fn run_notes(args: NotesArgs, store: &SkillStore, json: bool) -> Result<()> {
    match args.command {
        NotesCommand::List { scope } => {
            let notes = curation_cmd::get_curation_notes_internal(scope.as_deref())
                .map_err(map_app_err)?;
            print_json(&notes, json);
            Ok(())
        }
        NotesCommand::Get { scope, reference } => {
            let parsed_scope = CurationNoteScope::parse(&scope)?;
            let target_key = resolve_note_target_key(store, parsed_scope, &reference, false)?;
            let record = curation_notes::get_curation_note(parsed_scope, &target_key)?;
            print_json(
                &NoteGetReport {
                    scope: parsed_scope,
                    target_key,
                    found: record.is_some(),
                    record,
                },
                json,
            );
            Ok(())
        }
        NotesCommand::Set {
            scope,
            reference,
            text,
            dry_run,
        } => {
            let parsed_scope = CurationNoteScope::parse(&scope)?;
            let target_key = resolve_note_target_key(store, parsed_scope, &reference, true)?;
            let trimmed = text.trim();
            if trimmed.is_empty() {
                bail!("curation note text cannot be empty; use `notes clear` to remove it");
            }
            let char_count = trimmed.chars().count();
            if char_count > MAX_CURATION_NOTE_CHARS {
                bail!(
                    "curation note is too long ({char_count} characters; maximum is {MAX_CURATION_NOTE_CHARS})"
                );
            }
            // Validate root preflight and existing file ownership before dry-run return!
            let existing = curation_notes::get_curation_note(parsed_scope, &target_key)?;
            if dry_run {
                print_json(
                    &NoteSetReport {
                        ok: true,
                        dry_run: true,
                        scope: parsed_scope,
                        target_key,
                        existed: existing.is_some(),
                        note: trimmed.to_string(),
                        record: None,
                    },
                    json,
                );
                return Ok(());
            }
            let record = curation_cmd::set_curation_note_internal(
                store,
                parsed_scope.as_str(),
                &target_key,
                trimmed,
            )
            .map_err(map_app_err)?;
            print_json(
                &NoteSetReport {
                    ok: true,
                    dry_run: false,
                    scope: parsed_scope,
                    target_key,
                    existed: existing.is_some(),
                    note: record.note.clone(),
                    record: Some(record),
                },
                json,
            );
            Ok(())
        }
        NotesCommand::Clear {
            scope,
            reference,
            dry_run,
        } => {
            let parsed_scope = CurationNoteScope::parse(&scope)?;
            let target_key = resolve_note_target_key(store, parsed_scope, &reference, false)?;
            let existing = curation_notes::get_curation_note(parsed_scope, &target_key)?;
            if dry_run {
                print_json(
                    &NoteClearReport {
                        ok: true,
                        dry_run: true,
                        scope: parsed_scope,
                        target_key,
                        existed: existing.is_some(),
                        removed: false,
                    },
                    json,
                );
                return Ok(());
            }
            let removed =
                curation_cmd::clear_curation_note_internal(parsed_scope.as_str(), &target_key)
                    .map_err(map_app_err)?;
            print_json(
                &NoteClearReport {
                    ok: true,
                    dry_run: false,
                    scope: parsed_scope,
                    target_key,
                    existed: existing.is_some(),
                    removed,
                },
                json,
            );
            Ok(())
        }
        NotesCommand::PrunePacks { dry_run } => {
            let result = curation_cmd::prune_unused_pack_curation_notes_internal(store, dry_run)
                .map_err(map_app_err)?;
            print_json(&result, json);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use app_lib::core::evaluation::{
        EvaluationRecord, EvaluationResult, EvaluationStatus, EvaluationSubject, Score,
    };
    use app_lib::core::skill_store::ScenarioRecord;
    use app_lib::core::target_registry::{DeploymentRecord, DeploymentTargetRecord, TargetKind};
    use std::fs;
    use tempfile::TempDir;

    struct CurationCliFixture {
        _guard: crate::CliRuntimeOverrideGuard,
        tmp: TempDir,
        _home: PathBuf,
        skills_dir: PathBuf,
        store: SkillStore,
    }

    fn setup_cli_fixture() -> CurationCliFixture {
        let guard = crate::CliRuntimeOverrideGuard::acquire();
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("base");
        let home = tmp.path().join("home");
        let skills_dir = base.join("skills");
        fs::create_dir_all(&skills_dir).unwrap();
        fs::create_dir_all(&home).unwrap();
        central_repo::set_runtime_base_dir_override(Some(base.clone()));
        central_repo::set_runtime_skills_dir_override(Some(skills_dir.clone()));
        central_repo::set_runtime_home_dir_override(Some(home.clone()));
        let store = SkillStore::new(&base.join("skills.db")).unwrap();
        CurationCliFixture {
            _guard: guard,
            tmp,
            _home: home,
            skills_dir,
            store,
        }
    }

    fn seed_cli_skill(
        fx: &CurationCliFixture,
        id: &str,
        name: &str,
        repo_url: &str,
        tags: &[&str],
        updated_at: i64,
    ) -> SkillRecord {
        let dir = fx.skills_dir.join(id);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("SKILL.md"), format!("---\nname: {name}\n---\n# {name}\n")).unwrap();
        let hash = app_lib::core::content_hash::hash_directory(&dir).unwrap();
        let rec = SkillRecord {
            id: id.to_string(),
            name: name.to_string(),
            description: Some(format!("Desc for {name}")),
            source_type: "git".to_string(),
            source_ref: Some(repo_url.to_string()),
            source_ref_resolved: Some(repo_url.to_string()),
            source_subpath: None,
            source_branch: Some("main".to_string()),
            source_revision: Some("1111111111111111111111111111111111111111".to_string()),
            remote_revision: None,
            central_path: dir.to_string_lossy().to_string(),
            content_hash: Some(hash),
            enabled: true,
            created_at: 1000,
            updated_at,
            status: "ok".to_string(),
            update_status: "up_to_date".to_string(),
            last_checked_at: None,
            last_check_error: None,
        };
        fx.store.insert_skill(&rec).unwrap();
        let tag_vec: Vec<String> = tags.iter().map(|t| t.to_string()).collect();
        fx.store.set_tags_for_skill(id, &tag_vec).unwrap();
        rec
    }

    fn seed_target(fx: &CurationCliFixture, id: &str, agent: &str, dir: &Path) {
        fs::create_dir_all(dir).unwrap();
        fx.store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: id.to_string(),
                kind: TargetKind::AgentInstance,
                agent_key: agent.to_string(),
                instance_key: Some(id.to_string()),
                project_id: None,
                display_name: id.to_string(),
                skills_dir: dir.to_string_lossy().to_string(),
                disabled_dir: None,
                recursive_scan: false,
                sync_mode_override: Some("copy".to_string()),
                auto_link_identical: false,
                discovery_source: "test".to_string(),
                enabled: true,
                hidden: false,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();
    }

    #[test]
    fn w10_w2_read_only_and_dry_run_verbs_create_zero_artifacts_on_uninitialized_root() {
        let _guard = crate::CliRuntimeOverrideGuard::acquire();
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        central_repo::set_runtime_home_dir_override(Some(home));
        let fresh_root = tmp.path().join("uninitialized-skills-root");
        let external_base = central_repo::external_base_dir(&fresh_root);
        let root_str = fresh_root.to_string_lossy().to_string();

        // Verify read-only store classification covers every read-only & --dry-run verb.
        let read_only_invocations: &[&[&str]] = &[
            &["skills-manager-cli", "--json", "--skills-root", &root_str, "skills", "list"],
            &["skills-manager-cli", "--json", "--skills-root", &root_str, "skills", "list", "--dormant", "--sort", "hermes-used"],
            &["skills-manager-cli", "--json", "--skills-root", &root_str, "skills", "watch", "list", "--all", "--moved"],
            &["skills-manager-cli", "--json", "--skills-root", &root_str, "skills", "tag", "migrate-facets", "--dry-run"],
            &["skills-manager-cli", "--json", "--skills-root", &root_str, "packs", "list", "--dormant-only"],
            &["skills-manager-cli", "--json", "--skills-root", &root_str, "notes", "list"],
            &["skills-manager-cli", "--json", "--skills-root", &root_str, "notes", "get", "pack", "repo:github.com/acme/demo"],
            &["skills-manager-cli", "--json", "--skills-root", &root_str, "notes", "set", "pack", "repo:github.com/acme/demo", "preview note", "--dry-run"],
            &["skills-manager-cli", "--json", "--skills-root", &root_str, "notes", "clear", "pack", "repo:github.com/acme/demo", "--dry-run"],
            &["skills-manager-cli", "--json", "--skills-root", &root_str, "notes", "prune-packs", "--dry-run"],
        ];

        for argv in read_only_invocations {
            let cli = Cli::try_parse_from(*argv).unwrap_or_else(|e| panic!("parse failed for {argv:?}: {e}"));
            assert!(
                crate::uses_read_only_cli_store(&cli.command),
                "expected read-only store for {argv:?}"
            );
            crate::run(cli).unwrap_or_else(|e| panic!("run failed for {argv:?}: {e:#}"));
            assert!(
                !fresh_root.exists(),
                "read-only/dry-run command {argv:?} must not create skills root"
            );
            assert!(
                !external_base.exists(),
                "read-only/dry-run command {argv:?} must not create external base/DB/WAL dir"
            );
        }

        // Verify packs show / packs deploy --dry-run / packs remove-dormant --dry-run / skills status
        // also select read-only store, while mutating variants do NOT.
        for ro_argv in [
            vec!["skills-manager-cli", "skills", "status", "demo"],
            vec!["skills-manager-cli", "packs", "show", "repo:github.com/acme/demo"],
            vec!["skills-manager-cli", "packs", "deploy", "repo:github.com/acme/demo", "--target", "shared", "--dry-run"],
            vec!["skills-manager-cli", "packs", "remove-dormant", "repo:github.com/acme/demo", "--dry-run"],
        ] {
            let cli = Cli::try_parse_from(ro_argv.clone()).unwrap();
            assert!(crate::uses_read_only_cli_store(&cli.command), "{ro_argv:?}");
        }
        for rw_argv in [
            vec!["skills-manager-cli", "skills", "tag", "migrate-facets"],
            vec!["skills-manager-cli", "packs", "deploy", "repo:github.com/acme/demo", "--target", "shared"],
            vec!["skills-manager-cli", "packs", "remove-dormant", "repo:github.com/acme/demo"],
            vec!["skills-manager-cli", "notes", "set", "pack", "repo:github.com/acme/demo", "hi"],
            vec!["skills-manager-cli", "notes", "clear", "pack", "repo:github.com/acme/demo"],
            vec!["skills-manager-cli", "notes", "prune-packs"],
            vec!["skills-manager-cli", "skills", "watch", "list", "--all", "--check"],
        ] {
            let cli = Cli::try_parse_from(rw_argv.clone()).unwrap();
            assert!(!crate::uses_read_only_cli_store(&cli.command), "{rw_argv:?}");
        }
    }

    #[test]
    fn w10_w2_skills_list_filters_enrichment_sorts_and_compact_status() {
        let fx = setup_cli_fixture();
        let s_alpha = seed_cli_skill(
            &fx,
            "s-alpha",
            "Alpha",
            "https://github.com/acme/pack-a.git",
            &["domain:acumatica", "workflow:reviewed-adopted"],
            2000,
        );
        let s_beta = seed_cli_skill(
            &fx,
            "s-beta",
            "Beta",
            "https://github.com/acme/pack-b.git",
            &["flat-tag"],
            3000,
        );

        // Deploy `s-alpha` to a target so `s-alpha` is NOT dormant while `s-beta` IS dormant.
        let tgt_dir = fx.tmp.path().join("agent-a");
        seed_target(&fx, "instance:hermes:work", "hermes", &tgt_dir);
        fx.store
            .upsert_deployment(&DeploymentRecord {
                id: "dep-1".to_string(),
                skill_id: "s-alpha".to_string(),
                target_id: "instance:hermes:work".to_string(),
                relative_path: "s-alpha".to_string(),
                target_path: tgt_dir.join("s-alpha").to_string_lossy().to_string(),
                mode: "copy".to_string(),
                enabled: true,
                status: "ok".to_string(),
                synced_at: Some(1),
                last_error: None,
                source_hash: None,
                deployed_tree_oid: None,
            })
            .unwrap();

        // Seed Hermes `.usage.json` on the online Hermes target.
        fs::write(
            tgt_dir.join(".usage.json"),
            r#"{"s-alpha":{"use_count":15,"view_count":20,"last_used_at":"2026-12-01T00:00:00Z"}}"#,
        )
        .unwrap();

        // Seed evaluation on `s-alpha` (grade A, fresh) and `s-beta` (grade C, stale hash).
        fx.store
            .insert_evaluation(&EvaluationRecord {
                id: "eval-a".to_string(),
                skill_id: "s-alpha".to_string(),
                skill_content_hash: s_alpha.content_hash.clone(),
                evaluator: "skill-judge".to_string(),
                evaluator_content_hash: None,
                agent: "codex".to_string(),
                model: Some("gpt-5.4".to_string()),
                status: EvaluationStatus::Succeeded,
                started_at: 100,
                finished_at: 200,
                duration_ms: 100,
                cost_usd: None,
                result: Some(EvaluationResult {
                    schema_version: 1,
                    verdict: "Strong skill".to_string(),
                    grade: Some("A".to_string()),
                    score: Some(Score {
                        value: 95.0,
                        max: 100.0,
                    }),
                    dimensions: Vec::new(),
                    findings: Vec::new(),
                    report_markdown: "Great".to_string(),
                    extra: Default::default(),
                }),
                report_md: None,
                error: None,
                stale: false,
                source_revision: None,
                baseline_revision: None,
                subject: EvaluationSubject::Library,
                upstream_revision: None,
            })
            .unwrap();
        fx.store
            .insert_evaluation(&EvaluationRecord {
                id: "eval-b".to_string(),
                skill_id: "s-beta".to_string(),
                skill_content_hash: Some("stale-hash-mismatch".to_string()),
                evaluator: "skill-judge".to_string(),
                evaluator_content_hash: None,
                agent: "claude_code".to_string(),
                model: None,
                status: EvaluationStatus::Succeeded,
                started_at: 100,
                finished_at: 250,
                duration_ms: 150,
                cost_usd: None,
                result: Some(EvaluationResult {
                    schema_version: 1,
                    verdict: "Needs polish".to_string(),
                    grade: Some("C".to_string()),
                    score: Some(Score {
                        value: 70.0,
                        max: 100.0,
                    }),
                    dimensions: Vec::new(),
                    findings: Vec::new(),
                    report_markdown: "Ok".to_string(),
                    extra: Default::default(),
                }),
                report_md: None,
                error: None,
                stale: true,
                source_revision: None,
                baseline_revision: None,
                subject: EvaluationSubject::Library,
                upstream_revision: None,
            })
            .unwrap();

        // Seed skill curation note + watched upstream (moved) on `s-alpha`.
        curation_notes::set_curation_note(CurationNoteScope::Skill, "s-alpha", "Core skill")
            .unwrap();
        let watch_entry = watched_upstreams::WatchedUpstream {
            id: "w1".to_string(),
            git_url: "https://github.com/upstream/ref.git".to_string(),
            subpath: None,
            branch: Some("main".to_string()),
            last_seen_revision: Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string()),
            note: None,
            added_at: 1,
            remote_revision: Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string()),
            moved: true,
            checked_at: Some(500),
            check_error: None,
            components_trusted: true,
            extra: Default::default(),
        };
        app_lib::core::fork_files::write(
            app_lib::core::fork_files::ForkConcern::Watch,
            "s-alpha",
            &serde_json::json!({ "version": 1, "upstreams": [watch_entry] }),
        )
        .unwrap();

        let all_records = fx.store.get_all_skills().unwrap();
        let base_list = crate::list_with_local_changes(
            &fx.store,
            crate::list_skills(&fx.store).unwrap(),
            false,
            false,
        )
        .unwrap();

        // Filter: --dormant returns only s-beta.
        let dormant_only = crate::enrich_filter_and_sort_listed_skills(
            &fx.store,
            crate::list_with_local_changes(&fx.store, crate::list_skills(&fx.store).unwrap(), false, false).unwrap(),
            &all_records,
            true,
            None,
            None,
            false,
            false,
            None,
            None,
        )
        .unwrap();
        assert_eq!(dormant_only.len(), 1);
        assert_eq!(dormant_only[0].skill.id, s_beta.id);
        assert!(dormant_only[0].dormant);

        // Filter: --grade stale returns only s-beta; --grade A returns only s-alpha.
        let stale_only = crate::enrich_filter_and_sort_listed_skills(
            &fx.store,
            crate::list_with_local_changes(&fx.store, crate::list_skills(&fx.store).unwrap(), false, false).unwrap(),
            &all_records,
            false,
            None,
            Some("stale"),
            false,
            false,
            None,
            None,
        )
        .unwrap();
        assert_eq!(stale_only.len(), 1);
        assert_eq!(stale_only[0].skill.id, "s-beta");

        // Filter: --watched-moved & --facet domain:acumatica returns only s-alpha with full enrichment.
        let facet = validate_facet_filter("domain:acumatica").unwrap();
        let watched = crate::enrich_filter_and_sort_listed_skills(
            &fx.store,
            base_list,
            &all_records,
            false,
            Some("repo:github.com/acme/pack-a"),
            Some("a"),
            true,
            true,
            Some(&facet),
            Some(SkillListSortArg::HermesUsed),
        )
        .unwrap();
        assert_eq!(watched.len(), 1);
        assert_eq!(watched[0].skill.id, "s-alpha");
        assert_eq!(watched[0].curation_note.as_deref(), Some("Core skill"));
        assert_eq!(watched[0].hermes_usage.as_ref().unwrap().use_count, 15);
        assert!(watched[0].watch.as_ref().unwrap().moved);
        assert_eq!(
            watched[0].evaluation.as_ref().unwrap().verdict.as_deref(),
            Some("Strong skill")
        );

        // Invalid --grade / --facet fail cleanly.
        assert!(validate_grade_filter("Z").is_err());
        assert!(validate_facet_filter("bogus").is_err());
        assert!(validate_facet_filter("domain:").is_err());

        // Sort: --sort updated puts s-beta (3000) before s-alpha (2000);
        // --sort grade puts s-alpha (A) before s-beta (C).
        let by_updated = crate::enrich_filter_and_sort_listed_skills(
            &fx.store,
            crate::list_with_local_changes(&fx.store, crate::list_skills(&fx.store).unwrap(), false, false).unwrap(),
            &all_records,
            false,
            None,
            None,
            false,
            false,
            None,
            Some(SkillListSortArg::Updated),
        )
        .unwrap();
        assert_eq!(by_updated[0].skill.id, "s-beta");

        let by_grade = crate::enrich_filter_and_sort_listed_skills(
            &fx.store,
            crate::list_with_local_changes(&fx.store, crate::list_skills(&fx.store).unwrap(), false, false).unwrap(),
            &all_records,
            false,
            None,
            None,
            false,
            false,
            None,
            Some(SkillListSortArg::Grade),
        )
        .unwrap();
        assert_eq!(by_grade[0].skill.id, "s-alpha");

        // Compact `skills status` omits uninstalled/disabled agents; `--all-agents` restores all.
        let compact = crate::skill_status_with_options(&fx.store, "s-alpha", false).unwrap();
        let full = crate::skill_status_with_options(&fx.store, "s-alpha", true).unwrap();
        assert!(compact.agents_omitted_count > 0);
        assert_eq!(full.agents_omitted_count, 0);
        assert_eq!(compact.agents.len() + compact.agents_omitted_count, full.agents.len());
        assert_eq!(compact.pack_key, "repo:github.com/acme/pack-a");
        assert!(!compact.dormant);
        assert_eq!(compact.curation_note.as_deref(), Some("Core skill"));
        assert_eq!(compact.hermes_usage.as_ref().unwrap().use_count, 15);
        assert!(compact.watch.as_ref().unwrap().moved);
    }

    #[test]
    fn w10_w2_packs_deploy_remove_dormant_notes_and_migrate_facets_round_trip() {
        let fx = setup_cli_fixture();
        let pack_url = "https://github.com/lilmgenius/paperthin.git";
        let pack_key = "repo:github.com/lilmgenius/paperthin";

        seed_cli_skill(&fx, "s-deployed", "Deployed", pack_url, &["paperthin"], 100);
        seed_cli_skill(&fx, "s-preset", "InPreset", pack_url, &["paperthin", "acumatica"], 100);
        seed_cli_skill(&fx, "s-pinned", "Pinned", pack_url, &["paperthin"], 100);
        seed_cli_skill(&fx, "s-dormant", "Dormant", pack_url, &["paperthin"], 100);

        // Deploy `s-deployed` to a target.
        let tgt_dir = fx.tmp.path().join("deploy-target");
        seed_target(&fx, "instance:codex:work", "codex", &tgt_dir);
        fx.store
            .upsert_deployment(&DeploymentRecord {
                id: "dep-live".to_string(),
                skill_id: "s-deployed".to_string(),
                target_id: "instance:codex:work".to_string(),
                relative_path: "s-deployed".to_string(),
                target_path: tgt_dir.join("s-deployed").to_string_lossy().to_string(),
                mode: "copy".to_string(),
                enabled: true,
                status: "ok".to_string(),
                synced_at: Some(1),
                last_error: None,
                source_hash: None,
                deployed_tree_oid: None,
            })
            .unwrap();

        // Add `s-preset` to a preset.
        fx.store
            .insert_scenario(&ScenarioRecord {
                id: "preset-core".to_string(),
                name: "Core".to_string(),
                description: None,
                icon: None,
                sort_order: 0,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();
        fx.store
            .add_skill_to_scenario("preset-core", "s-preset")
            .unwrap();

        // Pin `s-pinned`.
        pinning::pin(&fx.store, "s-pinned", Some("keep frozen")).unwrap();

        // Attach pack note AND dormant skill note.
        curation_notes::set_curation_note(CurationNoteScope::Pack, pack_key, "Keep only active")
            .unwrap();
        curation_notes::set_curation_note(CurationNoteScope::Skill, "s-dormant", "Old test")
            .unwrap();

        // 1. `packs remove-dormant --dry-run` previews without deleting anything.
        let dry = run_pack_remove_dormant(&fx.store, pack_key, true).unwrap();
        assert!(dry.ok && dry.dry_run && dry.pack_note_preserved);
        assert_eq!(dry.would_remove.len(), 1);
        assert_eq!(dry.would_remove[0].skill_id, "s-dormant");
        assert_eq!(dry.skipped.len(), 3);
        assert!(fx.skills_dir.join("s-dormant").exists());

        // 2. Real `packs remove-dormant` deletes ONLY `s-dormant` and its skill note,
        //    leaves deployed/preset/pinned untouched, and PRESERVES `fork-pack-note`!
        let real = run_pack_remove_dormant(&fx.store, pack_key, false).unwrap();
        assert!(real.ok && !real.dry_run && real.pack_note_preserved);
        assert_eq!(real.removed.len(), 1);
        assert_eq!(real.removed[0].skill_id, "s-dormant");
        assert_eq!(real.skipped.len(), 3);
        assert!(!fx.skills_dir.join("s-dormant").exists());
        assert!(fx.store.get_skill_by_id("s-dormant").unwrap().is_none());
        assert!(fx.skills_dir.join("s-deployed").exists());
        assert!(fx.skills_dir.join("s-preset").exists());
        assert!(fx.skills_dir.join("s-pinned").exists());
        assert!(
            curation_notes::get_curation_note(CurationNoteScope::Skill, "s-dormant")
                .unwrap()
                .is_none()
        );
        assert_eq!(
            curation_notes::get_curation_note(CurationNoteScope::Pack, pack_key)
                .unwrap()
                .unwrap()
                .note,
            "Keep only active"
        );

        // 3. `packs deploy` dry-run then real deploy on a second target with a
        //    non-managed conflict proves non-short-circuiting receipts.
        let deploy_dir = fx.tmp.path().join("pack-deploy-dest");
        seed_target(&fx, "instance:codex:staging", "codex", &deploy_dir);
        // Place an unmanaged directory colliding with `s-pinned` so the batch
        // deploys `s-deployed` & `s-preset` while reporting a truthful failure on `s-pinned`.
        fs::create_dir_all(deploy_dir.join("s-pinned")).unwrap();
        fs::write(deploy_dir.join("s-pinned/SKILL.md"), "---\nname: foreign\n---\n").unwrap();

        let dry_deploy = run_packs(
            PacksArgs {
                command: PacksCommand::Deploy {
                    pack_key: pack_key.to_string(),
                    targets: vec!["instance:codex:staging".to_string()],
                    mode: Some("copy".to_string()),
                    category: None,
                    force_overwrite_diverged: false,
                    dry_run: true,
                },
            },
            &fx.store,
            true,
        );
        // Dry-run fails because of the unmanaged collision and deploys zero files.
        assert!(dry_deploy.is_err());
        assert!(!deploy_dir.join("s-deployed").exists());

        // Real deploy succeeds for the 2 clean skills while reporting failure on the conflict.
        let real_deploy = run_packs(
            PacksArgs {
                command: PacksCommand::Deploy {
                    pack_key: pack_key.to_string(),
                    targets: vec!["instance:codex:staging".to_string()],
                    mode: Some("copy".to_string()),
                    category: None,
                    force_overwrite_diverged: false,
                    dry_run: false,
                },
            },
            &fx.store,
            true,
        );
        assert!(real_deploy.is_err(), "partial failure must exit non-zero");
        assert!(deploy_dir.join("s-deployed/SKILL.md").exists());
        assert!(deploy_dir.join("s-preset/SKILL.md").exists());

        // 4. `packs show` works for a 0-skill pack that still has a saved pack note.
        let empty_noted_key = "repo:github.com/retired/old-pack";
        curation_notes::set_curation_note(
            CurationNoteScope::Pack,
            empty_noted_key,
            "Retired after audit",
        )
        .unwrap();
        run_packs(
            PacksArgs {
                command: PacksCommand::Show {
                    pack_key: empty_noted_key.to_string(),
                },
            },
            &fx.store,
            true,
        )
        .unwrap();

        // 5. `notes` CLI group + `skills tag migrate-facets` dry-run & real.
        assert!(run_notes(
            NotesArgs {
                command: NotesCommand::Set {
                    scope: "preset".to_string(),
                    reference: "Core".to_string(),
                    text: "x".repeat(MAX_CURATION_NOTE_CHARS + 1),
                    dry_run: true,
                },
            },
            &fx.store,
            true,
        )
        .is_err());
        run_notes(
            NotesArgs {
                command: NotesCommand::Set {
                    scope: "preset".to_string(),
                    reference: "Core".to_string(),
                    text: "Primary preset".to_string(),
                    dry_run: false,
                },
            },
            &fx.store,
            true,
        )
        .unwrap();
        assert_eq!(
            curation_notes::get_curation_note(CurationNoteScope::Preset, "preset-core")
                .unwrap()
                .unwrap()
                .note,
            "Primary preset"
        );
        run_notes(
            NotesArgs {
                command: NotesCommand::PrunePacks { dry_run: false },
            },
            &fx.store,
            true,
        )
        .unwrap();
        assert!(
            curation_notes::get_curation_note(CurationNoteScope::Pack, empty_noted_key)
                .unwrap()
                .is_none()
        );
        assert!(
            curation_notes::get_curation_note(CurationNoteScope::Pack, pack_key)
                .unwrap()
                .is_some()
        );

        crate::run_tag(
            TagArgs {
                command: TagCommand::MigrateFacets {
                    drop_profile_tags: false,
                    dry_run: true,
                },
            },
            &fx.store,
            true,
        )
        .unwrap();
        assert!(fx.store.get_tags_map().unwrap()["s-preset"].contains(&"acumatica".to_string()));

        crate::run_tag(
            TagArgs {
                command: TagCommand::MigrateFacets {
                    drop_profile_tags: false,
                    dry_run: false,
                },
            },
            &fx.store,
            true,
        )
        .unwrap();
        assert_eq!(
            fx.store.get_tags_map().unwrap()["s-preset"],
            vec!["domain:acumatica".to_string()]
        );
    }

    #[test]
    fn w10_w2_watch_list_all_and_moved() {
        let fx = setup_cli_fixture();
        seed_cli_skill(
            &fx,
            "s-moved",
            "MovedSkill",
            "https://github.com/acme/pack.git",
            &[],
            100,
        );
        seed_cli_skill(
            &fx,
            "s-quiet",
            "QuietSkill",
            "https://github.com/acme/pack.git",
            &[],
            100,
        );
        seed_cli_skill(
            &fx,
            "s-unwatched",
            "UnwatchedSkill",
            "https://github.com/acme/pack.git",
            &[],
            100,
        );

        let moved_watch = watched_upstreams::WatchedUpstream {
            id: "w-moved".to_string(),
            git_url: "https://github.com/upstream/a.git".to_string(),
            subpath: None,
            branch: Some("main".to_string()),
            last_seen_revision: Some("1111111111111111111111111111111111111111".to_string()),
            note: Some("track upstream".to_string()),
            added_at: 1,
            remote_revision: Some("2222222222222222222222222222222222222222".to_string()),
            moved: true,
            checked_at: Some(500),
            check_error: None,
            components_trusted: true,
            extra: Default::default(),
        };
        let quiet_watch = watched_upstreams::WatchedUpstream {
            id: "w-quiet".to_string(),
            git_url: "https://github.com/upstream/b.git".to_string(),
            subpath: None,
            branch: Some("main".to_string()),
            last_seen_revision: Some("3333333333333333333333333333333333333333".to_string()),
            note: None,
            added_at: 1,
            remote_revision: Some("3333333333333333333333333333333333333333".to_string()),
            moved: false,
            checked_at: Some(500),
            check_error: None,
            components_trusted: true,
            extra: Default::default(),
        };
        app_lib::core::fork_files::write(
            app_lib::core::fork_files::ForkConcern::Watch,
            "s-moved",
            &serde_json::json!({ "version": 1, "upstreams": [moved_watch] }),
        )
        .unwrap();
        app_lib::core::fork_files::write(
            app_lib::core::fork_files::ForkConcern::Watch,
            "s-quiet",
            &serde_json::json!({ "version": 1, "upstreams": [quiet_watch] }),
        )
        .unwrap();

        let all_rows = collect_library_watched_skills(&fx.store, false, false, None).unwrap();
        assert_eq!(all_rows.len(), 2);
        assert_eq!(all_rows[0].skill_id, "s-moved");
        assert_eq!(all_rows[0].moved_count, 1);
        assert_eq!(all_rows[1].skill_id, "s-quiet");
        assert_eq!(all_rows[1].moved_count, 0);

        let moved_rows = collect_library_watched_skills(&fx.store, true, false, None).unwrap();
        assert_eq!(moved_rows.len(), 1);
        assert_eq!(moved_rows[0].skill_id, "s-moved");
        assert_eq!(moved_rows[0].watches.len(), 1);
    }
}
