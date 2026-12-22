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
use app_lib::core::skill_identity;
use app_lib::core::skill_store::ProjectRecord;
use app_lib::core::target_registry;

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

/// WSL-aware lexical normalization (`AGY-W8-W2-2`, `CODEX-W8-W2-7`):
/// - Unifies `\\wsl$\<distro>` and `\\wsl.localhost\<distro>` and folds the
///   distro name ASCII-lowercase while **preserving Linux subpath case**.
/// - Case-folds Windows local paths on Windows while preserving exact case on
///   Unix filesystems.
fn normalize_project_path_for_match(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if target_registry::is_wsl_unc_path(trimmed) {
        return skill_identity::canonical_wsl_lexical_key(trimmed);
    }
    let replaced = trimmed.replace('\\', "/");
    let stripped = replaced.trim_end_matches('/');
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

    // 1. Exact ID match (zero filesystem calls).
    if let Some(exact_id) = projects.iter().find(|p| p.id == trimmed) {
        return Ok(exact_id.clone());
    }

    // 2. Lexical WSL-aware path match (zero filesystem calls).
    let normalized_query = normalize_project_path_for_match(trimmed);
    if let Some(by_lexical_path) = projects.iter().find(|p| {
        p.path == trimmed || normalize_project_path_for_match(&p.path) == normalized_query
    }) {
        return Ok(by_lexical_path.clone());
    }

    // 3. Case-insensitive registered project name match (zero filesystem calls).
    let by_name: Vec<&ProjectRecord> = projects
        .iter()
        .filter(|p| p.name.eq_ignore_ascii_case(trimmed))
        .collect();
    match by_name.as_slice() {
        [one] => return Ok((*one).clone()),
        many if many.len() > 1 => {
            return Err(map_app_err(AppError::invalid_input(format!(
                "Project reference '{trimmed}' is ambiguous; use an id or path. Candidates: {}",
                many.iter()
                    .map(|p| format!("{} (id: {}, path: {})", p.name, p.id, p.path))
                    .collect::<Vec<_>>()
                    .join("; ")
            ))));
        }
        _ => {}
    }

    // 4. Non-waking physical directory-alias fallback ONLY when the query
    //    itself is not a stopped WSL / offline path, skipping every registered
    //    offline/stopped-WSL project lexically before any OS syscall
    //    (`AGY-W8-W2-2`, `CODEX-W8-W2-7`).
    if skill_identity::is_offline_or_stopped_wsl_path(trimmed).is_none()
        && !target_registry::is_wsl_unc_path(trimmed)
    {
        let query_path = Path::new(trimmed);
        if let Some(by_alias) = projects.iter().find(|p| {
            skill_identity::is_offline_or_stopped_wsl_path(&p.path).is_none()
                && !target_registry::is_wsl_unc_path(&p.path)
                && skill_identity::same_physical_dir_root_non_waking(Path::new(&p.path), query_path)
        }) {
            return Ok(by_alias.clone());
        }
    }

    Err(map_app_err(AppError::not_found(format!(
        "Project not found: {trimmed}; run `projects list` to see registered projects"
    ))))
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
    app_lib::core::target_registry::hermes_profiles::with_wsl_probe_pass(|| {
        evaluate_effective_load_reports_in_pass(args, store)
    })
}

fn evaluate_effective_load_reports_in_pass(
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
        EffectiveLoadActionHint::RemoveBrokenLink { entry_id, .. } => {
            format!("targets clean-broken {entry_id}")
        }
        EffectiveLoadActionHint::ScanTarget { target_id, .. } => {
            format!("targets scan --target {target_id}")
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn make_project(id: &str, name: &str, path: &str) -> ProjectRecord {
        ProjectRecord {
            id: id.to_string(),
            name: name.to_string(),
            path: path.to_string(),
            disabled_path: None,
            workspace_type: "project".to_string(),
            linked_agent_key: None,
            linked_agent_name: None,
            sort_order: 0,
            created_at: 1,
            updated_at: 1,
        }
    }

    fn create_dir_link(src: &Path, dst: &Path) {
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent).unwrap();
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
    fn resolve_project_ref_preserves_wsl_case_and_never_wakes_stopped_wsl() {
        let tmp = TempDir::new().unwrap();
        let store = SkillStore::new_in_memory().unwrap();

        let local_real = tmp.path().join("real-repo");
        std::fs::create_dir_all(&local_real).unwrap();
        let local_alias = tmp.path().join("alias-repo");
        create_dir_link(&local_real, &local_alias);

        let wsl_upper = r"\\wsl.localhost\stopped-test-distro\home\alice\MyApp";
        let wsl_lower = r"\\wsl.localhost\stopped-test-distro\home\alice\myapp";
        let wsl_dollar_alias = r"\\wsl$\STOPPED-TEST-DISTRO\home\alice\MyApp";

        store
            .insert_project(&make_project("proj-wsl-upper", "wsl-upper", wsl_upper))
            .unwrap();
        store
            .insert_project(&make_project("proj-wsl-lower", "wsl-lower", wsl_lower))
            .unwrap();
        store
            .insert_project(&make_project(
                "proj-local",
                "local-app",
                &local_real.to_string_lossy(),
            ))
            .unwrap();

        // 1. Exact ID and name resolution succeed lexically.
        assert_eq!(
            resolve_project_ref_for_effective_load(&store, "proj-wsl-upper")
                .unwrap()
                .id,
            "proj-wsl-upper"
        );
        assert_eq!(
            resolve_project_ref_for_effective_load(&store, "WSL-LOWER")
                .unwrap()
                .id,
            "proj-wsl-lower"
        );

        // 2. WSL UNC normalization unifies `\\wsl$\` vs `\\wsl.localhost\` and
        //    folds distro case, while preserving Linux subpath case (`MyApp` != `myapp`).
        assert_eq!(
            resolve_project_ref_for_effective_load(&store, wsl_dollar_alias)
                .unwrap()
                .id,
            "proj-wsl-upper"
        );
        assert_eq!(
            resolve_project_ref_for_effective_load(&store, wsl_lower)
                .unwrap()
                .id,
            "proj-wsl-lower"
        );
        assert!(
            resolve_project_ref_for_effective_load(
                &store,
                r"\\wsl.localhost\stopped-test-distro\home\alice\MYAPP"
            )
            .is_err(),
            "wrong Linux case on WSL UNC path must not false-match another project"
        );

        // 3. Resolving a local directory symlink alias succeeds without touching
        //    any stopped WSL project (no `dunce::canonicalize` across siblings).
        assert_eq!(
            resolve_project_ref_for_effective_load(&store, &local_alias.to_string_lossy())
                .unwrap()
                .id,
            "proj-local"
        );
    }

    #[test]
    fn format_remediation_hint_renders_clean_broken_and_scan_target_commands() {
        assert_eq!(
            format_remediation_hint(&EffectiveLoadActionHint::RemoveBrokenLink {
                target_id: "global:claude_code".to_string(),
                entry_id: "te-123".to_string(),
                path: "/tmp/dead".to_string(),
            }),
            "targets clean-broken te-123"
        );
        assert_eq!(
            format_remediation_hint(&EffectiveLoadActionHint::ScanTarget {
                target_id: "global:claude_code".to_string(),
                target_label: "Claude Code".to_string(),
            }),
            "targets scan --target global:claude_code"
        );
    }

    #[test]
    fn effective_load_include_hidden_across_multiple_wsl_surfaces_probes_once_and_refreshes_on_next_call()
    {
        use app_lib::core::target_registry::hermes_profiles::{
            self, WslRunningProbeResult, WSL_RUNNING_PROBE_TIMEOUT,
        };
        use app_lib::core::target_registry::{DeploymentTargetRecord, TargetKind};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};

        let tmp = TempDir::new().unwrap();
        let store = SkillStore::new(&tmp.path().join("db.sqlite")).unwrap();

        // Register two WSL instance targets (one visible, one hidden) so
        // `--include-hidden` iterates over both via the per-surface CLI loop.
        for (id, distro, hidden) in [
            ("instance:hermes:wsl:el-cli-a", "el-cli-a", false),
            ("instance:hermes:wsl:el-cli-b", "el-cli-b", true),
        ] {
            store
                .upsert_deployment_target(&DeploymentTargetRecord {
                    id: id.to_string(),
                    kind: TargetKind::AgentInstance,
                    agent_key: "hermes".to_string(),
                    instance_key: Some(format!("wsl:{distro}")),
                    project_id: None,
                    display_name: format!("Hermes ({distro})"),
                    skills_dir: format!(r"\\wsl.localhost\{distro}\home\u\.hermes\skills"),
                    disabled_dir: None,
                    recursive_scan: true,
                    sync_mode_override: Some("copy".to_string()),
                    auto_link_identical: false,
                    discovery_source: "wsl_manual".to_string(),
                    enabled: true,
                    hidden,
                    created_at: 1,
                    updated_at: 1,
                })
                .unwrap();
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let state = Arc::new(Mutex::new(WslRunningProbeResult::TimedOut(
            WSL_RUNNING_PROBE_TIMEOUT,
        )));
        let calls_ref = Arc::clone(&calls);
        let state_ref = Arc::clone(&state);
        let _runner = hermes_profiles::scoped_wsl_probe_runner_override(Arc::new(move || {
            calls_ref.fetch_add(1, Ordering::SeqCst);
            state_ref.lock().unwrap().clone()
        }));

        let args = EffectiveLoadArgs {
            surface_id: None,
            project: None,
            include_hidden: true,
            no_vendor_tiers: false,
            only_issues: false,
        };

        // Pass 1: `--include-hidden` evaluates BOTH WSL surfaces using EXACTLY 1 probe.
        let r1 = evaluate_effective_load_reports(&args, &store).unwrap();
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "targets effective-load --include-hidden across multiple WSL surfaces must probe once"
        );
        let wsl_a1 = r1
            .iter()
            .find(|r| r.surface_id == "wsl:el-cli-a:hermes")
            .expect("visible WSL surface present");
        let wsl_b1 = r1
            .iter()
            .find(|r| r.surface_id == "wsl:el-cli-b:hermes")
            .expect("hidden WSL surface present");
        assert!(wsl_a1
            .incomplete_roots
            .iter()
            .any(|ir| ir.message.contains("timed out")));
        assert!(wsl_b1
            .incomplete_roots
            .iter()
            .any(|ir| ir.message.contains("timed out")));

        // Pass 2: immediate back-to-back call after stub flips to Confirmed([]) re-probes fresh.
        *state.lock().unwrap() = WslRunningProbeResult::Confirmed(Vec::new());
        let r2 = evaluate_effective_load_reports(&args, &store).unwrap();
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "back-to-back targets effective-load must re-probe fresh"
        );
        let wsl_a2 = r2
            .iter()
            .find(|r| r.surface_id == "wsl:el-cli-a:hermes")
            .expect("visible WSL surface present in pass 2");
        assert!(
            wsl_a2
                .incomplete_roots
                .iter()
                .any(|ir| ir.message.contains("currently stopped")),
            "expected confirmed-stopped message after fresh re-probe, got: {:?}",
            wsl_a2.incomplete_roots
        );
    }
}
