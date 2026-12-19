//! `targets effective-load` CLI command (`sm-7h8.6`): evaluate what skills an
//! agent surface (or all surfaces) actually loads across precedence roots and
//! vendor tiers, along with token-budget estimates, shadowing/duplicate/broken
//! link diagnostics, and actionable remediation commands.
//!
//! Strictly read-only: opens `SkillStore::open_read_only` via the CLI dry-run
//! store path so zero SQLite, `baselines.git`, or disk writes ever occur.

use std::fmt::Write as _;

use super::*;
use app_lib::commands::effective_load as effective_load_cmd;
use app_lib::core::agent_surfaces::{AgentSurfaceSpec, PromptListingFormat};
use app_lib::core::effective_load::{
    EffectiveEntryStatus, EffectiveLoadActionHint, EffectiveLoadReportDto, EffectiveSkillEntryDto,
};
use app_lib::core::skill_store::ProjectRecord;

#[derive(Args, Debug)]
pub(crate) struct EffectiveLoadArgs {
    /// Optional agent surface id (e.g. `antigravity_cli`, `codex`, `claude_code`, `gemini_cli`, `hermes`)
    /// or unambiguous primary agent key. Omit to evaluate all visible surfaces.
    pub surface_id: Option<String>,
    /// Optional registered project ref (id, case-insensitive name, or path) to overlay onto the read-set.
    #[arg(long, value_name = "PROJECT")]
    pub project: Option<String>,
    /// Exclude read-only vendor tiers (plugins, synced dirs, `.system`, stock bundled skills).
    #[arg(long)]
    pub no_vendor_tiers: bool,
    /// Filter displayed/returned entries to issues only (shadowed, duplicate, broken, foreign-replaced, name collisions)
    /// while preserving full budget, counts, roots, and incomplete-root metadata.
    #[arg(long)]
    pub only_issues: bool,
    /// When evaluating all surfaces (no `<surface_id>`), also include surfaces hidden via overrides.
    #[arg(long)]
    pub include_hidden: bool,
}

fn normalize_project_path_for_match(raw: &str) -> String {
    let trimmed = raw.trim().replace('\\', "/");
    let stripped = trimmed.trim_end_matches('/');
    if cfg!(windows) {
        stripped.to_ascii_lowercase()
    } else {
        stripped.to_string()
    }
}

pub(crate) fn resolve_project_ref_for_effective_load(
    store: &SkillStore,
    reference: &str,
) -> anyhow::Result<ProjectRecord> {
    let trimmed = reference.trim();
    if trimmed.is_empty() {
        return Err(map_app_err(AppError::invalid_input(
            "Project reference must not be empty",
        )));
    }

    let projects = store.get_all_projects()?;
    if let Some(exact_id) = projects.iter().find(|p| p.id == trimmed) {
        return Ok(exact_id.clone());
    }

    let canonical = dunce::canonicalize(trimmed).ok();
    let normalized_query = normalize_project_path_for_match(trimmed);
    if let Some(by_path) = projects.iter().find(|p| {
        p.path == trimmed
            || normalize_project_path_for_match(&p.path) == normalized_query
            || canonical.as_ref().is_some_and(|canon| {
                dunce::canonicalize(&p.path).is_ok_and(|existing| &existing == canon)
            })
    }) {
        return Ok(by_path.clone());
    }

    let by_name: Vec<&ProjectRecord> = projects
        .iter()
        .filter(|p| p.name.eq_ignore_ascii_case(trimmed))
        .collect();
    match by_name.as_slice() {
        [one] => Ok((*one).clone()),
        [] => Err(map_app_err(AppError::not_found(format!(
            "Project not found: {trimmed}; run `projects list` to see registered projects"
        )))),
        many => Err(map_app_err(AppError::invalid_input(format!(
            "Project reference '{trimmed}' is ambiguous; use an id or path. Candidates: {}",
            many.iter()
                .map(|p| format!("{} (id: {}, path: {})", p.name, p.id, p.path))
                .collect::<Vec<_>>()
                .join("; ")
        )))),
    }
}

pub(crate) fn resolve_surface_id(
    store: &SkillStore,
    reference: &str,
) -> anyhow::Result<String> {
    let trimmed = reference.trim();
    if trimmed.is_empty() {
        return Err(map_app_err(AppError::invalid_input(
            "Surface reference must not be empty",
        )));
    }

    let all_surfaces =
        effective_load_cmd::list_effective_load_surfaces_internal(store, true).map_err(map_app_err)?;

    if let Some(exact) = all_surfaces.iter().find(|s| s.surface_id == trimmed) {
        return Ok(exact.surface_id.clone());
    }

    let ci_id: Vec<&AgentSurfaceSpec> = all_surfaces
        .iter()
        .filter(|s| s.surface_id.eq_ignore_ascii_case(trimmed))
        .collect();
    if let [one] = ci_id.as_slice() {
        return Ok(one.surface_id.clone());
    }

    let visible_agent_matches: Vec<&AgentSurfaceSpec> = all_surfaces
        .iter()
        .filter(|s| !s.hidden && s.primary_agent_key.eq_ignore_ascii_case(trimmed))
        .collect();
    let agent_matches = if visible_agent_matches.is_empty() {
        all_surfaces
            .iter()
            .filter(|s| s.primary_agent_key.eq_ignore_ascii_case(trimmed))
            .collect::<Vec<_>>()
    } else {
        visible_agent_matches
    };

    match agent_matches.as_slice() {
        [one] => Ok(one.surface_id.clone()),
        many if many.len() > 1 => Err(map_app_err(AppError::invalid_input(format!(
            "Surface reference '{trimmed}' matches multiple surfaces; pass an exact surface_id. Candidates: {}",
            many.iter()
                .map(|s| format!("{} ({})", s.surface_id, s.display_name))
                .collect::<Vec<_>>()
                .join(", ")
        )))),
        _ => Err(map_app_err(AppError::not_found(format!(
            "Agent surface not found: {trimmed}. Available surfaces: {}",
            all_surfaces
                .iter()
                .map(|s| s.surface_id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )))),
    }
}

fn is_issue_entry(entry: &EffectiveSkillEntryDto) -> bool {
    matches!(
        entry.status,
        EffectiveEntryStatus::Shadowed
            | EffectiveEntryStatus::DuplicateLoaded
            | EffectiveEntryStatus::BrokenLink
            | EffectiveEntryStatus::ForeignReplaced
    ) || entry.is_foreign_replaced
        || entry.has_name_collision
}

fn filter_report_issues(report: &mut EffectiveLoadReportDto) {
    report.entries.retain(is_issue_entry);
}

pub(crate) fn evaluate_effective_load_reports(
    args: &EffectiveLoadArgs,
    store: &SkillStore,
) -> anyhow::Result<Vec<EffectiveLoadReportDto>> {
    let project_id = match args.project.as_deref() {
        Some(raw) => Some(resolve_project_ref_for_effective_load(store, raw)?.id),
        None => None,
    };
    let include_vendor_tiers = !args.no_vendor_tiers;

    let mut reports = if let Some(ref surface_ref) = args.surface_id {
        let resolved_id = resolve_surface_id(store, surface_ref)?;
        vec![effective_load_cmd::evaluate_effective_load_surface_internal(
            store,
            &resolved_id,
            project_id.as_deref(),
            include_vendor_tiers,
        )
        .map_err(map_app_err)?]
    } else if args.include_hidden {
        let surfaces = effective_load_cmd::list_effective_load_surfaces_internal(store, true)
            .map_err(map_app_err)?;
        let mut out = Vec::with_capacity(surfaces.len());
        for surface in surfaces {
            out.push(
                effective_load_cmd::evaluate_effective_load_surface_internal(
                    store,
                    &surface.surface_id,
                    project_id.as_deref(),
                    include_vendor_tiers,
                )
                .map_err(map_app_err)?,
            );
        }
        out
    } else {
        effective_load_cmd::evaluate_all_effective_load_surfaces_internal(
            store,
            project_id.as_deref(),
            include_vendor_tiers,
        )
        .map_err(map_app_err)?
    };

    if args.only_issues {
        for report in &mut reports {
            filter_report_issues(report);
        }
    }

    Ok(reports)
}

pub(crate) fn run_effective_load(
    args: EffectiveLoadArgs,
    store: &SkillStore,
    json: bool,
) -> anyhow::Result<()> {
    let single_requested = args.surface_id.is_some();
    let only_issues = args.only_issues;
    let reports = evaluate_effective_load_reports(&args, store)?;

    if json {
        if single_requested {
            if let Some(report) = reports.first() {
                print_json(report, true);
            }
        } else {
            print_json(&reports, true);
        }
        return Ok(());
    }

    println!("{}", render_effective_load_plain(&reports, only_issues));
    Ok(())
}

fn format_number(n: u32) -> String {
    let digits = n.to_string();
    let bytes = digits.as_bytes();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (idx, &b) in bytes.iter().enumerate() {
        if idx > 0 && (bytes.len() - idx) % 3 == 0 {
            out.push(',');
        }
        out.push(b as char);
    }
    out
}

fn prompt_format_label(format: PromptListingFormat) -> &'static str {
    match format {
        PromptListingFormat::NameDescPath => "name+desc+path",
        PromptListingFormat::CompactNamePath => "compact(name+path)",
    }
}

fn status_tag(status: EffectiveEntryStatus) -> &'static str {
    match status {
        EffectiveEntryStatus::Active => "ACTIVE",
        EffectiveEntryStatus::HiddenDmi => "HIDDEN_DMI",
        EffectiveEntryStatus::Shadowed => "SHADOWED",
        EffectiveEntryStatus::DuplicateLoaded => "DUPLICATE",
        EffectiveEntryStatus::BrokenLink => "BROKEN_LINK",
        EffectiveEntryStatus::ForeignReplaced => "FOREIGN_REPLACED",
    }
}

fn format_remediation_hint(hint: &EffectiveLoadActionHint) -> String {
    match hint {
        EffectiveLoadActionHint::UndeployFromTarget {
            skill_id,
            target_id,
            ..
        } => format!("skills undeploy {skill_id} --target {target_id}"),
        EffectiveLoadActionHint::ForgetDeploymentDbOnly { deployment_id, .. } => {
            format!("targets forget-deployment {deployment_id}")
        }
        EffectiveLoadActionHint::RelinkDeployment {
            skill_id,
            target_id,
            ..
        } => format!("skills deploy {skill_id} --target {target_id}"),
        EffectiveLoadActionHint::RemoveBrokenLink {
            entry_id: Some(entry_id),
            ..
        } => format!("targets clean-broken {entry_id}"),
        EffectiveLoadActionHint::RemoveBrokenLink {
            entry_id: None,
            path,
            ..
        } => format!("remove broken link {path} (run `targets scan` first for entry id)"),
        EffectiveLoadActionHint::InspectShadowDiff {
            winner_path,
            shadowed_path,
        } => format!("diff winner '{winner_path}' vs shadowed '{shadowed_path}'"),
        EffectiveLoadActionHint::OpenSkillDetail { skill_id } => {
            format!("skills show {skill_id}")
        }
    }
}

pub(crate) fn render_effective_load_plain(
    reports: &[EffectiveLoadReportDto],
    only_issues: bool,
) -> String {
    if reports.is_empty() {
        return "No visible agent surfaces found.".to_string();
    }

    let mut out = String::new();
    for (idx, report) in reports.iter().enumerate() {
        if idx > 0 {
            out.push_str("\n---\n\n");
        }

        let context = match report.project_name.as_deref() {
            Some(name) => format!("+ Project {name}"),
            None => "Global only".to_string(),
        };
        let vendor_flag = if report.include_vendor_tiers {
            "vendor tiers: on"
        } else {
            "vendor tiers: off"
        };
        let _ = writeln!(
            out,
            "{} ({}) · {} · {}",
            report.display_name, report.surface_id, context, vendor_flag
        );

        let budget_line = match report.budget.ceiling_tokens {
            Some(ceiling) => {
                let pct = report
                    .budget
                    .utilization_pct
                    .map(|p| format!(" ({p:.1}%)"))
                    .unwrap_or_default();
                format!(
                    "  Budget: ~{} / {} tok est.{} [user: ~{}, vendor: ~{}, format: {}]",
                    format_number(report.budget.total_tokens),
                    format_number(ceiling),
                    pct,
                    format_number(report.budget.user_roots_tokens),
                    format_number(report.budget.vendor_tiers_tokens),
                    prompt_format_label(report.budget.format)
                )
            }
            None => format!(
                "  Budget: ~{} tok est. [user: ~{}, vendor: ~{}, format: {}]",
                format_number(report.budget.total_tokens),
                format_number(report.budget.user_roots_tokens),
                format_number(report.budget.vendor_tiers_tokens),
                prompt_format_label(report.budget.format)
            ),
        };
        let _ = writeln!(out, "{budget_line}");

        let c = &report.counts;
        let _ = writeln!(
            out,
            "  Counts: active={}, hidden_dmi={}, shadowed={}, duplicate={}, collisions={}, broken={}, foreign_replaced={}, vendor={}",
            c.active_visible,
            c.hidden_dmi,
            c.shadowed,
            c.duplicate_loaded,
            c.name_collisions,
            c.broken_links,
            c.foreign_replaced,
            c.vendor_tier_entries
        );

        if !report.roots.is_empty() {
            out.push_str("  Precedence roots:\n");
            for root in &report.roots {
                let path_part = root
                    .path
                    .as_deref()
                    .map(|p| format!(" [{p}]"))
                    .unwrap_or_default();
                if let Some(ref skip) = root.skip_reason {
                    let _ = writeln!(
                        out,
                        "    {}. {}{} — skipped ({}: {})",
                        root.rank + 1,
                        root.label,
                        path_part,
                        skip.kind,
                        skip.message
                    );
                } else {
                    let _ = writeln!(
                        out,
                        "    {}. {}{} — {} total ({} active, {} shadowed, {} dup, {} dmi, {} broken, ~{} tok)",
                        root.rank + 1,
                        root.label,
                        path_part,
                        root.total_entries,
                        root.active_count,
                        root.shadowed_count,
                        root.duplicate_count,
                        root.hidden_dmi_count,
                        root.broken_count,
                        format_number(root.estimated_tokens)
                    );
                }
            }
        }

        if !report.incomplete_roots.is_empty() {
            out.push_str("  Incomplete roots:\n");
            for skip in &report.incomplete_roots {
                let _ = writeln!(
                    out,
                    "    - {} ({}): {}",
                    skip.root_label, skip.kind, skip.message
                );
            }
        }

        let heading = if only_issues {
            format!("  Issue entries ({}):", report.entries.len())
        } else {
            format!("  Entries ({}):", report.entries.len())
        };
        let _ = writeln!(out, "{heading}");

        if report.entries.is_empty() {
            if only_issues {
                out.push_str("    (no issues detected)\n");
            } else {
                out.push_str("    (no skills found)\n");
            }
        } else {
            for entry in &report.entries {
                let name_display = if entry.slug != entry.frontmatter_name {
                    format!("{} [slug: {}]", entry.frontmatter_name, entry.slug)
                } else {
                    entry.frontmatter_name.clone()
                };
                let mut flags = Vec::new();
                if entry.is_foreign_replaced {
                    flags.push("foreign_replaced");
                }
                if entry.has_name_collision {
                    flags.push("collision");
                }
                if entry.is_vendor_tier {
                    flags.push("vendor");
                }
                let flags_str = if flags.is_empty() {
                    String::new()
                } else {
                    format!(" [{}]", flags.join(", "))
                };
                let _ = writeln!(
                    out,
                    "    - [{}] {} · {} · ~{} tok{}",
                    status_tag(entry.status),
                    name_display,
                    entry.source_root_label,
                    format_number(entry.estimated_tokens),
                    flags_str
                );
                if let Some(ref winner) = entry.shadowed_by_path {
                    let _ = writeln!(out, "      shadowed by: {winner}");
                }
                for hint in &entry.remediations {
                    if !matches!(hint, EffectiveLoadActionHint::OpenSkillDetail { .. }) {
                        let _ = writeln!(out, "      hint: {}", format_remediation_hint(hint));
                    }
                }
            }
        }
    }

    out.trim_end().to_string()
}
