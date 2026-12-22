//! `targets` CLI command family (`sm-w5y.6`): list, scan, add-instance,
//! auto-link, link-identical, convert-to-symlink, and forget-deployment.
//!
//! All core behavior lives in `app_lib::commands::{inbox, target_sync}` and
//! `app_lib::core::target_registry`; this module handles argument parsing,
//! target resolution, dispatch, and JSON/human output.

use super::*;
use app_lib::commands::{
    inbox as inbox_cmd, target_deploy as target_deploy_cmd, target_sync as target_sync_cmd,
};
use app_lib::core::hermes_profiles;
use app_lib::core::target_registry::{
    DeploymentTargetRecord, TargetKind, SHARED_USER_AGENTS_KEY, SHARED_USER_AGENTS_TARGET_ID,
};
use app_lib::core::target_sync;
use app_lib::core::wsl_discovery::WslDiscoveryReportDto;
use clap::ValueEnum;

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TargetKindArg {
    #[value(name = "global", alias = "global_agent")]
    Global,
    #[value(name = "shared", alias = "shared_dir")]
    Shared,
    #[value(name = "instance", alias = "agent_instance")]
    Instance,
    #[value(name = "project", alias = "project_dir")]
    Project,
    #[value(name = "linked", alias = "linked_workspace")]
    Linked,
}

impl TargetKindArg {
    pub(crate) fn to_target_kind(self) -> TargetKind {
        match self {
            Self::Global => TargetKind::GlobalAgent,
            Self::Shared => TargetKind::SharedDir,
            Self::Instance => TargetKind::AgentInstance,
            Self::Project => TargetKind::ProjectDir,
            Self::Linked => TargetKind::LinkedWorkspace,
        }
    }
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OnOffArg {
    #[value(name = "on", alias = "true", alias = "1")]
    On,
    #[value(name = "off", alias = "false", alias = "0")]
    Off,
}

impl OnOffArg {
    pub(crate) fn as_bool(self) -> bool {
        matches!(self, Self::On)
    }
}

#[derive(Args, Debug)]
pub(crate) struct TargetsArgs {
    #[command(subcommand)]
    pub command: TargetsCommand,
}

#[derive(Subcommand, Debug)]
pub(crate) enum TargetsCommand {
    /// List unified deployment targets (global agents, Hermes profiles/WSL instances, projects).
    List {
        /// Filter by target kind (`global`, `instance`, `project`, `linked`).
        #[arg(long, value_enum)]
        kind: Option<TargetKindArg>,
        /// Include hidden targets (e.g. hidden test Hermes profiles).
        #[arg(long)]
        include_hidden: bool,
    },
    /// Discover Hermes profiles (unless skipped) and run read-only target scanning.
    Scan {
        /// Scan only this deployment target (id, agent key, instance key, or display name).
        #[arg(long)]
        target: Option<String>,
        /// Skip Hermes named-profile auto-discovery before scanning.
        #[arg(long)]
        no_discover_hermes: bool,
        /// Preview discovery and scan counts without writing to SQLite or disk.
        #[arg(long)]
        dry_run: bool,
    },
    /// Register an explicit agent instance or WSL skills directory target.
    AddInstance {
        /// Agent key (e.g. `hermes`, `freehand`, `claude_code`).
        #[arg(long)]
        agent: String,
        /// Instance identifier (e.g. `profile:work` or `wsl:openclaw`).
        #[arg(long)]
        name: String,
        /// Path to the instance's skills directory (local or WSL UNC).
        #[arg(long)]
        path: String,
        /// Optional human-readable label (defaults to `<agent> (<name>)`).
        #[arg(long)]
        display_name: Option<String>,
        /// Optional sync mode override (`copy` or `symlink`).
        #[arg(long)]
        sync_mode: Option<String>,
        /// Preview the normalized target record without writing to SQLite or disk.
        #[arg(long)]
        dry_run: bool,
    },
    /// Toggle opt-in auto-linking of byte-identical non-bundled copies for a target.
    AutoLink {
        /// Target id, agent key, instance key, or display name.
        target_id: String,
        /// Enable (`on`) or disable (`off`) auto-link-identical for this target.
        #[arg(value_enum)]
        state: OnOffArg,
        /// Preview the auto-link toggle without writing to SQLite.
        #[arg(long)]
        dry_run: bool,
    },
    /// Convert eligible byte-identical copy skills into directory symlinks.
    LinkIdentical {
        /// Target id or key. Omit to process all enabled targets with auto-link enabled.
        target_id: Option<String>,
        /// Preview which copies would be linked without touching disk or SQLite.
        #[arg(long)]
        dry_run: bool,
    },
    /// Convert one in-sync copy deployment into a directory symlink.
    ConvertToSymlink {
        /// Deployment id directly, or a target id/key when paired with `--skill`.
        reference: String,
        /// Skill ref (id / name / dir basename / central path) inside the target.
        #[arg(long)]
        skill: Option<String>,
        /// Preview conversion without touching disk or SQLite.
        #[arg(long)]
        dry_run: bool,
    },
    /// Forget a deployment record purely in SQLite without touching disk (B-8 seam).
    ForgetDeployment {
        /// Deployment id to forget in SQLite.
        deployment_id: String,
        /// Leave the path eligible for Inbox instead of marking it `external_owned`.
        #[arg(long)]
        keep_inbox: bool,
        /// Preview what would be forgotten without mutating SQLite.
        #[arg(long)]
        dry_run: bool,
    },
    /// Evaluate effective skill load, precedence shadowing, and context-budget estimates per agent surface.
    EffectiveLoad(effective_load_cli::EffectiveLoadArgs),
    /// Discover local Hermes profiles and/or opt-in running WSL agent skill targets (never wakes stopped WSL).
    Discover {
        /// Discover local Hermes named profiles (default when neither `--hermes` nor `--wsl` is passed).
        #[arg(long)]
        hermes: bool,
        /// Opt-in: probe currently running WSL distributions for agent skill roots (never wakes stopped distros).
        #[arg(long)]
        wsl: bool,
        /// Preview discovered targets without writing any rows to SQLite.
        #[arg(long)]
        dry_run: bool,
    },
    /// Fast pointer-only reconciliation across global/shared targets to detect foreign-replaced or missing links.
    Reconcile {
        /// Limit reconciliation to one target (id, agent key, instance key, or display name).
        #[arg(long)]
        target: Option<String>,
        /// Inspect live pointers without updating SQLite status rows.
        #[arg(long)]
        dry_run: bool,
    },
    /// Safely remove one verified dangling symlink/junction recorded as a `broken_link` target entry.
    CleanBroken {
        /// Target entry id of the broken link (from `inbox list` or `health`).
        entry_id: String,
        /// Validate safety gates and preview cleanup without mutating disk or SQLite.
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Debug, Serialize)]
pub(crate) struct TargetsDiscoverReport {
    pub ok: bool,
    pub dry_run: bool,
    pub checked_hermes: bool,
    pub checked_wsl: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hermes_profiles: Option<Vec<DeploymentTargetRecord>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hermes_skipped_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wsl: Option<WslDiscoveryReportDto>,
}

#[derive(Debug, Serialize)]
pub(crate) struct TargetMutationPreview {
    pub dry_run: bool,
    #[serde(flatten)]
    pub target: DeploymentTargetRecord,
}

#[derive(Debug, Serialize)]
pub(crate) struct ForgetDeploymentReport {
    pub ok: bool,
    pub dry_run: bool,
    pub forgotten: bool,
    pub deployment_id: String,
    pub skill_id: String,
    pub target_id: String,
    pub relative_path: String,
    pub target_path: String,
    pub marked_external_owned: bool,
}

pub(crate) fn resolve_target_ref_in_list(
    targets: &[DeploymentTargetRecord],
    reference: &str,
) -> anyhow::Result<DeploymentTargetRecord> {
    let trimmed = reference.trim();
    if trimmed.is_empty() {
        bail!("deployment target reference must not be empty");
    }

    if let Some(exact) = targets.iter().find(|t| t.id == trimmed) {
        return Ok(exact.clone());
    }

    if trimmed.eq_ignore_ascii_case(SHARED_USER_AGENTS_TARGET_ID) {
        if let Some(shared) = targets
            .iter()
            .find(|t| t.id == SHARED_USER_AGENTS_TARGET_ID || t.kind == TargetKind::SharedDir)
        {
            return Ok(shared.clone());
        }
    }

    if trimmed.eq_ignore_ascii_case("shared") || trimmed.eq_ignore_ascii_case(SHARED_USER_AGENTS_KEY)
    {
        let shared_match = targets
            .iter()
            .find(|t| t.id == SHARED_USER_AGENTS_TARGET_ID || t.kind == TargetKind::SharedDir);
        if let Some(shared) = shared_match {
            let mut competing: Vec<&DeploymentTargetRecord> = targets
                .iter()
                .filter(|t| {
                    t.id != shared.id
                        && (t.id.eq_ignore_ascii_case(&format!("global:{trimmed}"))
                            || t.id.eq_ignore_ascii_case(&format!("instance:{trimmed}"))
                            || t.agent_key.eq_ignore_ascii_case(trimmed)
                            || t.display_name.eq_ignore_ascii_case(trimmed)
                            || t.instance_key.as_deref().is_some_and(|inst| {
                                inst.eq_ignore_ascii_case(trimmed)
                                    || format!("{}:{inst}", t.agent_key)
                                        .eq_ignore_ascii_case(trimmed)
                                    || inst
                                        .strip_prefix("profile:")
                                        .is_some_and(|short| short.eq_ignore_ascii_case(trimmed))
                            }))
                })
                .collect();
            if competing.is_empty() {
                return Ok(shared.clone());
            }
            competing.push(shared);
            competing.sort_by(|a, b| a.id.cmp(&b.id));
            competing.dedup_by(|a, b| a.id == b.id);
            if let Some(resolved) = pick_unique_target(trimmed, &competing)? {
                return Ok(resolved);
            }
        }
    }

    let shared_id = format!("shared:{trimmed}");
    if let Some(shared) = targets.iter().find(|t| t.id == shared_id) {
        return Ok(shared.clone());
    }

    let global_id = format!("global:{trimmed}");
    if let Some(global) = targets.iter().find(|t| t.id == global_id) {
        return Ok(global.clone());
    }

    let instance_id = format!("instance:{trimmed}");
    if let Some(instance) = targets.iter().find(|t| t.id == instance_id) {
        return Ok(instance.clone());
    }

    let matches_agent_instance: Vec<&DeploymentTargetRecord> = targets
        .iter()
        .filter(|t| {
            t.instance_key.as_deref().is_some_and(|inst| {
                inst.eq_ignore_ascii_case(trimmed)
                    || format!("{}:{inst}", t.agent_key).eq_ignore_ascii_case(trimmed)
                    || inst
                        .strip_prefix("profile:")
                        .is_some_and(|short| short.eq_ignore_ascii_case(trimmed))
            })
        })
        .collect();
    if let Some(resolved) = pick_unique_target(trimmed, &matches_agent_instance)? {
        return Ok(resolved);
    }

    let matches_display: Vec<&DeploymentTargetRecord> = targets
        .iter()
        .filter(|t| t.display_name.eq_ignore_ascii_case(trimmed))
        .collect();
    if let Some(resolved) = pick_unique_target(trimmed, &matches_display)? {
        return Ok(resolved);
    }

    let matches_agent: Vec<&DeploymentTargetRecord> = targets
        .iter()
        .filter(|t| t.agent_key.eq_ignore_ascii_case(trimmed))
        .collect();
    if let Some(resolved) = pick_unique_target(trimmed, &matches_agent)? {
        return Ok(resolved);
    }

    bail!("deployment target not found: {trimmed}; run `targets list` to see available targets")
}

/// Resolve a CLI target reference by exact id, `global:<key>`, `instance:<key>`,
/// `<agent>:<instance>`, or unique case-insensitive instance key / display name.
pub(crate) fn resolve_target_ref(
    store: &SkillStore,
    reference: &str,
) -> anyhow::Result<DeploymentTargetRecord> {
    let targets = store.list_deployment_targets()?;
    resolve_target_ref_in_list(&targets, reference)
}

/// Resolve a target reference for `skills deploy --target` / `skills undeploy --target`.
///
/// Mirrors [`resolve_target_ref`], and additionally resolves `shared:user_agents`
/// (or unambiguous `shared` / `agents_shared` when no existing target claims
/// that alias) to an in-memory preview of `shared:user_agents` even before
/// `shared:user_agents` has been seeded into `deployment_targets`.
pub(crate) fn resolve_deploy_target_ref(
    store: &SkillStore,
    reference: &str,
) -> anyhow::Result<DeploymentTargetRecord> {
    let targets = store.list_deployment_targets()?;
    match resolve_target_ref_in_list(&targets, reference) {
        Ok(found) => Ok(found),
        Err(err) => {
            let trimmed = reference.trim();
            let already_has_shared = targets
                .iter()
                .any(|t| t.id == SHARED_USER_AGENTS_TARGET_ID || t.kind == TargetKind::SharedDir);
            if !already_has_shared
                && (trimmed.eq_ignore_ascii_case(SHARED_USER_AGENTS_TARGET_ID)
                    || trimmed.eq_ignore_ascii_case("shared")
                    || trimmed.eq_ignore_ascii_case(SHARED_USER_AGENTS_KEY))
            {
                let preview = app_lib::core::target_registry::preview_shared_user_agents_target()?;
                let mut with_shared = targets;
                with_shared.push(preview);
                return resolve_target_ref_in_list(&with_shared, reference);
            }
            Err(err)
        }
    }
}

fn pick_unique_target(
    query: &str,
    candidates: &[&DeploymentTargetRecord],
) -> anyhow::Result<Option<DeploymentTargetRecord>> {
    match candidates {
        [] => Ok(None),
        [one] => Ok(Some((*one).clone())),
        many => bail!(
            "deployment target reference '{query}' is ambiguous; use an exact target id. Candidates: {}",
            many.iter()
                .map(|t| format!("{} ({})", t.id, t.display_name))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

fn expand_instance_path(raw: &str) -> anyhow::Result<String> {
    let trimmed = raw.trim();
    if trimmed.starts_with("~/") || trimmed == "~" {
        return Ok(expand_path(trimmed)?.to_string_lossy().to_string());
    }
    Ok(trimmed.to_string())
}

fn resolve_deployment_for_convert(
    store: &SkillStore,
    reference: &str,
    skill_ref: Option<&str>,
) -> anyhow::Result<String> {
    if let Some(skill_ref) = skill_ref {
        let target = resolve_target_ref(store, reference)?;
        let skill = resolve_skill(store, skill_ref)?;
        let matching: Vec<_> = store
            .list_deployments_for_target(&target.id)?
            .into_iter()
            .filter(|dep| dep.skill_id == skill.id)
            .collect();
        return match matching.as_slice() {
            [one] => Ok(one.id.clone()),
            [] => bail!(
                "skill '{}' is not deployed in target '{}' ({})",
                skill.name,
                target.display_name,
                target.id
            ),
            many => bail!(
                "skill '{}' has {} deployments in target '{}'; pass a specific deployment id: {}",
                skill.name,
                target.display_name,
                many.len(),
                many.iter()
                    .map(|d| format!("{} ({})", d.id, d.relative_path))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        };
    }

    if let Some(dep) = store.get_deployment(reference.trim())? {
        return Ok(dep.id);
    }

    if let Ok(target) = resolve_target_ref(store, reference) {
        bail!(
            "'{}' resolved to target '{}' ({}); pass `--skill <skill-ref>` or pass a specific deployment id",
            reference,
            target.display_name,
            target.id
        );
    }

    bail!("deployment not found: {reference}")
}

/// Check whether local-only Hermes discovery (`--wsl` NOT passed) must skip
/// the configured Hermes root because it is a WSL UNC path, an offline/stopped
/// WSL path, or a symlink chain resolving into a WSL/offline/over-budget root
/// (`CODEX-W8-W2-7`).
fn local_only_hermes_root_skip_reason(store: &SkillStore) -> Option<String> {
    use app_lib::core::{skill_identity, target_registry, tool_adapters};

    let custom_paths = tool_adapters::custom_tool_paths(store);
    let configured_skills_dir: Option<PathBuf> = custom_paths
        .get("hermes")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            store
                .get_deployment_target(&target_registry::global_target_id("hermes"))
                .ok()
                .flatten()
                .map(|t| t.skills_dir.trim().to_string())
                .filter(|dir| !dir.is_empty() && !dir.starts_with("global://"))
                .map(PathBuf::from)
        });

    let candidate_skills_dir = match configured_skills_dir {
        Some(dir) => dir,
        None => {
            let home = target_registry::effective_home_dir()?;
            let windows_local = home
                .join("AppData")
                .join("Local")
                .join("hermes")
                .join("skills");
            let dot_hermes = home.join(".hermes").join("skills");
            if let Err(reason) = skill_identity::check_local_only_root_non_waking(&windows_local) {
                return Some(reason);
            }
            if let Err(reason) = skill_identity::check_local_only_root_non_waking(&dot_hermes) {
                return Some(reason);
            }
            if windows_local.is_dir() {
                windows_local
            } else if dot_hermes.is_dir() {
                dot_hermes
            } else {
                return None;
            }
        }
    };

    if let Err(reason) = skill_identity::check_local_only_root_non_waking(&candidate_skills_dir) {
        return Some(reason);
    }
    if let Some(hermes_home) = candidate_skills_dir.parent() {
        if let Err(reason) = skill_identity::check_local_only_root_non_waking(hermes_home) {
            return Some(reason);
        }
        let profiles_dir = hermes_home.join("profiles");
        if let Err(reason) = skill_identity::check_local_only_root_non_waking(&profiles_dir) {
            return Some(reason);
        }
    }
    None
}

fn execute_targets_discover<F>(
    store: &SkillStore,
    hermes: bool,
    wsl: bool,
    dry_run: bool,
    wsl_discover: F,
) -> anyhow::Result<TargetsDiscoverReport>
where
    F: FnOnce(&SkillStore, bool) -> anyhow::Result<WslDiscoveryReportDto>,
{
    // Default when neither flag is passed: local Hermes profile discovery ONLY
    // so `--wsl` stays strictly opt-in.
    let run_hermes = hermes || !wsl;
    let run_wsl = wsl;

    let mut hermes_skipped_reason = None;
    let hermes_profiles = if run_hermes {
        if !run_wsl {
            if let Some(reason) = local_only_hermes_root_skip_reason(store) {
                hermes_skipped_reason = Some(reason);
                Some(Vec::new())
            } else {
                Some(if dry_run {
                    hermes_profiles::preview_hermes_profiles_with_policy(store, true)?
                } else {
                    inbox_cmd::discover_hermes_profiles_with_policy_internal(store, true)
                        .map_err(map_app_err)?
                })
            }
        } else {
            Some(if dry_run {
                hermes_profiles::preview_hermes_profiles(store)?
            } else {
                inbox_cmd::discover_hermes_profiles_internal(store).map_err(map_app_err)?
            })
        }
    } else {
        None
    };

    let wsl_report = if run_wsl {
        Some(wsl_discover(store, dry_run)?)
    } else {
        None
    };

    Ok(TargetsDiscoverReport {
        ok: true,
        dry_run,
        checked_hermes: run_hermes,
        checked_wsl: run_wsl,
        hermes_profiles,
        hermes_skipped_reason,
        wsl: wsl_report,
    })
}

pub(crate) fn run_targets(args: TargetsArgs, store: &SkillStore, json: bool) -> anyhow::Result<()> {
    app_lib::core::target_registry::hermes_profiles::with_wsl_probe_pass(|| {
        run_targets_in_pass(args, store, json)
    })
}

fn run_targets_in_pass(args: TargetsArgs, store: &SkillStore, json: bool) -> anyhow::Result<()> {
    match args.command {
        TargetsCommand::List {
            kind,
            include_hidden,
        } => {
            let targets = inbox_cmd::list_deployment_targets_internal(
                store,
                kind.map(TargetKindArg::to_target_kind),
                include_hidden,
            )
            .map_err(map_app_err)?;
            print_json(&targets, json);
        }
        TargetsCommand::Scan {
            target,
            no_discover_hermes,
            dry_run,
        } => {
            if dry_run {
                let mut preview_discovered = Vec::new();
                if !no_discover_hermes {
                    let skip_for_non_hermes = target.as_deref().is_some_and(|raw| {
                        resolve_target_ref(store, raw)
                            .map(|t| t.agent_key != "hermes")
                            .unwrap_or(false)
                    });
                    if !skip_for_non_hermes {
                        preview_discovered = hermes_profiles::preview_hermes_profiles(store)?;
                    }
                }

                if let Some(raw_target) = target {
                    let mut all_targets = store.list_deployment_targets()?;
                    for extra in preview_discovered {
                        if !all_targets.iter().any(|t| t.id == extra.id) {
                            all_targets.push(extra);
                        }
                    }
                    let resolved = resolve_target_ref_in_list(&all_targets, &raw_target)?;
                    let summary =
                        inbox_cmd::scan_deployment_target_preview_internal(store, &resolved)
                            .map_err(map_app_err)?;
                    print_json(&summary, json);
                } else {
                    let summaries = inbox_cmd::scan_all_deployment_targets_preview_internal(
                        store,
                        false,
                        &preview_discovered,
                    )
                    .map_err(map_app_err)?;
                    print_json(&summaries, json);
                }
            } else {
                if !no_discover_hermes {
                    let skip_for_non_hermes = target.as_deref().is_some_and(|raw| {
                        resolve_target_ref(store, raw)
                            .map(|t| t.agent_key != "hermes")
                            .unwrap_or(false)
                    });
                    if !skip_for_non_hermes {
                        inbox_cmd::discover_hermes_profiles_internal(store).map_err(map_app_err)?;
                    }
                }

                if let Some(raw_target) = target {
                    let resolved = resolve_target_ref(store, &raw_target)?;
                    let summary = inbox_cmd::scan_deployment_target_internal(store, &resolved.id)
                        .map_err(map_app_err)?;
                    print_json(&summary, json);
                } else {
                    let summaries = inbox_cmd::scan_all_deployment_targets_internal(store, false)
                        .map_err(map_app_err)?;
                    print_json(&summaries, json);
                }
            }
        }
        TargetsCommand::AddInstance {
            agent,
            name,
            path,
            display_name,
            sync_mode,
            dry_run,
        } => {
            let expanded_path = expand_instance_path(&path)?;
            let label = display_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("{} ({})", agent.trim(), name.trim()));
            let recursive = agent.trim() == "hermes";
            if dry_run {
                let preview = hermes_profiles::build_agent_instance_target_record(
                    &agent,
                    &name,
                    &label,
                    &expanded_path,
                    recursive,
                    sync_mode,
                )?;
                print_json(
                    &TargetMutationPreview {
                        dry_run: true,
                        target: preview,
                    },
                    json,
                );
            } else {
                let created = inbox_cmd::register_agent_instance_target_internal(
                    store,
                    &agent,
                    &name,
                    &label,
                    &expanded_path,
                    recursive,
                    sync_mode,
                )
                .map_err(map_app_err)?;
                print_json(&created, json);
            }
        }
        TargetsCommand::AutoLink {
            target_id,
            state,
            dry_run,
        } => {
            let mut target = resolve_target_ref(store, &target_id)?;
            if dry_run {
                target.auto_link_identical = state.as_bool();
                print_json(
                    &TargetMutationPreview {
                        dry_run: true,
                        target,
                    },
                    json,
                );
            } else {
                let updated = inbox_cmd::set_target_auto_link_identical_internal(
                    store,
                    &target.id,
                    state.as_bool(),
                )
                .map_err(map_app_err)?;
                print_json(&updated, json);
            }
        }
        TargetsCommand::LinkIdentical { target_id, dry_run } => {
            let resolved_id = match target_id {
                Some(raw) => Some(resolve_target_ref(store, &raw)?.id),
                None => None,
            };
            let report = target_sync_cmd::link_identical_for_target_internal(
                store,
                resolved_id.as_deref(),
                dry_run,
            )
            .map_err(map_app_err)?;
            print_json(&report, json);
            if !report.failed.is_empty() {
                bail!(
                    "link-identical failed for {} item(s); see report above for details",
                    report.failed.len()
                );
            }
        }
        TargetsCommand::ConvertToSymlink {
            reference,
            skill,
            dry_run,
        } => {
            let deployment_id =
                resolve_deployment_for_convert(store, &reference, skill.as_deref())?;
            let result = target_sync_cmd::convert_copy_to_symlink_internal(
                store,
                &deployment_id,
                dry_run,
            )
            .map_err(map_app_err)?;
            print_json(&result, json);
        }
        TargetsCommand::ForgetDeployment {
            deployment_id,
            keep_inbox,
            dry_run,
        } => {
            let existing = store
                .get_deployment(deployment_id.trim())?
                .ok_or_else(|| anyhow!("deployment not found: {deployment_id}"))?;
            let mark_external_owned = !keep_inbox;
            if !dry_run {
                let removed = target_sync::forget_deployment_locked(
                    store,
                    &existing.id,
                    mark_external_owned,
                )?;
                if removed.is_none() {
                    bail!("deployment not found: {deployment_id}");
                }
            }
            print_json(
                &ForgetDeploymentReport {
                    ok: true,
                    dry_run,
                    forgotten: !dry_run,
                    deployment_id: existing.id,
                    skill_id: existing.skill_id,
                    target_id: existing.target_id,
                    relative_path: existing.relative_path,
                    target_path: existing.target_path,
                    marked_external_owned: mark_external_owned,
                },
                json,
            );
        }
        TargetsCommand::EffectiveLoad(args) => {
            effective_load_cli::run_effective_load(args, store, json)?;
        }
        TargetsCommand::Discover {
            hermes,
            wsl,
            dry_run,
        } => {
            let report =
                execute_targets_discover(store, hermes, wsl, dry_run, |store, dry_run| {
                    target_deploy_cmd::discover_wsl_targets_internal(store, dry_run)
                        .map_err(map_app_err)
                })?;
            print_json(&report, json);
        }
        TargetsCommand::Reconcile { target, dry_run } => {
            let target_id = match target {
                Some(raw) => Some(resolve_target_ref(store, &raw)?.id),
                None => None,
            };
            let report = inbox_cmd::reconcile_global_deployment_pointers_internal(
                store,
                target_id.as_deref(),
                dry_run,
            )
            .map_err(map_app_err)?;
            print_json(&report, json);
        }
        TargetsCommand::CleanBroken { entry_id, dry_run } => {
            let outcome =
                inbox_cmd::remove_broken_link_entry_internal(store, entry_id.trim(), dry_run)
                    .map_err(map_app_err)?;
            print_json(&outcome, json);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use app_lib::core::baseline;
    use app_lib::core::skill_store::SkillRecord;
    use app_lib::core::target_registry::{
        DeploymentRecord, OwnershipClass, UserDisposition,
    };
    use std::fs;
    use std::process::Command;
    use tempfile::tempdir;

    const PROBE_ENV: &str = "SKILLS_MANAGER_CLI_TARGETS_PROBE";

    fn parse(args: &[&str]) -> Result<TargetsCommand, clap::Error> {
        let mut full = vec!["skills-manager-cli", "targets"];
        full.extend_from_slice(args);
        match Cli::try_parse_from(full).map(|cli| cli.command) {
            Ok(Commands::Targets(TargetsArgs { command })) => Ok(command),
            Ok(other) => panic!("unexpected command {other:?}"),
            Err(err) => Err(err),
        }
    }

    #[test]
    fn targets_commands_parse() {
        assert!(matches!(
            parse(&["list", "--kind", "instance", "--include-hidden"]).unwrap(),
            TargetsCommand::List {
                kind: Some(TargetKindArg::Instance),
                include_hidden: true,
            }
        ));
        assert!(matches!(
            parse(&["scan", "--target", "hermes", "--no-discover-hermes", "--dry-run"]).unwrap(),
            TargetsCommand::Scan {
                target: Some(t),
                no_discover_hermes: true,
                dry_run: true,
            } if t == "hermes"
        ));
        assert!(matches!(
            parse(&[
                "add-instance",
                "--agent",
                "hermes",
                "--name",
                "profile:work",
                "--path",
                "/tmp/hermes-work",
                "--display-name",
                "Hermes Work",
                "--dry-run",
            ])
            .unwrap(),
            TargetsCommand::AddInstance {
                agent,
                name,
                path,
                display_name: Some(label),
                sync_mode: None,
                dry_run: true,
            } if agent == "hermes" && name == "profile:work" && path == "/tmp/hermes-work" && label == "Hermes Work"
        ));
        assert!(matches!(
            parse(&["auto-link", "instance:hermes:profile:work", "on", "--dry-run"]).unwrap(),
            TargetsCommand::AutoLink {
                target_id,
                state: OnOffArg::On,
                dry_run: true,
            } if target_id == "instance:hermes:profile:work"
        ));
        assert!(matches!(
            parse(&["link-identical", "instance:hermes:profile:work", "--dry-run"]).unwrap(),
            TargetsCommand::LinkIdentical {
                target_id: Some(t),
                dry_run: true,
            } if t == "instance:hermes:profile:work"
        ));
        assert!(matches!(
            parse(&["convert-to-symlink", "instance:hermes:profile:work", "--skill", "demo", "--dry-run"]).unwrap(),
            TargetsCommand::ConvertToSymlink {
                reference,
                skill: Some(s),
                dry_run: true,
            } if reference == "instance:hermes:profile:work" && s == "demo"
        ));
        assert!(matches!(
            parse(&["forget-deployment", "dep-1", "--keep-inbox", "--dry-run"]).unwrap(),
            TargetsCommand::ForgetDeployment {
                deployment_id,
                keep_inbox: true,
                dry_run: true,
            } if deployment_id == "dep-1"
        ));

        // Verify `skills list --scope` and `--uncheckpointed` flags parse cleanly too.
        let cli = Cli::try_parse_from([
            "skills-manager-cli",
            "skills",
            "list",
            "--scope",
            "instance",
            "--uncheckpointed",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Commands::Skills(SkillsArgs {
                command: SkillsCommand::List {
                    scope: SkillScopeArg::Instance,
                    uncheckpointed: true,
                    ..
                }
            })
        ));
    }

    #[test]
    fn targets_cli_end_to_end_on_scratch_library() {
        let root = tempdir().unwrap();
        let name = format!(
            "{}::probe_targets_cli_end_to_end",
            module_path!().split_once("::").unwrap().1
        );
        let fake_home = root.path().join("home");
        let fake_local_appdata = fake_home.join("AppData").join("Local");
        fs::create_dir_all(&fake_local_appdata).unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &name, "--ignored", "--nocapture", "--test-threads=1"])
            .env(PROBE_ENV, root.path())
            .env("HOME", &fake_home)
            .env("USERPROFILE", &fake_home)
            .env("LOCALAPPDATA", &fake_local_appdata)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    #[ignore = "probe: run by targets_cli_end_to_end_on_scratch_library in a child process"]
    fn probe_targets_cli_end_to_end() {
        let Some(root) = std::env::var_os(PROBE_ENV).map(PathBuf::from) else {
            return;
        };
        let base = root.join("base");
        let skills = root.join("skills");
        let fake_home = root.join("home");
        let profile_skills = root.join("hermes-profile-skills");
        fs::create_dir_all(fake_home.join(".claude")).unwrap();
        central_repo::set_runtime_home_dir_override(Some(fake_home));
        central_repo::set_runtime_base_dir_override(Some(base.clone()));
        central_repo::set_runtime_skills_dir_override(Some(skills.clone()));
        fs::create_dir_all(&base).unwrap();
        fs::create_dir_all(&skills).unwrap();
        fs::create_dir_all(&profile_skills).unwrap();
        let store = SkillStore::new(&base.join("skills.db")).unwrap();

        // Register a central local skill + an identical copy in the Hermes profile.
        let lib_skill_dir = skills.join("alpha");
        fs::create_dir_all(&lib_skill_dir).unwrap();
        let content = "---\nname: alpha\ndescription: alpha desc\n---\nhello alpha\n";
        fs::write(lib_skill_dir.join("SKILL.md"), content).unwrap();
        let hash = app_lib::core::content_hash::hash_directory(&lib_skill_dir).unwrap();
        store
            .insert_skill(&SkillRecord {
                id: "skill-alpha".to_string(),
                name: "alpha".to_string(),
                description: Some("alpha desc".to_string()),
                source_type: "local".to_string(),
                source_ref: None,
                source_ref_resolved: None,
                source_subpath: None,
                source_branch: None,
                source_revision: None,
                remote_revision: None,
                central_path: lib_skill_dir.to_string_lossy().to_string(),
                content_hash: Some(hash.clone()),
                enabled: true,
                created_at: 1,
                updated_at: 1,
                status: "ok".to_string(),
                update_status: "local_only".to_string(),
                last_checked_at: None,
                last_check_error: None,
            })
            .unwrap();

        let profile_copy = profile_skills.join("dev/alpha");
        fs::create_dir_all(&profile_copy).unwrap();
        fs::write(profile_copy.join("SKILL.md"), content).unwrap();

        // 1. targets add-instance
        run_targets(
            TargetsArgs {
                command: TargetsCommand::AddInstance {
                    agent: "hermes".to_string(),
                    name: "profile:qa".to_string(),
                    path: profile_skills.to_string_lossy().to_string(),
                    display_name: Some("Hermes QA".to_string()),
                    sync_mode: Some("copy".to_string()),
                    dry_run: false,
                },
            },
            &store,
            true,
        )
        .unwrap();

        let target = resolve_target_ref(&store, "profile:qa").unwrap();
        assert_eq!(target.id, "instance:hermes:profile:qa");
        assert!(!target.auto_link_identical);

        // 2. targets auto-link on
        run_targets(
            TargetsArgs {
                command: TargetsCommand::AutoLink {
                    target_id: "profile:qa".to_string(),
                    state: OnOffArg::On,
                    dry_run: false,
                },
            },
            &store,
            true,
        )
        .unwrap();
        assert!(store
            .get_deployment_target(&target.id)
            .unwrap()
            .unwrap()
            .auto_link_identical);

        // 3. targets scan --target profile:qa --no-discover-hermes
        run_targets(
            TargetsArgs {
                command: TargetsCommand::Scan {
                    target: Some("profile:qa".to_string()),
                    no_discover_hermes: true,
                    dry_run: false,
                },
            },
            &store,
            true,
        )
        .unwrap();
        let entries = store.list_target_entries(Some(&target.id)).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].ownership_class, OwnershipClass::LibraryMatch);

        // 4. targets link-identical --dry-run leaves disk and DB untouched.
        run_targets(
            TargetsArgs {
                command: TargetsCommand::LinkIdentical {
                    target_id: Some("profile:qa".to_string()),
                    dry_run: true,
                },
            },
            &store,
            true,
        )
        .unwrap();
        assert!(!fs::symlink_metadata(&profile_copy)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(store.list_target_entries(Some(&target.id)).unwrap().len(), 1);
        assert!(store.list_deployments_for_target(&target.id).unwrap().is_empty());

        // 5. Real targets link-identical converts the identical copy and tracks deployment.
        run_targets(
            TargetsArgs {
                command: TargetsCommand::LinkIdentical {
                    target_id: Some("profile:qa".to_string()),
                    dry_run: false,
                },
            },
            &store,
            true,
        )
        .unwrap();
        let deps = store.list_deployments_for_target(&target.id).unwrap();
        assert_eq!(deps.len(), 1);
        assert_eq!(deps[0].relative_path, "dev/alpha");
        assert_eq!(deps[0].mode, "symlink");
        assert!(store.list_target_entries(Some(&target.id)).unwrap().is_empty());

        // 6. skills list --scope instance & --uncheckpointed filters.
        let inst_skills = list_skills_filtered_with_scope(
            &store,
            None,
            &[],
            None,
            None,
            SkillScopeArg::Instance,
            false,
            false,
            None,
        )
        .unwrap();
        assert_eq!(inst_skills.len(), 1);
        assert_eq!(inst_skills[0].id, "skill-alpha");

        let global_skills = list_skills_filtered_with_scope(
            &store,
            None,
            &[],
            None,
            None,
            SkillScopeArg::Global,
            false,
            false,
            None,
        )
        .unwrap();
        assert!(global_skills.is_empty());

        // `skill-alpha` is an unseeded local skill -> matched by --uncheckpointed.
        let uncp = list_with_local_changes(&store, inst_skills, false, true).unwrap();
        assert_eq!(uncp.len(), 1);
        baseline::accept_checkpoint(&store, "skill-alpha", Some("seeded"), false).unwrap();
        let summaries = list_skills(&store).unwrap();
        assert!(list_with_local_changes(&store, summaries, false, true)
            .unwrap()
            .is_empty());

        // 7. targets forget-deployment --dry-run leaves DB untouched; real removes DB row only.
        let dep_id = deps[0].id.clone();
        run_targets(
            TargetsArgs {
                command: TargetsCommand::ForgetDeployment {
                    deployment_id: dep_id.clone(),
                    keep_inbox: false,
                    dry_run: true,
                },
            },
            &store,
            true,
        )
        .unwrap();
        assert!(store.get_deployment(&dep_id).unwrap().is_some());

        run_targets(
            TargetsArgs {
                command: TargetsCommand::ForgetDeployment {
                    deployment_id: dep_id.clone(),
                    keep_inbox: false,
                    dry_run: false,
                },
            },
            &store,
            true,
        )
        .unwrap();
        assert!(store.get_deployment(&dep_id).unwrap().is_none());
        assert!(
            fs::symlink_metadata(&profile_copy).is_ok(),
            "forget-deployment must never touch disk"
        );
        let forgotten_entries = store.list_target_entries(Some(&target.id)).unwrap();
        assert_eq!(forgotten_entries.len(), 1);
        assert_eq!(
            forgotten_entries[0].user_disposition,
            UserDisposition::ExternalOwned
        );

        // 8. targets convert-to-symlink via `<target-id> --skill <ref>` (dry-run then real).
        let copy_two = profile_skills.join("cat/alpha-copy");
        fs::create_dir_all(&copy_two).unwrap();
        fs::write(copy_two.join("SKILL.md"), content).unwrap();
        store
            .upsert_deployment(&DeploymentRecord {
                id: "dep-copy-two".to_string(),
                skill_id: "skill-alpha".to_string(),
                target_id: target.id.clone(),
                relative_path: "cat/alpha-copy".to_string(),
                target_path: copy_two.to_string_lossy().to_string(),
                mode: "copy".to_string(),
                enabled: true,
                status: "ok".to_string(),
                synced_at: Some(1),
                last_error: None,
                source_hash: Some(hash),
                deployed_tree_oid: None,
            })
            .unwrap();
        run_targets(
            TargetsArgs {
                command: TargetsCommand::ConvertToSymlink {
                    reference: "profile:qa".to_string(),
                    skill: Some("alpha".to_string()),
                    dry_run: true,
                },
            },
            &store,
            true,
        )
        .unwrap();
        assert_eq!(store.get_deployment("dep-copy-two").unwrap().unwrap().mode, "copy");

        run_targets(
            TargetsArgs {
                command: TargetsCommand::ConvertToSymlink {
                    reference: "profile:qa".to_string(),
                    skill: Some("alpha".to_string()),
                    dry_run: false,
                },
            },
            &store,
            true,
        )
        .unwrap();
        assert_eq!(
            store.get_deployment("dep-copy-two").unwrap().unwrap().mode,
            "symlink"
        );

        // 9. targets link-identical exits non-zero when report.failed is non-empty (CODEX-22):
        //    a malformed `.hub/lock.json` fails TargetProtectionGuard closed into `report.failed`.
        fs::create_dir_all(profile_skills.join(".hub")).unwrap();
        fs::write(profile_skills.join(".hub/lock.json"), "{not-valid-json").unwrap();
        let err = run_targets(
            TargetsArgs {
                command: TargetsCommand::LinkIdentical {
                    target_id: Some("profile:qa".to_string()),
                    dry_run: false,
                },
            },
            &store,
            true,
        )
        .expect_err("link-identical must fail non-zero when report.failed is non-empty");
        assert!(
            err.to_string().contains("link-identical failed for 1 item(s)"),
            "unexpected error: {err}"
        );
    }

    const DRY_RUN_PROBE_ENV: &str = "SKILLS_MANAGER_CLI_TARGETS_DRY_RUN_PROBE";

    #[test]
    fn targets_dry_run_leaves_absent_skills_root_uncreated_and_existing_db_untouched() {
        let root = tempdir().unwrap();
        let fake_home = root.path().join("home");
        let fake_local_appdata = fake_home.join("AppData").join("Local");
        fs::create_dir_all(&fake_local_appdata).unwrap();
        let name = format!(
            "{}::probe_targets_dry_run_zero_footprint",
            module_path!().split_once("::").unwrap().1
        );
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &name, "--ignored", "--nocapture", "--test-threads=1"])
            .env(DRY_RUN_PROBE_ENV, root.path())
            .env("HOME", &fake_home)
            .env("USERPROFILE", &fake_home)
            .env("LOCALAPPDATA", &fake_local_appdata)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    #[ignore = "probe: run by targets_dry_run_leaves_absent_skills_root_uncreated_and_existing_db_untouched"]
    fn probe_targets_dry_run_zero_footprint() {
        let Some(root) = std::env::var_os(DRY_RUN_PROBE_ENV).map(PathBuf::from) else {
            return;
        };
        let fake_home = root.join("home");
        fs::create_dir_all(&fake_home).unwrap();
        central_repo::set_runtime_home_dir_override(Some(fake_home));

        // 1. Absent `--skills-root`: full CLI `run()` with `--dry-run` must NOT create
        //    the absent root directory or initialize any SQLite DB on disk (`CODEX-W2-24`).
        let absent_root = root.join("never-create-me");
        let profile_dir = root.join("sample-hermes-skills");
        fs::create_dir_all(&profile_dir).unwrap();
        assert!(!absent_root.exists());

        let cli_add = Cli::try_parse_from([
            "skills-manager-cli",
            "--json",
            "--skills-root",
            absent_root.to_str().unwrap(),
            "targets",
            "add-instance",
            "--agent",
            "hermes",
            "--name",
            "profile:dry",
            "--path",
            profile_dir.to_str().unwrap(),
            "--dry-run",
        ])
        .unwrap();
        run(cli_add).unwrap();
        assert!(
            !absent_root.exists(),
            "targets add-instance --dry-run must NOT create absent --skills-root"
        );

        let cli_scan = Cli::try_parse_from([
            "skills-manager-cli",
            "--json",
            "--skills-root",
            absent_root.to_str().unwrap(),
            "targets",
            "scan",
            "--no-discover-hermes",
            "--dry-run",
        ])
        .unwrap();
        run(cli_scan).unwrap();
        assert!(
            !absent_root.exists(),
            "targets scan --dry-run must NOT create absent --skills-root"
        );

        // 2. Existing library DB: snapshot directory entries & exact SQLite DB bytes
        //    before and after `targets add-instance --dry-run`, `targets auto-link --dry-run`,
        //    and `targets scan --dry-run` via full `run()` dispatch.
        let existing_skills_root = root.join("existing-root");
        fs::create_dir_all(&existing_skills_root).unwrap();
        let profile_skill = profile_dir.join("dry-skill");
        fs::create_dir_all(&profile_skill).unwrap();
        fs::write(
            profile_skill.join("SKILL.md"),
            "---\nname: dry-skill\n---\nhello\n",
        )
        .unwrap();

        // Real registration first to seed the existing DB cleanly.
        let cli_real_add = Cli::try_parse_from([
            "skills-manager-cli",
            "--json",
            "--skills-root",
            existing_skills_root.to_str().unwrap(),
            "targets",
            "add-instance",
            "--agent",
            "hermes",
            "--name",
            "profile:seeded",
            "--path",
            profile_dir.to_str().unwrap(),
        ])
        .unwrap();
        run(cli_real_add).unwrap();

        let db_path = central_repo::db_path();
        let base_dir = central_repo::base_dir();
        assert!(db_path.is_file());

        let snapshot_dir = |dir: &Path| -> Vec<String> {
            let mut names: Vec<String> = fs::read_dir(dir)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
                .collect();
            names.sort();
            names
        };

        let entries_before = snapshot_dir(&base_dir);
        let db_bytes_before = fs::read(&db_path).unwrap();

        for argv in [
            vec![
                "skills-manager-cli",
                "--json",
                "--skills-root",
                existing_skills_root.to_str().unwrap(),
                "targets",
                "add-instance",
                "--agent",
                "hermes",
                "--name",
                "profile:second",
                "--path",
                profile_dir.to_str().unwrap(),
                "--dry-run",
            ],
            vec![
                "skills-manager-cli",
                "--json",
                "--skills-root",
                existing_skills_root.to_str().unwrap(),
                "targets",
                "auto-link",
                "profile:seeded",
                "on",
                "--dry-run",
            ],
            vec![
                "skills-manager-cli",
                "--json",
                "--skills-root",
                existing_skills_root.to_str().unwrap(),
                "targets",
                "scan",
                "--target",
                "profile:seeded",
                "--no-discover-hermes",
                "--dry-run",
            ],
        ] {
            let parsed = Cli::try_parse_from(argv).unwrap();
            run(parsed).unwrap();
        }

        let entries_after = snapshot_dir(&base_dir);
        let db_bytes_after = fs::read(&db_path).unwrap();
        assert_eq!(
            entries_after, entries_before,
            "dry-run verbs must not create or remove files in base_dir"
        );
        assert_eq!(
            db_bytes_after, db_bytes_before,
            "dry-run verbs must leave SQLite DB bytes 100% unchanged"
        );
    }

    const WAL_AND_PREVIEW_PROBE_ENV: &str = "SKILLS_MANAGER_CLI_R214_PROBE";

    #[test]
    fn review_r2_read_only_wal_preview_leaves_sidecar_set_unchanged() {
        let root = tempdir().unwrap();
        let fake_home = root.path().join("home");
        let fake_local_appdata = fake_home.join("AppData").join("Local");
        fs::create_dir_all(&fake_local_appdata).unwrap();
        let name = format!(
            "{}::probe_r214_wal_and_sync_preview_zero_footprint",
            module_path!().split_once("::").unwrap().1
        );
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &name, "--ignored", "--nocapture", "--test-threads=1"])
            .env(WAL_AND_PREVIEW_PROBE_ENV, root.path())
            .env("HOME", &fake_home)
            .env("USERPROFILE", &fake_home)
            .env("LOCALAPPDATA", &fake_local_appdata)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    #[ignore = "probe: run by review_r2_read_only_wal_preview_leaves_sidecar_set_unchanged"]
    fn probe_r214_wal_and_sync_preview_zero_footprint() {
        let Some(root) = std::env::var_os(WAL_AND_PREVIEW_PROBE_ENV).map(PathBuf::from) else {
            return;
        };
        let fake_home = root.join("home");
        fs::create_dir_all(&fake_home).unwrap();
        central_repo::set_runtime_home_dir_override(Some(fake_home));

        let snapshot_recursive = |dir: &Path| -> Vec<String> {
            let mut out = Vec::new();
            for entry in walkdir::WalkDir::new(dir).min_depth(1) {
                let entry = entry.unwrap();
                let rel = entry
                    .path()
                    .strip_prefix(dir)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                out.push(rel);
            }
            out.sort();
            out
        };

        // 1. Quiescent WAL-only snapshot (`.db` + `.db-wal`, NO `.db-shm`) (`R2-14`):
        //    create a live WAL DB with an uncheckpointed committed write, copy
        //    ONLY `.db` + `.db-wal` into a clean `--skills-root` (no `.db-shm`),
        //    and verify `--dry-run` reads the WAL-committed setting while leaving
        //    the recursive directory listing 100% identical (zero `.db-shm` created!).
        let src_dir = root.join("wal-source");
        fs::create_dir_all(&src_dir).unwrap();
        let src_db = src_dir.join("skills-manager.db");
        let live_store = SkillStore::new(&src_db).unwrap();
        // Hold a read lock on a second connection so SQLite writes into `-wal`
        // without auto-checkpointing it back into the main DB file!
        let reader_conn = rusqlite::Connection::open(&src_db).unwrap();
        reader_conn.execute_batch("BEGIN DEFERRED; SELECT COUNT(*) FROM settings;").unwrap();
        live_store.set_setting("r214_wal_marker", "committed_in_wal").unwrap();
        let src_wal = src_dir.join("skills-manager.db-wal");
        assert!(
            src_wal.exists() && fs::metadata(&src_wal).unwrap().len() > 0,
            "expected non-empty WAL sidecar for test setup"
        );

        let wal_skills_root = root.join("wal-only-skills-root");
        fs::create_dir_all(&wal_skills_root).unwrap();
        fs::copy(&src_db, wal_skills_root.join("skills-manager.db")).unwrap();
        fs::copy(&src_wal, wal_skills_root.join("skills-manager.db-wal")).unwrap();
        let _ = reader_conn.execute_batch("ROLLBACK;");
        drop(reader_conn);
        drop(live_store);

        assert!(
            !wal_skills_root.join("skills-manager.db-shm").exists(),
            "test fixture must start without -shm sidecar"
        );

        let before_wal = snapshot_recursive(&wal_skills_root);
        // Verify `SkillStore::open_read_only` sees the WAL-committed marker AND creates zero sidecars!
        {
            let ro_store = SkillStore::open_read_only(&wal_skills_root.join("skills-manager.db")).unwrap();
            assert_eq!(
                ro_store.get_setting("r214_wal_marker").unwrap().as_deref(),
                Some("committed_in_wal"),
                "read-only WAL snapshot must read committed WAL data"
            );
        }
        // Also run full CLI `targets scan --dry-run` against the WAL-only root.
        let cli_wal = Cli::try_parse_from([
            "skills-manager-cli",
            "--json",
            "--skills-root",
            wal_skills_root.to_str().unwrap(),
            "targets",
            "scan",
            "--no-discover-hermes",
            "--dry-run",
        ])
        .unwrap();
        run(cli_wal).unwrap();

        let after_wal = snapshot_recursive(&wal_skills_root);
        assert_eq!(
            after_wal, before_wal,
            "read-only WAL preview must not create -shm or any other file in --skills-root"
        );

        // 2. Sync preview (`sync push --dry-run` and `sync merge --dry-run`) on an
        //    edited copy MUST leave zero new directories under `--skills-root` (`R2-14`)!
        let sync_skills_root = root.join("sync-preview-root");
        fs::create_dir_all(&sync_skills_root).unwrap();
        let profile_dir = root.join("hermes-preview-skills");
        fs::create_dir_all(&profile_dir).unwrap();

        // Seed via real CLI registration, then create a managed skill + copy deployment.
        let cli_init = Cli::try_parse_from([
            "skills-manager-cli",
            "--json",
            "--skills-root",
            sync_skills_root.to_str().unwrap(),
            "targets",
            "add-instance",
            "--agent",
            "hermes",
            "--name",
            "profile:prev",
            "--path",
            profile_dir.to_str().unwrap(),
        ])
        .unwrap();
        run(cli_init).unwrap();

        let dep_id = {
            let store = SkillStore::new(&central_repo::db_path()).unwrap();
            let skill_dir = central_repo::skills_dir().join("prev-skill");
            fs::create_dir_all(&skill_dir).unwrap();
            fs::write(skill_dir.join("SKILL.md"), "top\na\nb\nc\nd\nbottom\n").unwrap();
            let now = chrono::Utc::now().timestamp_millis();
            let hash = app_lib::core::content_hash::hash_directory(&skill_dir).unwrap();
            store
                .insert_skill(&SkillRecord {
                    id: "s-prev".to_string(),
                    name: "prev-skill".to_string(),
                    description: None,
                    source_type: "local".to_string(),
                    source_ref: None,
                    source_ref_resolved: None,
                    source_subpath: None,
                    source_branch: None,
                    source_revision: None,
                    remote_revision: None,
                    central_path: skill_dir.to_string_lossy().to_string(),
                    content_hash: Some(hash.clone()),
                    enabled: true,
                    created_at: now,
                    updated_at: now,
                    status: "ok".to_string(),
                    update_status: "local_only".to_string(),
                    last_checked_at: None,
                    last_check_error: None,
                })
                .unwrap();

            let target = store
                .list_deployment_targets()
                .unwrap()
                .into_iter()
                .find(|t| t.instance_key.as_deref() == Some("profile:prev"))
                .unwrap();
            let copy_dir = profile_dir.join("prev-skill");
            fs::create_dir_all(&copy_dir).unwrap();
            fs::write(copy_dir.join("SKILL.md"), "top\na\nb\nc\nd\nbottom\n").unwrap();
            let oid = baseline::snapshot_deployment_tree("dep-prev", &copy_dir).unwrap();
            store
                .upsert_deployment(&DeploymentRecord {
                    id: "dep-prev".to_string(),
                    skill_id: "s-prev".to_string(),
                    target_id: target.id,
                    relative_path: "prev-skill".to_string(),
                    target_path: copy_dir.to_string_lossy().to_string(),
                    mode: "copy".to_string(),
                    enabled: true,
                    status: "ok".to_string(),
                    synced_at: Some(now),
                    last_error: None,
                    source_hash: Some(hash),
                    deployed_tree_oid: Some(oid),
                })
                .unwrap();
            // Edit both sides cleanly so BOTH `push --force --dry-run` and `merge --dry-run` require staging!
            fs::write(skill_dir.join("SKILL.md"), "top-lib\na\nb\nc\nd\nbottom\n").unwrap();
            fs::write(copy_dir.join("SKILL.md"), "top\na\nb\nc\nd\nbottom-tgt\n").unwrap();
            "dep-prev".to_string()
        };

        // Wait for DB drop, then snapshot entire `--skills-root` before dry-runs.
        let before_sync = snapshot_recursive(&sync_skills_root);

        for argv in [
            vec![
                "skills-manager-cli",
                "--json",
                "--skills-root",
                sync_skills_root.to_str().unwrap(),
                "sync",
                "push",
                &dep_id,
                "--force",
                "--dry-run",
            ],
            vec![
                "skills-manager-cli",
                "--json",
                "--skills-root",
                sync_skills_root.to_str().unwrap(),
                "sync",
                "merge",
                &dep_id,
                "--dry-run",
            ],
        ] {
            let parsed = Cli::try_parse_from(argv).unwrap();
            run(parsed).unwrap();
        }

        let after_sync = snapshot_recursive(&sync_skills_root);
        assert_eq!(
            after_sync, before_sync,
            "sync push/merge --dry-run must add ZERO files or cache dirs under --skills-root"
        );
    }

    #[test]
    fn resolve_target_ref_recognizes_shared_user_agents_aliases() {
        let shared = DeploymentTargetRecord {
            id: SHARED_USER_AGENTS_TARGET_ID.to_string(),
            kind: TargetKind::SharedDir,
            agent_key: SHARED_USER_AGENTS_KEY.to_string(),
            instance_key: None,
            project_id: None,
            display_name: "Shared (~/.agents/skills)".to_string(),
            skills_dir: r"C:\Users\me\.agents\skills".to_string(),
            disabled_dir: None,
            recursive_scan: false,
            sync_mode_override: None,
            auto_link_identical: false,
            discovery_source: "builtin_shared".to_string(),
            enabled: true,
            hidden: false,
            created_at: 1,
            updated_at: 1,
        };
        let list = vec![shared.clone()];

        assert_eq!(
            resolve_target_ref_in_list(&list, "shared:user_agents").unwrap(),
            shared
        );
        assert_eq!(
            resolve_target_ref_in_list(&list, "agents_shared").unwrap(),
            shared
        );
        assert_eq!(
            resolve_target_ref_in_list(&list, "shared").unwrap(),
            shared
        );
        assert_eq!(TargetKindArg::Shared.to_target_kind(), TargetKind::SharedDir);
    }

    #[test]
    fn resolve_target_ref_preserves_custom_shared_target_and_reports_ambiguity() {
        let shared = DeploymentTargetRecord {
            id: SHARED_USER_AGENTS_TARGET_ID.to_string(),
            kind: TargetKind::SharedDir,
            agent_key: SHARED_USER_AGENTS_KEY.to_string(),
            instance_key: None,
            project_id: None,
            display_name: "Shared (~/.agents/skills)".to_string(),
            skills_dir: r"C:\Users\me\.agents\skills".to_string(),
            disabled_dir: None,
            recursive_scan: false,
            sync_mode_override: None,
            auto_link_identical: false,
            discovery_source: "builtin_shared".to_string(),
            enabled: true,
            hidden: false,
            created_at: 1,
            updated_at: 1,
        };
        let custom_shared = DeploymentTargetRecord {
            id: "global:shared".to_string(),
            kind: TargetKind::GlobalAgent,
            agent_key: "shared".to_string(),
            instance_key: None,
            project_id: None,
            display_name: "My Custom Shared Tool".to_string(),
            skills_dir: r"C:\Users\me\.custom-shared\skills".to_string(),
            disabled_dir: None,
            recursive_scan: false,
            sync_mode_override: None,
            auto_link_identical: false,
            discovery_source: "custom_tool".to_string(),
            enabled: true,
            hidden: false,
            created_at: 1,
            updated_at: 1,
        };

        // (a) Only `global:shared` registered (v1.50.0 behavior preserved).
        let only_custom = vec![custom_shared.clone()];
        assert_eq!(
            resolve_target_ref_in_list(&only_custom, "shared").unwrap(),
            custom_shared
        );

        // (b) Both registered in either order -> bare `shared` fails with ambiguity
        // naming both fully qualified IDs, while explicit IDs and `agents_shared` resolve cleanly.
        for list in [
            vec![shared.clone(), custom_shared.clone()],
            vec![custom_shared.clone(), shared.clone()],
        ] {
            let err = resolve_target_ref_in_list(&list, "shared")
                .expect_err("bare 'shared' must be ambiguous when global:shared also exists")
                .to_string();
            assert!(
                err.contains("ambiguous")
                    && err.contains("global:shared")
                    && err.contains(SHARED_USER_AGENTS_TARGET_ID),
                "unexpected ambiguity error: {err}"
            );
            assert_eq!(
                resolve_target_ref_in_list(&list, "global:shared").unwrap(),
                custom_shared
            );
            assert_eq!(
                resolve_target_ref_in_list(&list, SHARED_USER_AGENTS_TARGET_ID).unwrap(),
                shared
            );
            assert_eq!(
                resolve_target_ref_in_list(&list, "agents_shared").unwrap(),
                shared
            );
        }
    }

    #[test]
    fn w2c_cli_argument_parsing_and_read_only_store_routing() {
        // 1. `skills deploy` requires at least one of `--agent` or `--target`.
        assert!(Cli::try_parse_from(["skills-manager-cli", "skills", "deploy", "alpha"]).is_err());
        assert!(Cli::try_parse_from(["skills-manager-cli", "skills", "undeploy", "alpha"]).is_err());

        // 2. `skills deploy --target` with category, mode, force-overwrite-diverged, dry-run.
        let deploy_dry = Cli::try_parse_from([
            "skills-manager-cli",
            "--json",
            "skills",
            "deploy",
            "alpha",
            "beta",
            "--target",
            "shared:user_agents",
            "--category",
            "mlops/eval",
            "--mode",
            "copy",
            "--force-overwrite-diverged",
            "--dry-run",
        ])
        .unwrap();
        assert!(uses_read_only_cli_store(&deploy_dry.command));
        assert!(matches!(
            deploy_dry.command,
            Commands::Skills(SkillsArgs {
                command: SkillsCommand::Deploy {
                    ref references,
                    ref agents,
                    ref targets,
                    category: Some(ref cat),
                    mode: Some(ref m),
                    force_overwrite_diverged: true,
                    dry_run: true,
                }
            }) if references == &vec!["alpha", "beta"]
                && agents.is_empty()
                && targets == &vec!["shared:user_agents"]
                && cat == "mlops/eval"
                && m == "copy"
        ));

        let deploy_live = Cli::try_parse_from([
            "skills-manager-cli",
            "skills",
            "deploy",
            "alpha",
            "--agent",
            "codex",
            "--target",
            "shared",
        ])
        .unwrap();
        assert!(!uses_read_only_cli_store(&deploy_live.command));

        // 3. `skills undeploy --target --discard-unpushed-copy-edits --dry-run`.
        let undeploy_dry = Cli::try_parse_from([
            "skills-manager-cli",
            "skills",
            "undeploy",
            "alpha",
            "--target",
            "shared",
            "--discard-unpushed-copy-edits",
            "--dry-run",
        ])
        .unwrap();
        assert!(uses_read_only_cli_store(&undeploy_dry.command));

        // 4. `skills identity --collisions-only` is always read-only.
        let identity_cli = Cli::try_parse_from([
            "skills-manager-cli",
            "--json",
            "skills",
            "identity",
            "--collisions-only",
        ])
        .unwrap();
        assert!(uses_read_only_cli_store(&identity_cli.command));
        assert!(matches!(
            identity_cli.command,
            Commands::Skills(SkillsArgs {
                command: SkillsCommand::Identity(identity_cli::IdentityArgs {
                    collisions_only: true
                })
            })
        ));

        // 5. `targets effective-load` is always read-only.
        let eff_cli = Cli::try_parse_from([
            "skills-manager-cli",
            "--json",
            "targets",
            "effective-load",
            "antigravity_cli",
            "--project",
            "my-app",
            "--no-vendor-tiers",
            "--only-issues",
            "--include-hidden",
        ])
        .unwrap();
        assert!(uses_read_only_cli_store(&eff_cli.command));
        assert!(matches!(
            eff_cli.command,
            Commands::Targets(TargetsArgs {
                command: TargetsCommand::EffectiveLoad(effective_load_cli::EffectiveLoadArgs {
                    surface_id: Some(ref s),
                    project: Some(ref p),
                    no_vendor_tiers: true,
                    only_issues: true,
                    include_hidden: true,
                })
            }) if s == "antigravity_cli" && p == "my-app"
        ));

        // 6. `targets discover`, `targets reconcile`, `targets clean-broken` dry-run vs live routing.
        let discover_dry = Cli::try_parse_from([
            "skills-manager-cli",
            "targets",
            "discover",
            "--hermes",
            "--wsl",
            "--dry-run",
        ])
        .unwrap();
        assert!(uses_read_only_cli_store(&discover_dry.command));
        let discover_live =
            Cli::try_parse_from(["skills-manager-cli", "targets", "discover"]).unwrap();
        assert!(!uses_read_only_cli_store(&discover_live.command));

        let reconcile_dry = Cli::try_parse_from([
            "skills-manager-cli",
            "targets",
            "reconcile",
            "--target",
            "global:claude_code",
            "--dry-run",
        ])
        .unwrap();
        assert!(uses_read_only_cli_store(&reconcile_dry.command));
        let reconcile_live =
            Cli::try_parse_from(["skills-manager-cli", "targets", "reconcile"]).unwrap();
        assert!(!uses_read_only_cli_store(&reconcile_live.command));

        let clean_dry = Cli::try_parse_from([
            "skills-manager-cli",
            "targets",
            "clean-broken",
            "entry-1",
            "--dry-run",
        ])
        .unwrap();
        assert!(uses_read_only_cli_store(&clean_dry.command));
        let clean_live = Cli::try_parse_from([
            "skills-manager-cli",
            "targets",
            "clean-broken",
            "entry-1",
        ])
        .unwrap();
        assert!(!uses_read_only_cli_store(&clean_live.command));
    }

    const W2C_PROBE_ENV: &str = "SKILLS_MANAGER_CLI_W2C_PROBE";

    #[test]
    fn w2c_cli_end_to_end_wave2_verbs_on_scratch_library() {
        let root = tempdir().unwrap();
        let name = format!(
            "{}::probe_w2c_cli_end_to_end_wave2_verbs",
            module_path!().split_once("::").unwrap().1
        );
        let fake_home = root.path().join("home");
        let fake_local_appdata = fake_home.join("AppData").join("Local");
        fs::create_dir_all(&fake_local_appdata).unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &name, "--ignored", "--nocapture", "--test-threads=1"])
            .env(W2C_PROBE_ENV, root.path())
            .env("HOME", &fake_home)
            .env("USERPROFILE", &fake_home)
            .env("LOCALAPPDATA", &fake_local_appdata)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn create_test_dir_link(target: &Path, link: &Path) {
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_dir(target, link).is_err() {
                junction::create(target, link).unwrap();
            }
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).unwrap();
        }
    }

    #[test]
    #[ignore = "probe: run by w2c_cli_end_to_end_wave2_verbs_on_scratch_library in a child process"]
    fn probe_w2c_cli_end_to_end_wave2_verbs() {
        let Some(root) = std::env::var_os(W2C_PROBE_ENV).map(PathBuf::from) else {
            return;
        };
        let base = root.join("base");
        let skills = root.join("skills");
        let fake_home = root.join("home");
        fs::create_dir_all(&base).unwrap();
        fs::create_dir_all(&skills).unwrap();
        fs::create_dir_all(fake_home.join(".claude").join("skills")).unwrap();
        fs::create_dir_all(fake_home.join(".gemini").join("skills")).unwrap();
        fs::create_dir_all(fake_home.join(".agents").join("skills")).unwrap();
        central_repo::set_runtime_home_dir_override(Some(fake_home.clone()));
        central_repo::set_runtime_base_dir_override(Some(base.clone()));
        central_repo::set_runtime_skills_dir_override(Some(skills.clone()));

        let store = SkillStore::new(&base.join("skills.db")).unwrap();

        let seed_skill = |id: &str, slug: &str, fm_name: &str, desc: &str| {
            let dir = skills.join(slug);
            fs::create_dir_all(&dir).unwrap();
            fs::write(
                dir.join("SKILL.md"),
                format!("---\nname: {fm_name}\ndescription: {desc}\n---\n# {slug}\n"),
            )
            .unwrap();
            let hash = app_lib::core::content_hash::hash_directory(&dir).unwrap();
            store
                .insert_skill(&SkillRecord {
                    id: id.to_string(),
                    name: slug.to_string(),
                    description: Some(desc.to_string()),
                    source_type: "local".to_string(),
                    source_ref: None,
                    source_ref_resolved: None,
                    source_subpath: None,
                    source_branch: None,
                    source_revision: None,
                    remote_revision: None,
                    central_path: dir.to_string_lossy().to_string(),
                    content_hash: Some(hash),
                    enabled: true,
                    created_at: 10,
                    updated_at: 10,
                    status: "ok".to_string(),
                    update_status: "local_only".to_string(),
                    last_checked_at: None,
                    last_check_error: None,
                })
                .unwrap();
        };

        seed_skill("sk-clean", "clean-skill", "clean-skill", "clean desc");
        seed_skill("sk-handoff-1", "handoff", "handoff", "primary handoff");
        seed_skill("sk-handoff-2", "handoff-2", "handoff", "secondary handoff");

        // ── A. skills deploy/undeploy --target (unseeded shared, Hermes profile, project, intra-batch identity warnings) ──

        // A1. Unseeded `shared:user_agents` dry-run must leave deployment_targets unseeded and disk untouched.
        assert!(store
            .get_deployment_target(SHARED_USER_AGENTS_TARGET_ID)
            .unwrap()
            .is_none());
        let dry_shared = run_skill_target_deployment(
            &store,
            &["handoff".to_string(), "handoff-2".to_string()],
            &[],
            &["shared".to_string()],
            TargetDeployOptions {
                dry_run: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(dry_shared.ok && dry_shared.dry_run);
        assert_eq!(dry_shared.targets, vec![SHARED_USER_AGENTS_TARGET_ID]);
        assert!(
            dry_shared
                .identity_warnings
                .iter()
                .any(|w| w.frontmatter_name == "handoff"),
            "dry-run batch deploy must report intra-batch frontmatter name collision: {:?}",
            dry_shared.identity_warnings
        );
        assert!(
            store
                .get_deployment_target(SHARED_USER_AGENTS_TARGET_ID)
                .unwrap()
                .is_none(),
            "dry-run deploy to unseeded shared target must NOT seed DB row"
        );
        assert!(!fake_home.join(".agents/skills/handoff").exists());

        // A2. Live deploy to `shared` auto-seeds `shared:user_agents`, writes both skills, and emits identity warnings.
        let live_shared = run_skill_target_deployment(
            &store,
            &["handoff".to_string(), "handoff-2".to_string()],
            &[],
            &["shared".to_string()],
            TargetDeployOptions::default(),
        )
        .unwrap();
        assert!(live_shared.ok && !live_shared.dry_run && live_shared.changed_count == 2);
        assert!(live_shared
            .identity_warnings
            .iter()
            .any(|w| w.frontmatter_name == "handoff"));
        assert!(store
            .get_deployment_target(SHARED_USER_AGENTS_TARGET_ID)
            .unwrap()
            .is_some());
        assert!(fake_home.join(".agents/skills/handoff/SKILL.md").exists());
        assert!(fake_home.join(".agents/skills/handoff-2/SKILL.md").exists());

        // A3. Undeploy from `shared` dry-run -> live.
        let dry_un = run_skill_target_undeploy(
            &store,
            &["handoff-2".to_string()],
            &[],
            &["shared:user_agents".to_string()],
            TargetUndeployOptions {
                dry_run: true,
                allow_discard_unpushed_copy_edits: false,
            },
        )
        .unwrap();
        assert!(dry_un.ok && dry_un.changed_count == 1);
        assert!(fake_home.join(".agents/skills/handoff-2/SKILL.md").exists());

        let live_un = run_skill_target_undeploy(
            &store,
            &["handoff-2".to_string()],
            &[],
            &["shared:user_agents".to_string()],
            TargetUndeployOptions::default(),
        )
        .unwrap();
        assert!(live_un.ok && live_un.changed_count == 1);
        assert!(!fake_home.join(".agents/skills/handoff-2").exists());

        // A4. Hermes profile instance target with `--category` and `--mode copy`.
        let hermes_profile_dir = root.join("hermes-work-skills");
        fs::create_dir_all(&hermes_profile_dir).unwrap();
        inbox_cmd::register_agent_instance_target_internal(
            &store,
            "hermes",
            "profile:work",
            "Hermes Work",
            &hermes_profile_dir.to_string_lossy(),
            true,
            Some("copy".to_string()),
        )
        .unwrap();
        let hermes_deploy = run_skill_target_deployment(
            &store,
            &["clean-skill".to_string()],
            &[],
            &["profile:work".to_string()],
            TargetDeployOptions {
                category_rel_dir: Some("mlops".to_string()),
                mode_override: Some("copy".to_string()),
                dry_run: false,
                force_overwrite_diverged: false,
            },
        )
        .unwrap();
        assert!(hermes_deploy.ok && hermes_deploy.changed_count == 1);
        assert!(hermes_profile_dir
            .join("mlops")
            .join("clean-skill")
            .join("SKILL.md")
            .exists());
        let hermes_un = run_skill_target_undeploy(
            &store,
            &["clean-skill".to_string()],
            &[],
            &["instance:hermes:profile:work".to_string()],
            TargetUndeployOptions::default(),
        )
        .unwrap();
        assert!(hermes_un.ok && hermes_un.changed_count == 1);
        assert!(!hermes_profile_dir.join("mlops/clean-skill").exists());

        // A5. Project target deploy & undeploy via `--target`.
        let proj_dir = root.join("DemoProject");
        fs::create_dir_all(proj_dir.join(".claude").join("skills")).unwrap();
        let proj =
            project_cmd::add_project_internal(&store, proj_dir.to_string_lossy().to_string())
                .unwrap();
        let proj_target_id = format!("project:{}:claude_code", proj.id);
        store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: proj_target_id.clone(),
                kind: TargetKind::ProjectDir,
                agent_key: "claude_code".to_string(),
                instance_key: Some(".claude/skills".to_string()),
                project_id: Some(proj.id.clone()),
                display_name: "DemoProject · Claude Code".to_string(),
                skills_dir: proj_dir.join(".claude/skills").to_string_lossy().to_string(),
                disabled_dir: None,
                recursive_scan: false,
                sync_mode_override: Some("copy".to_string()),
                auto_link_identical: false,
                discovery_source: "project_scan".to_string(),
                enabled: true,
                hidden: false,
                created_at: 10,
                updated_at: 10,
            })
            .unwrap();
        let proj_dep = run_skill_target_deployment(
            &store,
            &["clean-skill".to_string()],
            &[],
            &[proj_target_id.clone()],
            TargetDeployOptions::default(),
        )
        .unwrap();
        assert!(proj_dep.ok && proj_dep.changed_count == 1);
        assert!(proj_dir.join(".claude/skills/clean-skill/SKILL.md").exists());
        let proj_un = run_skill_target_undeploy(
            &store,
            &["clean-skill".to_string()],
            &[],
            &[proj_target_id],
            TargetUndeployOptions::default(),
        )
        .unwrap();
        assert!(proj_un.ok && proj_un.changed_count == 1);

        // A6. Reject target-only flags when `--target` is omitted.
        let bad_flag_err = run_skills(
            SkillsArgs {
                command: SkillsCommand::Deploy {
                    references: vec!["clean-skill".to_string()],
                    agents: vec!["claude_code".to_string()],
                    targets: vec![],
                    category: Some("mlops".to_string()),
                    mode: None,
                    force_overwrite_diverged: false,
                    dry_run: true,
                },
            },
            &store,
            true,
        )
        .unwrap_err();
        assert!(bad_flag_err.to_string().contains("require `--target`"));

        // ── B. targets effective-load (single/all, --project, --no-vendor-tiers, --only-issues, --include-hidden) ──

        // Place a shadowed duplicate of `handoff` inside `~/.gemini/skills/handoff`
        // (remember `~/.agents/skills/handoff` already exists and outranks `~/.gemini/skills` on `gemini_cli`).
        let gemini_shadow = fake_home.join(".gemini/skills/handoff");
        fs::create_dir_all(&gemini_shadow).unwrap();
        fs::write(
            gemini_shadow.join("SKILL.md"),
            "---\nname: handoff\ndescription: shadowed copy\n---\n# shadowed\n",
        )
        .unwrap();

        // Single surface + case-insensitive project name + `--only-issues` + `--no-vendor-tiers`.
        let eff_reports = effective_load_cli::evaluate_effective_load_reports(
            &effective_load_cli::EffectiveLoadArgs {
                surface_id: Some("GEMINI_CLI".to_string()),
                project: Some("demoproject".to_string()),
                no_vendor_tiers: true,
                only_issues: true,
                include_hidden: false,
            },
            &store,
        )
        .unwrap();
        assert_eq!(eff_reports.len(), 1);
        let rep = &eff_reports[0];
        assert_eq!(rep.surface_id, "gemini_cli");
        assert_eq!(rep.project_id.as_deref(), Some(proj.id.as_str()));
        assert!(!rep.include_vendor_tiers);
        assert_eq!(rep.counts.active_visible, 1);
        assert_eq!(rep.counts.shadowed, 1);
        assert_eq!(rep.entries.len(), 1, "--only-issues should keep only issue entries");
        assert_eq!(
            rep.entries[0].status,
            app_lib::core::effective_load::EffectiveEntryStatus::Shadowed
        );
        let plain_eff = effective_load_cli::render_effective_load_plain(&eff_reports, true);
        assert!(plain_eff.contains("Gemini CLI (gemini_cli)"));
        assert!(plain_eff.contains("+ Project DemoProject"));
        assert!(plain_eff.contains("SHADOWED"));
        assert!(plain_eff.contains("Precedence roots:"));

        // Unmatched `--project` fails cleanly with `ErrorKind::NotFound`.
        let missing_proj = effective_load_cli::resolve_project_ref_for_effective_load(
            &store,
            "does-not-exist",
        )
        .unwrap_err();
        assert_eq!(
            missing_proj.downcast_ref::<AppError>().map(|e| &e.kind),
            Some(&app_lib::core::error::ErrorKind::NotFound),
            "missing project must fail with ErrorKind::NotFound"
        );

        // Hide `antigravity_ide` via override and verify `--include-hidden`.
        let mut overrides = app_lib::core::agent_surfaces::SurfaceOverridesMap::new();
        overrides.insert(
            "antigravity_ide".to_string(),
            app_lib::core::agent_surfaces::SurfaceOverrideConfig {
                hidden: Some(true),
                ceiling_tokens_override: None,
                extra_read_roots: Vec::new(),
            },
        );
        app_lib::commands::effective_load::save_surface_readset_overrides_internal(
            &store, &overrides,
        )
        .unwrap();
        let all_visible = effective_load_cli::evaluate_effective_load_reports(
            &effective_load_cli::EffectiveLoadArgs {
                surface_id: None,
                project: None,
                no_vendor_tiers: false,
                only_issues: false,
                include_hidden: false,
            },
            &store,
        )
        .unwrap();
        assert!(!all_visible
            .iter()
            .any(|r| r.surface_id == "antigravity_ide"));
        let all_with_hidden = effective_load_cli::evaluate_effective_load_reports(
            &effective_load_cli::EffectiveLoadArgs {
                surface_id: None,
                project: None,
                no_vendor_tiers: false,
                only_issues: false,
                include_hidden: true,
            },
            &store,
        )
        .unwrap();
        assert!(all_with_hidden
            .iter()
            .any(|r| r.surface_id == "antigravity_ide"));

        // ── C. targets discover (default Hermes-only does NOT touch WSL; `--wsl` dry-run vs live) ──

        let wsl_called = std::sync::atomic::AtomicBool::new(false);
        let default_discover = execute_targets_discover(&store, false, false, true, |_, _| {
            wsl_called.store(true, std::sync::atomic::Ordering::SeqCst);
            unreachable!("default targets discover must NEVER invoke WSL discovery")
        })
        .unwrap();
        assert!(default_discover.checked_hermes);
        assert!(!default_discover.checked_wsl);
        assert!(!wsl_called.load(std::sync::atomic::Ordering::SeqCst));
        assert!(default_discover.wsl.is_none());

        // Verify injected WSL provider dry-run -> live registration cleanly via `execute_targets_discover`.
        let wsl_sim = root.join("wsl-cli-sim");
        fs::create_dir_all(wsl_sim.join("openclaw/home/dev/.codex/skills")).unwrap();
        let wsl_dry_report = execute_targets_discover(&store, false, true, true, |s, dry| {
            app_lib::core::wsl_discovery::discover_wsl_targets_with_provider(
                s,
                &["openclaw".to_string()],
                |d| wsl_sim.join(d),
                app_lib::core::wsl_discovery::WslDiscoveryOptions { dry_run: dry },
            )
            .map_err(map_app_err)
        })
        .unwrap();
        assert!(!wsl_dry_report.checked_hermes);
        assert!(wsl_dry_report.checked_wsl);
        let wsl_dry = wsl_dry_report.wsl.unwrap();
        assert_eq!(wsl_dry.discovered.len(), 1);
        assert_eq!(wsl_dry.discovered[0].status, "would_create");
        assert!(store
            .get_deployment_target(&wsl_dry.discovered[0].target.id)
            .unwrap()
            .is_none());

        let wsl_live_report = execute_targets_discover(&store, true, true, false, |s, dry| {
            app_lib::core::wsl_discovery::discover_wsl_targets_with_provider(
                s,
                &["openclaw".to_string()],
                |d| wsl_sim.join(d),
                app_lib::core::wsl_discovery::WslDiscoveryOptions { dry_run: dry },
            )
            .map_err(map_app_err)
        })
        .unwrap();
        assert!(wsl_live_report.checked_hermes && wsl_live_report.checked_wsl);
        let wsl_live = wsl_live_report.wsl.unwrap();
        assert_eq!(wsl_live.discovered[0].status, "created");
        assert!(store
            .get_deployment_target(&wsl_live.discovered[0].target.id)
            .unwrap()
            .is_some());

        // ── D. targets reconcile & targets clean-broken & skills status pointer_issues / identity_warnings ──

        // Create a managed global:claude_code deployment for `orca-cli`, then re-point it to `~/.agents/skills/orca-cli`.
        seed_skill("sk-orca", "orca-cli", "orca-cli", "orca cli");
        let orca_agents_dir = fake_home.join(".agents/skills/orca-cli");
        fs::create_dir_all(&orca_agents_dir).unwrap();
        fs::write(
            orca_agents_dir.join("SKILL.md"),
            "---\nname: orca-cli\ndescription: external orca\n---\n# orca\n",
        )
        .unwrap();
        let claude_skills_dir = fake_home.join(".claude/skills");
        let claude_orca_link = claude_skills_dir.join("orca-cli");
        create_test_dir_link(&orca_agents_dir, &claude_orca_link);

        store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: "global:claude_code".to_string(),
                kind: TargetKind::GlobalAgent,
                agent_key: "claude_code".to_string(),
                instance_key: None,
                project_id: None,
                display_name: "Claude Code".to_string(),
                skills_dir: claude_skills_dir.to_string_lossy().to_string(),
                disabled_dir: None,
                recursive_scan: false,
                sync_mode_override: None,
                auto_link_identical: false,
                discovery_source: "builtin".to_string(),
                enabled: true,
                hidden: false,
                created_at: 10,
                updated_at: 10,
            })
            .unwrap();
        store
            .upsert_deployment(&DeploymentRecord {
                id: "dep-orca-claude".to_string(),
                skill_id: "sk-orca".to_string(),
                target_id: "global:claude_code".to_string(),
                relative_path: "orca-cli".to_string(),
                target_path: claude_orca_link.to_string_lossy().to_string(),
                mode: "symlink".to_string(),
                enabled: true,
                status: "ok".to_string(),
                synced_at: Some(10),
                source_hash: None,
                last_error: None,
                deployed_tree_oid: None,
            })
            .unwrap();

        // D1. `targets reconcile --dry-run` keeps DB status `ok`; live flips to `foreign_replaced`.
        let rec_dry = inbox_cmd::reconcile_global_deployment_pointers_internal(
            &store,
            Some("global:claude_code"),
            true,
        )
        .unwrap();
        assert_eq!(rec_dry.foreign_replaced_count, 1);
        assert_eq!(
            store.get_deployment("dep-orca-claude").unwrap().unwrap().status,
            "ok"
        );

        run_targets(
            TargetsArgs {
                command: TargetsCommand::Reconcile {
                    target: Some("global:claude_code".to_string()),
                    dry_run: false,
                },
            },
            &store,
            true,
        )
        .unwrap();
        assert_eq!(
            store.get_deployment("dep-orca-claude").unwrap().unwrap().status,
            "foreign_replaced"
        );

        // D2. `skills status` surfaces `pointer_issues` on `orca-cli`, `identity_warnings` on `handoff-2`, and omits both on `clean-skill`.
        let orca_status = skill_status(&store, "orca-cli").unwrap();
        assert_eq!(orca_status.pointer_issues.len(), 1);
        assert_eq!(
            orca_status.pointer_issues[0].observed_status,
            "foreign_replaced"
        );
        assert!(orca_status.pointer_issues[0].actual_link_target.is_some());

        let handoff2_status = skill_status(&store, "handoff-2").unwrap();
        assert!(handoff2_status
            .identity_warnings
            .iter()
            .any(|w| w.kind == "slug_name_mismatch"));
        assert!(handoff2_status
            .identity_warnings
            .iter()
            .any(|w| w.kind == "duplicate_frontmatter_name"));

        let clean_status_json = serde_json::to_value(skill_status(&store, "clean-skill").unwrap()).unwrap();
        assert!(clean_status_json.get("identity_warnings").is_none());
        assert!(clean_status_json.get("pointer_issues").is_none());

        // D3. `skills identity` & `--collisions-only`.
        let full_id_audit =
            target_deploy_cmd::audit_library_skill_identity_internal(&store).unwrap();
        assert_eq!(full_id_audit.duplicate_frontmatter_groups.len(), 1);
        assert_eq!(full_id_audit.slug_name_mismatches.len(), 1);
        let plain_id = identity_cli::render_identity_plain(&full_id_audit, false);
        assert!(plain_id.contains("Duplicate frontmatter names (1 group(s)):"));
        assert!(plain_id.contains("Slug/frontmatter mismatches (1):"));
        let plain_coll_only = identity_cli::render_identity_plain(&full_id_audit, true);
        assert!(plain_coll_only.contains("Duplicate frontmatter names"));
        assert!(!plain_coll_only.contains("Slug/frontmatter mismatches"));
        identity_cli::run_skills_identity(
            identity_cli::IdentityArgs {
                collisions_only: true,
            },
            &store,
            true,
        )
        .unwrap();

        // D4. `targets clean-broken` dry-run -> live on dangling link, and refuses valid link.
        let dangling_target = root.join("vanished-skill-dir");
        fs::create_dir_all(&dangling_target).unwrap();
        let broken_link = claude_skills_dir.join("dangling-skill");
        create_test_dir_link(&dangling_target, &broken_link);
        fs::remove_dir_all(&dangling_target).unwrap();

        inbox_cmd::scan_deployment_target_internal(&store, "global:claude_code").unwrap();
        let broken_entry = store
            .list_target_entries(Some("global:claude_code"))
            .unwrap()
            .into_iter()
            .find(|e| {
                e.relative_path == "dangling-skill"
                    && e.ownership_class == OwnershipClass::BrokenLink
            })
            .expect("scan must record dangling link as BrokenLink");

        run_targets(
            TargetsArgs {
                command: TargetsCommand::CleanBroken {
                    entry_id: broken_entry.id.clone(),
                    dry_run: true,
                },
            },
            &store,
            true,
        )
        .unwrap();
        assert!(fs::symlink_metadata(&broken_link).is_ok());

        run_targets(
            TargetsArgs {
                command: TargetsCommand::CleanBroken {
                    entry_id: broken_entry.id.clone(),
                    dry_run: false,
                },
            },
            &store,
            true,
        )
        .unwrap();
        assert!(fs::symlink_metadata(&broken_link).is_err());

        // Refusing a valid (non-dangling) link even if recorded as BrokenLink.
        let valid_target = root.join("still-alive-dir");
        fs::create_dir_all(&valid_target).unwrap();
        let valid_link = claude_skills_dir.join("valid-link");
        create_test_dir_link(&valid_target, &valid_link);
        let stale_broken_entry = app_lib::core::target_registry::TargetEntryRecord {
            id: "entry-valid-refuse".to_string(),
            target_id: "global:claude_code".to_string(),
            relative_path: "valid-link".to_string(),
            found_path: valid_link.to_string_lossy().to_string(),
            frontmatter_name: None,
            fingerprint: None,
            ownership_class: OwnershipClass::BrokenLink,
            matched_skill_id: None,
            user_disposition: UserDisposition::Inbox,
            owner_hint: Some("broken_link".to_string()),
            link_target: Some(valid_target.to_string_lossy().to_string()),
            first_seen_at: 10,
            last_seen_at: 10,
        };
        store.upsert_target_entry(&stale_broken_entry).unwrap();
        let refuse_valid = run_targets(
            TargetsArgs {
                command: TargetsCommand::CleanBroken {
                    entry_id: stale_broken_entry.id,
                    dry_run: false,
                },
            },
            &store,
            true,
        );
        assert!(
            refuse_valid.is_err(),
            "targets clean-broken must refuse a live non-dangling link"
        );
        assert!(fs::symlink_metadata(&valid_link).is_ok());

        // ── E. Zero-footprint proof on seeded OS-read-only unmigrated v10 `skills-manager.db` & absent root ──

        struct ReadOnlyFileGuard {
            path: PathBuf,
        }
        impl ReadOnlyFileGuard {
            fn lock(path: &Path) -> Self {
                let mut perms = fs::metadata(path).unwrap().permissions();
                perms.set_readonly(true);
                fs::set_permissions(path, perms).unwrap();
                Self {
                    path: path.to_path_buf(),
                }
            }
        }
        impl Drop for ReadOnlyFileGuard {
            fn drop(&mut self) {
                if let Ok(meta) = fs::metadata(&self.path) {
                    let mut perms = meta.permissions();
                    perms.set_readonly(false);
                    let _ = fs::set_permissions(&self.path, perms);
                }
            }
        }

        // Verify `health` (JSON + plain text) against the v11 scratch library opened
        // strictly read-only (`PRAGMA query_only = ON`) produces zero write attempts
        // and zero false `inspection_incomplete` warnings when local targets are healthy.
        {
            let v11_ro_store = SkillStore::open_read_only(&base.join("skills.db")).unwrap();
            let v11_health_json = crate::health_cli::run(&v11_ro_store, false, true).unwrap();
            let v11_health_plain = crate::health_cli::run(&v11_ro_store, false, false).unwrap();
            assert!(
                !v11_health_json
                    .report
                    .deployment_integrity
                    .inspection_incomplete,
                "healthy v11 read-only health --json must not flag inspection_incomplete: {:?}",
                v11_health_json
                    .report
                    .deployment_integrity
                    .inspection_warnings
            );
            assert!(
                v11_health_json
                    .report
                    .deployment_integrity
                    .inspection_warnings
                    .is_empty()
            );
            assert!(!v11_health_plain.output.contains("Inspection warnings"));
        }

        // Verify passive `health` routes through the read-only CLI opener while
        // `health --check` (which records source check timestamps) stays writable.
        assert!(crate::uses_read_only_cli_store(
            &Cli::try_parse_from(["skills-manager-cli", "health"])
                .unwrap()
                .command
        ));
        assert!(!crate::uses_read_only_cli_store(
            &Cli::try_parse_from(["skills-manager-cli", "health", "--check"])
                .unwrap()
                .command
        ));

        drop(store);
        let v10_skills_root = root.join("v10-external-skills");
        fs::create_dir_all(&v10_skills_root).unwrap();
        let v10_canon = dunce::canonicalize(&v10_skills_root).unwrap();
        let v10_base = central_repo::external_base_dir(&v10_canon);
        fs::create_dir_all(&v10_base).unwrap();
        let v10_db_path = v10_base.join("skills-manager.db");

        // Seed two skills with a duplicate frontmatter name collision, a deployment,
        // a target_entries row, and a discovered_skills row before downgrading to v10.
        let v10_dup_a = v10_canon.join("dup-a");
        let v10_dup_b = v10_canon.join("dup-b");
        fs::create_dir_all(&v10_dup_a).unwrap();
        fs::create_dir_all(&v10_dup_b).unwrap();
        fs::write(
            v10_dup_a.join("SKILL.md"),
            "---\nname: shared-v10-name\ndescription: First seeded v10 skill\n---\n# dup-a\n",
        )
        .unwrap();
        fs::write(
            v10_dup_b.join("SKILL.md"),
            "---\nname: shared-v10-name\ndescription: Second seeded v10 skill\n---\n# dup-b\n",
        )
        .unwrap();
        let v10_gemini_dir = fake_home.join(".gemini").join("skills");
        fs::create_dir_all(&v10_gemini_dir).unwrap();
        let v10_deployed_path = v10_gemini_dir.join("dup-a");
        create_test_dir_link(&v10_dup_a, &v10_deployed_path);

        {
            let init = SkillStore::new(&v10_db_path).unwrap();
            for (sid, sname, spath) in [
                ("sk-v10-a", "dup-a", &v10_dup_a),
                ("sk-v10-b", "dup-b", &v10_dup_b),
            ] {
                init.insert_skill(&app_lib::core::skill_store::SkillRecord {
                    id: sid.to_string(),
                    name: sname.to_string(),
                    description: Some("v10 seeded".to_string()),
                    source_type: "local".to_string(),
                    source_ref: Some(spath.to_string_lossy().to_string()),
                    source_ref_resolved: None,
                    source_subpath: None,
                    source_branch: None,
                    source_revision: None,
                    remote_revision: None,
                    central_path: spath.to_string_lossy().to_string(),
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
            init.upsert_deployment_target(&DeploymentTargetRecord {
                id: "global:gemini_cli".to_string(),
                kind: TargetKind::GlobalAgent,
                agent_key: "gemini_cli".to_string(),
                instance_key: None,
                display_name: "Gemini CLI".to_string(),
                project_id: None,
                skills_dir: v10_gemini_dir.to_string_lossy().to_string(),
                disabled_dir: None,
                sync_mode_override: Some("symlink".to_string()),
                recursive_scan: false,
                auto_link_identical: false,
                enabled: true,
                hidden: false,
                discovery_source: "manual".to_string(),
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();
            init.upsert_deployment(&app_lib::core::target_registry::DeploymentRecord {
                id: "dep-v10-a".to_string(),
                skill_id: "sk-v10-a".to_string(),
                target_id: "global:gemini_cli".to_string(),
                relative_path: "dup-a".to_string(),
                target_path: v10_deployed_path.to_string_lossy().to_string(),
                mode: "symlink".to_string(),
                enabled: true,
                status: "ok".to_string(),
                last_error: None,
                source_hash: None,
                deployed_tree_oid: None,
                synced_at: Some(1),
            })
            .unwrap();
            init.upsert_target_entry(&app_lib::core::target_registry::TargetEntryRecord {
                id: "te-v10-1".to_string(),
                target_id: "global:gemini_cli".to_string(),
                relative_path: "unmanaged-v10".to_string(),
                found_path: v10_gemini_dir
                    .join("unmanaged-v10")
                    .to_string_lossy()
                    .to_string(),
                frontmatter_name: Some("unmanaged-v10".to_string()),
                fingerprint: None,
                ownership_class: OwnershipClass::AgentAuthored,
                matched_skill_id: None,
                user_disposition: UserDisposition::Inbox,
                owner_hint: None,
                link_target: None,
                first_seen_at: 1,
                last_seen_at: 1,
            })
            .unwrap();
        }
        // Downgrade DB explicitly to unmigrated v10 (no `owner_hint`/`link_target`,
        // seeded `discovered_skills` row preserved, journal_mode=DELETE).
        {
            let conn = rusqlite::Connection::open(&v10_db_path).unwrap();
            conn.execute_batch(
                "INSERT INTO discovered_skills (id, tool, found_path, name_guess, fingerprint, found_at, imported_skill_id)
                 VALUES ('disc-v10-1', 'gemini_cli', '/tmp/disc-v10', 'disc-v10', NULL, 1, NULL);
                 PRAGMA wal_checkpoint(TRUNCATE);
                 PRAGMA journal_mode = DELETE;
                 ALTER TABLE target_entries DROP COLUMN owner_hint;
                 ALTER TABLE target_entries DROP COLUMN link_target;
                 PRAGMA user_version = 10;",
            )
            .unwrap();
        }
        let _ = fs::remove_file(v10_base.join("skills-manager.db-wal"));
        let _ = fs::remove_file(v10_base.join("skills-manager.db-shm"));

        let v10_bytes_before = fs::read(&v10_db_path).unwrap();
        let v10_entries_before: Vec<String> = {
            let mut names: Vec<String> = fs::read_dir(&v10_base)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
                .collect();
            names.sort();
            names
        };

        // Mark `skills-manager.db` OS read-only so any write attempt fails immediately.
        let _ro_guard = ReadOnlyFileGuard::lock(&v10_db_path);

        // Verify the read-only CLI opener genuinely loads our seeded v10 skills & collision!
        {
            let ro_store =
                app_lib::core::app_state::initialize_cli_store_dry_run(Some(&v10_skills_root))
                    .unwrap();
            let id_report =
                target_deploy_cmd::audit_library_skill_identity_internal(&ro_store).unwrap();
            assert!(
                id_report
                    .duplicate_frontmatter_groups
                    .iter()
                    .any(|g| g.frontmatter_name == "shared-v10-name" && g.members.len() == 2),
                "read-only v10 opener must read seeded skills-manager.db collision group"
            );
            let el_report =
                app_lib::commands::effective_load::evaluate_effective_load_surface_internal(
                    &ro_store,
                    "gemini_cli",
                    None,
                    true,
                )
                .unwrap();
            assert!(
                el_report
                    .entries
                    .iter()
                    .any(|e| e.deployment_id.as_deref() == Some("dep-v10-a")),
                "read-only v10 effective-load must observe seeded deployment"
            );
            let v10_health_json = crate::health_cli::run(&ro_store, false, true).unwrap();
            let v10_health_plain = crate::health_cli::run(&ro_store, false, false).unwrap();
            let v10_di = &v10_health_json.report.deployment_integrity;
            assert!(
                !v10_di.inspection_incomplete && v10_di.inspection_warnings.is_empty(),
                "healthy v10 read-only health must not flag inspection_incomplete: {:?}",
                v10_di.inspection_warnings
            );
            assert_eq!(v10_di.identity_collision_count, 1);
            assert_eq!(v10_di.slug_mismatch_count, 2);
            assert_eq!(v10_di.broken_link_count, 0);
            assert_eq!(v10_di.foreign_replaced_count, 0);
            assert_eq!(v10_di.missing_deployment_count, 0);
            assert!(v10_health_json.output.contains("shared-v10-name"));
            assert!(v10_health_plain.output.contains("shared-v10-name"));
        }

        // Exercise ALL FIVE passive verbs through the real CLI dispatcher (`run`).
        // `skills status dup-a` and `skills show dup-a` will FAIL if `skills-manager.db`
        // were not actually opened and read!
        for argv in [
            vec![
                "skills-manager-cli",
                "--json",
                "--skills-root",
                v10_skills_root.to_str().unwrap(),
                "targets",
                "effective-load",
                "gemini_cli",
            ],
            vec![
                "skills-manager-cli",
                "--json",
                "--skills-root",
                v10_skills_root.to_str().unwrap(),
                "skills",
                "identity",
            ],
            vec![
                "skills-manager-cli",
                "--json",
                "--skills-root",
                v10_skills_root.to_str().unwrap(),
                "skills",
                "status",
                "dup-a",
            ],
            vec![
                "skills-manager-cli",
                "--json",
                "--skills-root",
                v10_skills_root.to_str().unwrap(),
                "skills",
                "show",
                "dup-a",
            ],
            vec![
                "skills-manager-cli",
                "--json",
                "--skills-root",
                v10_skills_root.to_str().unwrap(),
                "health",
            ],
        ] {
            let parsed = Cli::try_parse_from(argv).unwrap();
            run(parsed).unwrap();
        }

        assert!(
            fs::metadata(&v10_db_path).unwrap().permissions().readonly(),
            "skills-manager.db must remain OS read-only"
        );
        let v10_bytes_after = fs::read(&v10_db_path).unwrap();
        let v10_entries_after: Vec<String> = {
            let mut names: Vec<String> = fs::read_dir(&v10_base)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
                .collect();
            names.sort();
            names
        };
        assert_eq!(
            v10_entries_after, v10_entries_before,
            "passive CLI verbs must leave ZERO new sidecars in v10 DB dir"
        );
        assert_eq!(
            v10_bytes_after, v10_bytes_before,
            "passive CLI verbs must leave unmigrated v10 skills-manager.db bytes 100% unchanged"
        );
        let check_conn = rusqlite::Connection::open_with_flags(
            &v10_db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let version: i64 = check_conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, 10, "unmigrated v10 DB must remain at user_version 10");
        let disc_count: i64 = check_conn
            .query_row(
                "SELECT COUNT(*) FROM discovered_skills WHERE id = 'disc-v10-1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(disc_count, 1, "discovered_skills row must be preserved untouched");
        drop(check_conn);
        drop(_ro_guard);

        // ── F. Passive CLI commands against a non-existent `--skills-root` never create it ──

        let absent_skills_root = root.join("never-created-skills-root");
        let absent_base = central_repo::external_base_dir(&absent_skills_root);
        assert!(!absent_skills_root.exists());
        assert!(!absent_base.exists());

        for argv in [
            vec![
                "skills-manager-cli",
                "--json",
                "--skills-root",
                absent_skills_root.to_str().unwrap(),
                "targets",
                "effective-load",
                "gemini_cli",
            ],
            vec![
                "skills-manager-cli",
                "--json",
                "--skills-root",
                absent_skills_root.to_str().unwrap(),
                "skills",
                "identity",
            ],
            vec![
                "skills-manager-cli",
                "--json",
                "--skills-root",
                absent_skills_root.to_str().unwrap(),
                "health",
            ],
        ] {
            let parsed = Cli::try_parse_from(argv).unwrap();
            run(parsed).unwrap();
        }
        for argv in [
            vec![
                "skills-manager-cli",
                "--json",
                "--skills-root",
                absent_skills_root.to_str().unwrap(),
                "skills",
                "status",
                "missing-skill",
            ],
            vec![
                "skills-manager-cli",
                "--json",
                "--skills-root",
                absent_skills_root.to_str().unwrap(),
                "skills",
                "show",
                "missing-skill",
            ],
        ] {
            let parsed = Cli::try_parse_from(argv).unwrap();
            assert!(run(parsed).is_err());
        }
        assert!(
            !absent_skills_root.exists(),
            "passive CLI commands must NEVER create an absent --skills-root directory"
        );
        assert!(
            !absent_base.exists(),
            "passive CLI commands must NEVER create an absent external base dir"
        );
    }

    struct R1RuntimeOverrideGuard;

    impl R1RuntimeOverrideGuard {
        fn install(root: &Path, home_dir: &Path) -> Self {
            let base = root.join("base");
            let skills = root.join("skills");
            fs::create_dir_all(&base).unwrap();
            fs::create_dir_all(&skills).unwrap();
            central_repo::set_runtime_home_dir_override(Some(home_dir.to_path_buf()));
            central_repo::set_runtime_base_dir_override(Some(base));
            central_repo::set_runtime_skills_dir_override(Some(skills));
            Self
        }
    }

    impl Drop for R1RuntimeOverrideGuard {
        fn drop(&mut self) {
            central_repo::set_runtime_skills_dir_override(None);
            central_repo::set_runtime_base_dir_override(None);
            central_repo::set_runtime_home_dir_override(None);
        }
    }

    // Share the binary-wide runtime override mutex so all in-process CLI tests
    // serialize safely under single-process `cargo test --bin` (`AGY-W9-W2-8`).
    use crate::CLI_RUNTIME_OVERRIDE_LOCK as R1_CLI_TEST_LOCK;

    #[test]
    fn r1_codex7_targets_discover_local_only_skips_configured_wsl_and_over_budget_hermes_roots() {
        let _lock = R1_CLI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::TempDir::new().unwrap();
        let home_dir = tmp.path().join("home");
        fs::create_dir_all(&home_dir).unwrap();
        let _runtime = R1RuntimeOverrideGuard::install(tmp.path(), &home_dir);

        let store = SkillStore::new(&tmp.path().join("discover-local-only.db")).unwrap();

        // 1. Configured WSL UNC Hermes root: default `targets discover` (without `--wsl`)
        //    must skip it cleanly and never invoke the WSL provider.
        store
            .set_setting(
                "custom_tool_paths",
                &serde_json::json!({
                    "hermes": r"\\wsl.localhost\Ubuntu-24.04\home\alice\.hermes\skills"
                })
                .to_string(),
            )
            .unwrap();

        let mut wsl_called = false;
        let report_wsl_cfg = execute_targets_discover(&store, false, false, true, |_, _| {
            wsl_called = true;
            unreachable!("--wsl not passed")
        })
        .unwrap();
        assert!(!wsl_called);
        assert!(report_wsl_cfg.checked_hermes);
        assert!(!report_wsl_cfg.checked_wsl);
        assert_eq!(report_wsl_cfg.hermes_profiles.as_deref(), Some(&[][..]));
        assert!(
            report_wsl_cfg
                .hermes_skipped_reason
                .as_deref()
                .is_some_and(|r| r.contains("WSL")),
            "expected WSL skip reason, got: {:?}",
            report_wsl_cfg.hermes_skipped_reason
        );

        // 2. Local Hermes root whose path traverses an 18-hop symlink chain:
        //    local-only discovery skips it cleanly without erroring or looping.
        let hops_dir = tmp.path().join("hermes-hops");
        fs::create_dir_all(&hops_dir).unwrap();
        let mut prev = tmp.path().join("hermes-target-skills");
        fs::create_dir_all(&prev).unwrap();
        for idx in (1..=18).rev() {
            let link = hops_dir.join(format!("h-{idx:02}"));
            create_test_dir_link(&prev, &link);
            prev = link;
        }
        store
            .set_setting(
                "custom_tool_paths",
                &serde_json::json!({
                    "hermes": prev.to_string_lossy().to_string()
                })
                .to_string(),
            )
            .unwrap();

        let report_hops = execute_targets_discover(&store, false, false, false, |_, _| {
            unreachable!("--wsl not passed")
        })
        .unwrap();
        assert_eq!(report_hops.hermes_profiles.as_deref(), Some(&[][..]));
        assert!(
            report_hops
                .hermes_skipped_reason
                .as_deref()
                .is_some_and(|r| r.contains("hop limit")),
            "expected hop-limit skip reason, got: {:?}",
            report_hops.hermes_skipped_reason
        );
    }

    #[test]
    fn r1_codex15_skills_show_exposes_pointer_issues_on_foreign_replaced() {
        let _lock = R1_CLI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::TempDir::new().unwrap();
        let home_dir = tmp.path().join("home");
        fs::create_dir_all(&home_dir).unwrap();
        let _runtime = R1RuntimeOverrideGuard::install(tmp.path(), &home_dir);

        let store = SkillStore::new(&tmp.path().join("show-pointer-issues.db")).unwrap();
        let central = central_repo::skills_dir();
        let central_skill = central.join("alpha-ptr");
        fs::create_dir_all(&central_skill).unwrap();
        fs::write(
            central_skill.join("SKILL.md"),
            "---\nname: alpha-ptr\ndescription: Pointer issue test\n---\n# alpha-ptr\n",
        )
        .unwrap();
        store
            .insert_skill(&app_lib::core::skill_store::SkillRecord {
                id: "sk-ptr".to_string(),
                name: "alpha-ptr".to_string(),
                description: Some("Pointer issue test".to_string()),
                source_type: "local".to_string(),
                source_ref: Some(central_skill.to_string_lossy().to_string()),
                source_ref_resolved: None,
                source_subpath: None,
                source_branch: None,
                source_revision: None,
                remote_revision: None,
                central_path: central_skill.to_string_lossy().to_string(),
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

        let claude_skills = home_dir.join(".claude").join("skills");
        fs::create_dir_all(&claude_skills).unwrap();
        let foreign_src = tmp.path().join("foreign-alpha");
        fs::create_dir_all(&foreign_src).unwrap();
        fs::write(
            foreign_src.join("SKILL.md"),
            "---\nname: alpha-ptr\n---\n# foreign\n",
        )
        .unwrap();
        let deployed_link = claude_skills.join("alpha-ptr");
        create_test_dir_link(&foreign_src, &deployed_link);

        store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: "global:claude_code".to_string(),
                kind: TargetKind::GlobalAgent,
                agent_key: "claude_code".to_string(),
                instance_key: None,
                display_name: "Claude Code".to_string(),
                project_id: None,
                skills_dir: claude_skills.to_string_lossy().to_string(),
                disabled_dir: None,
                sync_mode_override: Some("symlink".to_string()),
                recursive_scan: false,
                auto_link_identical: false,
                enabled: true,
                hidden: false,
                discovery_source: "manual".to_string(),
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();
        store
            .upsert_deployment(&app_lib::core::target_registry::DeploymentRecord {
                id: "dep-ptr".to_string(),
                skill_id: "sk-ptr".to_string(),
                target_id: "global:claude_code".to_string(),
                relative_path: "alpha-ptr".to_string(),
                target_path: deployed_link.to_string_lossy().to_string(),
                mode: "symlink".to_string(),
                enabled: true,
                status: "ok".to_string(),
                last_error: None,
                source_hash: None,
                deployed_tree_oid: None,
                synced_at: Some(1),
            })
            .unwrap();

        let show_json = serde_json::to_value(show_skill(&store, "alpha-ptr").unwrap()).unwrap();
        let status_json = serde_json::to_value(skill_status(&store, "alpha-ptr").unwrap()).unwrap();
        let show_issues = show_json["pointer_issues"]
            .as_array()
            .expect("skills show JSON must include pointer_issues on foreign_replaced");
        let status_issues = status_json["pointer_issues"]
            .as_array()
            .expect("skills status JSON must include pointer_issues");
        assert_eq!(show_issues.len(), 1);
        assert_eq!(show_issues[0]["observed_status"], "foreign_replaced");
        assert_eq!(show_issues, status_issues);
    }

    #[test]
    fn r1_codex16_multi_target_deploy_preflight_dedup_and_partial_failure_receipts() {
        let _lock = R1_CLI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::TempDir::new().unwrap();
        let home_dir = tmp.path().join("home");
        fs::create_dir_all(&home_dir).unwrap();
        let _runtime = R1RuntimeOverrideGuard::install(tmp.path(), &home_dir);

        let store = SkillStore::new(&tmp.path().join("multi-target-deploy.db")).unwrap();
        let central = central_repo::skills_dir();
        let central_skill = central.join("multi-skill");
        fs::create_dir_all(&central_skill).unwrap();
        fs::write(
            central_skill.join("SKILL.md"),
            "---\nname: multi-skill\ndescription: Multi-target test\n---\n# multi-skill\n",
        )
        .unwrap();
        store
            .insert_skill(&app_lib::core::skill_store::SkillRecord {
                id: "sk-multi".to_string(),
                name: "multi-skill".to_string(),
                description: Some("Multi-target test".to_string()),
                source_type: "local".to_string(),
                source_ref: Some(central_skill.to_string_lossy().to_string()),
                source_ref_resolved: None,
                source_subpath: None,
                source_branch: None,
                source_revision: None,
                remote_revision: None,
                central_path: central_skill.to_string_lossy().to_string(),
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

        let claude_dir = home_dir.join(".claude").join("skills");
        fs::create_dir_all(&claude_dir).unwrap();
        store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: "global:claude_code".to_string(),
                kind: TargetKind::GlobalAgent,
                agent_key: "claude_code".to_string(),
                instance_key: None,
                display_name: "Claude Code".to_string(),
                project_id: None,
                skills_dir: claude_dir.to_string_lossy().to_string(),
                disabled_dir: None,
                sync_mode_override: Some("copy".to_string()),
                recursive_scan: false,
                auto_link_identical: false,
                enabled: true,
                hidden: false,
                discovery_source: "manual".to_string(),
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();

        let offline_wsl_target = DeploymentTargetRecord {
            id: "instance:hermes:wsl:stopped-multi".to_string(),
            kind: TargetKind::AgentInstance,
            agent_key: "hermes".to_string(),
            instance_key: Some("wsl:stopped-multi".to_string()),
            display_name: "Hermes (stopped-multi)".to_string(),
            project_id: None,
            skills_dir: r"\\wsl.localhost\stopped-multi\home\me\.hermes\skills".to_string(),
            disabled_dir: None,
            sync_mode_override: Some("copy".to_string()),
            recursive_scan: false,
            auto_link_identical: false,
            enabled: true,
            hidden: false,
            discovery_source: "manual".to_string(),
            created_at: 1,
            updated_at: 1,
        };
        store.upsert_deployment_target(&offline_wsl_target).unwrap();

        // 1. Invalid shared `--mode bogus` fails preflight BEFORE mutating target 1!
        let bad_mode = run_skill_target_deployment(
            &store,
            &["multi-skill".to_string()],
            &["claude_code".to_string()],
            &["global:claude_code".to_string()],
            TargetDeployOptions {
                mode_override: Some("bogus".to_string()),
                ..TargetDeployOptions::default()
            },
        );
        assert!(bad_mode.is_err());
        assert!(
            !claude_dir.join("multi-skill").exists(),
            "failed preflight must NOT mutate disk"
        );

        // 2. Mixed `--agent claude_code --target global:claude_code` deduplicates to ONE execution.
        let dedup_dry = run_skill_target_deployment(
            &store,
            &["multi-skill".to_string()],
            &["claude_code".to_string()],
            &["global:claude_code".to_string()],
            TargetDeployOptions {
                dry_run: true,
                ..TargetDeployOptions::default()
            },
        )
        .unwrap();
        assert!(dedup_dry.ok);
        assert!(
            dedup_dry.agent_report.is_none(),
            "duplicate --agent matching --target must be deduplicated"
        );
        assert_eq!(dedup_dry.targets, vec!["global:claude_code".to_string()]);
        assert_eq!(dedup_dry.changed_count, 1);

        // 3. Valid target 1 + unavailable target 2: preserves target 1's receipt AND
        //    captures target 2's structured failure in aggregate report (no mid-loop abort).
        let partial = run_skill_target_deployment(
            &store,
            &["multi-skill".to_string()],
            &[],
            &[
                "global:claude_code".to_string(),
                offline_wsl_target.id.clone(),
            ],
            TargetDeployOptions::default(),
        )
        .unwrap();
        assert!(!partial.ok);
        assert_eq!(partial.changed_count, 1);
        assert_eq!(partial.failed_count, 1);
        assert_eq!(partial.target_results.len(), 2);
        assert!(partial.target_results[0].ok);
        assert_eq!(partial.target_results[0].target_id, "global:claude_code");
        assert_eq!(partial.target_results[0].deployed.len(), 1);
        assert!(!partial.target_results[1].ok);
        assert_eq!(partial.target_results[1].target_id, offline_wsl_target.id);
        assert_eq!(partial.target_results[1].failed.len(), 1);
        assert!(claude_dir.join("multi-skill/SKILL.md").is_file());
    }

    #[test]
    fn w2_r2_item_d_local_only_hermes_discovery_skips_running_wsl_child_links_with_zero_wsl_access() {
        let _lock = R1_CLI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::TempDir::new().unwrap();
        let home_dir = tmp.path().join("home");
        fs::create_dir_all(&home_dir).unwrap();
        let _runtime = R1RuntimeOverrideGuard::install(tmp.path(), &home_dir);
        let store = SkillStore::new(&tmp.path().join("hermes-local-cli.db")).unwrap();

        let hermes_home = tmp.path().join("hermes-home-local");
        let hermes_skills = hermes_home.join("skills");
        let local_prof_skills = hermes_home
            .join("profiles")
            .join("local-prof")
            .join("skills");
        let hybrid_prof_dir = hermes_home.join("profiles").join("hybrid");
        fs::create_dir_all(&hermes_skills).unwrap();
        fs::create_dir_all(&local_prof_skills).unwrap();
        fs::create_dir_all(&hybrid_prof_dir).unwrap();

        // Point Hermes custom path at our local scratch Hermes skills dir.
        let mut custom_paths = std::collections::HashMap::new();
        custom_paths.insert(
            "hermes".to_string(),
            hermes_skills.to_string_lossy().to_string(),
        );
        store
            .set_setting(
                "custom_tool_paths",
                &serde_json::to_string(&custom_paths).unwrap(),
            )
            .unwrap();

        // Create two child links pointing at a *running* WSL distro UNC path
        // (NO `StoppedWsl` override!):
        //   1. `profiles/wsl-prof -> \\wsl.localhost\RunningDistro\home\u\.hermes\profiles\p1`
        //   2. `profiles/hybrid/skills -> \\wsl.localhost\RunningDistro\home\u\.hermes\skills`
        let wsl_prof_link = hermes_home.join("profiles").join("wsl-prof");
        let hybrid_skills_link = hybrid_prof_dir.join("skills");
        #[cfg(windows)]
        let created_links = {
            let running_wsl_prof =
                Path::new(r"\\wsl.localhost\RunningDistro\home\u\.hermes\profiles\p1");
            let running_wsl_skills =
                Path::new(r"\\wsl.localhost\RunningDistro\home\u\.hermes\skills");
            std::os::windows::fs::symlink_dir(running_wsl_prof, &wsl_prof_link).is_ok()
                && std::os::windows::fs::symlink_dir(running_wsl_skills, &hybrid_skills_link)
                    .is_ok()
        };
        #[cfg(unix)]
        let created_links = {
            std::os::unix::fs::symlink(
                "/mnt/wsl/RunningDistro/home/u/.hermes/profiles/p1",
                &wsl_prof_link,
            )
            .unwrap();
            std::os::unix::fs::symlink(
                "/mnt/wsl/RunningDistro/home/u/.hermes/skills",
                &hybrid_skills_link,
            )
            .unwrap();
            true
        };

        // Also directly assert lexical rejection for `\\?\UNC\wsl.localhost\...` and `/mnt/wsl/...`.
        assert!(
            app_lib::core::skill_identity::is_any_wsl_path_lexical(
                r"\\?\UNC\wsl.localhost\RunningDistro\home\u\.hermes"
            )
            .is_some()
        );
        assert!(
            app_lib::core::skill_identity::is_any_wsl_path_lexical("/mnt/wsl/RunningDistro/home/u")
                .is_some()
        );

        let report = execute_targets_discover(&store, false, false, false, |_, _| {
            panic!("WSL discovery must NOT run without --wsl")
        })
        .unwrap();

        let profiles = report.hermes_profiles.expect("hermes discovery ran");
        let profile_ids: Vec<String> = profiles.iter().map(|t| t.id.clone()).collect();
        assert_eq!(
            profile_ids,
            vec!["instance:hermes:profile:local-prof".to_string()],
            "only local-prof must be discovered; wsl-prof and hybrid must be skipped (links_created={created_links})"
        );
    }

    #[test]
    fn w2_r2_item_j_mixed_target_and_agent_deploy_and_undeploy_preserve_per_pair_outcomes() {
        let _lock = R1_CLI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let _runtime = R1RuntimeOverrideGuard::install(tmp.path(), &home);
        let store = SkillStore::new(&tmp.path().join("mixed-deploy.db")).unwrap();

        // Ensure `shared:user_agents` exists as a registered target, while `cursor`
        // is an unseeded global `--agent` destination (no `global:cursor` row!).
        let shared_target =
            app_lib::core::target_registry::ensure_shared_user_agents_target(&store).unwrap();
        assert_eq!(shared_target.id, SHARED_USER_AGENTS_TARGET_ID);
        assert!(store
            .get_deployment_target("global:cursor")
            .unwrap()
            .is_none());

        // Set up `cursor` detect directory so it is selectable by `--agent cursor`.
        let cursor_root = home.join(".cursor");
        fs::create_dir_all(cursor_root.join("skills")).unwrap();

        // Create two skills: `good-skill` (present on disk) and `broken-source-skill`
        // (central_path missing on disk, triggering partial failure).
        let central = central_repo::skills_dir();
        let good_dir = central.join("good-skill");
        fs::create_dir_all(&good_dir).unwrap();
        fs::write(
            good_dir.join("SKILL.md"),
            "---\nname: good-skill\ndescription: Valid skill\n---\n# good\n",
        )
        .unwrap();
        let missing_dir = central.join("broken-source-skill");
        let now = chrono::Utc::now().timestamp_millis();
        for (id, name, path) in [
            ("sk-good", "good-skill", &good_dir),
            ("sk-broken", "broken-source-skill", &missing_dir),
        ] {
            store
                .upsert_skill(&SkillRecord {
                    id: id.to_string(),
                    name: name.to_string(),
                    description: Some(format!("desc {name}")),
                    source_type: "local".to_string(),
                    source_ref: None,
                    source_ref_resolved: None,
                    source_subpath: None,
                    source_branch: None,
                    source_revision: None,
                    remote_revision: None,
                    central_path: path.to_string_lossy().to_string(),
                    content_hash: Some(format!("hash-{id}")),
                    enabled: true,
                    created_at: now,
                    updated_at: now,
                    status: "ok".to_string(),
                    update_status: "local_only".to_string(),
                    last_checked_at: None,
                    last_check_error: None,
                })
                .unwrap();
        }

        // 1. Mixed deploy: `--target shared:user_agents --agent cursor` with [good-skill, broken-source-skill].
        let deploy_rep = run_skill_target_deployment(
            &store,
            &[
                "good-skill".to_string(),
                "broken-source-skill".to_string(),
            ],
            &["cursor".to_string()],
            &[SHARED_USER_AGENTS_TARGET_ID.to_string()],
            TargetDeployOptions {
                mode_override: Some("copy".to_string()),
                ..TargetDeployOptions::default()
            },
        )
        .unwrap();

        assert!(!deploy_rep.ok, "partial failure must mark report ok=false");
        assert_eq!(
            deploy_rep.changed_count, 2,
            "good-skill succeeded on BOTH shared:user_agents and cursor: {deploy_rep:?}"
        );
        assert_eq!(
            deploy_rep.failed_count, 2,
            "broken-source-skill failed on BOTH shared:user_agents and cursor: {deploy_rep:?}"
        );

        let shared_batch = deploy_rep
            .target_results
            .iter()
            .find(|b| b.target_id == SHARED_USER_AGENTS_TARGET_ID)
            .expect("shared:user_agents batch");
        assert_eq!(shared_batch.deployed.len(), 1);
        assert_eq!(shared_batch.deployed[0].skill_id, "sk-good");
        assert!(shared_batch.deployed[0].changed);
        assert_eq!(shared_batch.failed.len(), 1);
        assert_eq!(shared_batch.failed[0].skill_id, "sk-broken");

        let cursor_batch = deploy_rep
            .target_results
            .iter()
            .find(|b| b.target_id == "global:cursor")
            .expect("global:cursor batch in target_results");
        assert_eq!(cursor_batch.deployed.len(), 1);
        assert_eq!(cursor_batch.deployed[0].skill_id, "sk-good");
        assert!(cursor_batch.deployed[0].changed);
        assert_eq!(cursor_batch.failed.len(), 1);
        assert_eq!(cursor_batch.failed[0].skill_id, "sk-broken");

        let agent_rep = deploy_rep.agent_report.as_ref().expect("agent_report");
        assert!(!agent_rep.ok);
        assert_eq!(agent_rep.changed_pairs, 1);

        // Verify disk + audit log agree with the structured report!
        assert!(PathBuf::from(&shared_target.skills_dir)
            .join("good-skill/SKILL.md")
            .is_file());
        assert!(cursor_root.join("skills/good-skill/SKILL.md").is_file());
        let audit = store.list_audit(Some(20)).unwrap();
        assert!(audit
            .iter()
            .any(|e| e.action == "deploy" && e.skill_id.as_deref() == Some("sk-good") && e.tool.as_deref() == Some(SHARED_USER_AGENTS_TARGET_ID)));
        assert!(audit
            .iter()
            .any(|e| e.action == "deploy" && e.skill_id.as_deref() == Some("sk-good") && e.tool.as_deref() == Some("cursor")));

        // 2. Mixed undeploy partial-success test:
        //    Add a second valid skill `edited-skill`, deploy it to both `shared:user_agents`
        //    and `cursor`, then make an unpushed local edit on `shared:user_agents/edited-skill`
        //    so undeploying `edited-skill` from `shared:user_agents` fails while `good-skill`
        //    undeploys cleanly from BOTH `shared:user_agents` and `cursor` (and `edited-skill`
        //    undeploys cleanly from `cursor`!).
        let edited_dir = central.join("edited-skill");
        fs::create_dir_all(&edited_dir).unwrap();
        fs::write(
            edited_dir.join("SKILL.md"),
            "---\nname: edited-skill\ndescription: Edited skill\n---\n# edited\n",
        )
        .unwrap();
        store
            .upsert_skill(&SkillRecord {
                id: "sk-edited".to_string(),
                name: "edited-skill".to_string(),
                description: Some("desc edited".to_string()),
                source_type: "local".to_string(),
                source_ref: None,
                source_ref_resolved: None,
                source_subpath: None,
                source_branch: None,
                source_revision: None,
                remote_revision: None,
                central_path: edited_dir.to_string_lossy().to_string(),
                content_hash: Some("hash-sk-edited".to_string()),
                enabled: true,
                created_at: now,
                updated_at: now,
                status: "ok".to_string(),
                update_status: "local_only".to_string(),
                last_checked_at: None,
                last_check_error: None,
            })
            .unwrap();
        let seed_edited = run_skill_target_deployment(
            &store,
            &["edited-skill".to_string()],
            &["cursor".to_string()],
            &[SHARED_USER_AGENTS_TARGET_ID.to_string()],
            TargetDeployOptions {
                mode_override: Some("copy".to_string()),
                ..TargetDeployOptions::default()
            },
        )
        .unwrap();
        assert!(seed_edited.ok);

        // Introduce an unpushed local edit on `shared:user_agents/edited-skill` so
        // undeploying without `--force-discard` fails on `shared:user_agents`.
        fs::write(
            PathBuf::from(&shared_target.skills_dir).join("edited-skill/local-only.txt"),
            "unpushed edit",
        )
        .unwrap();

        let undeploy_rep = run_skill_target_undeploy(
            &store,
            &["good-skill".to_string(), "edited-skill".to_string()],
            &["cursor".to_string()],
            &[SHARED_USER_AGENTS_TARGET_ID.to_string()],
            TargetUndeployOptions::default(),
        )
        .unwrap();
        assert!(!undeploy_rep.ok, "unpushed edit on shared:user_agents must fail that pair");
        assert_eq!(undeploy_rep.failed_count, 1);
        assert_eq!(undeploy_rep.failed[0].skill_id, "sk-edited");
        assert_eq!(undeploy_rep.failed[0].target_id, SHARED_USER_AGENTS_TARGET_ID);
        // `good-skill` succeeded on shared + cursor, AND `edited-skill` succeeded on cursor!
        assert_eq!(
            undeploy_rep.changed_count, 3,
            "all 3 clean undeploy pairs must be credited: {undeploy_rep:?}"
        );
        assert!(undeploy_rep
            .undeployed
            .iter()
            .any(|u| u.skill_id == "sk-good" && u.target_id == SHARED_USER_AGENTS_TARGET_ID && u.changed));
        assert!(undeploy_rep
            .undeployed
            .iter()
            .any(|u| u.skill_id == "sk-good" && u.target_id == "global:cursor" && u.changed));
        assert!(undeploy_rep
            .undeployed
            .iter()
            .any(|u| u.skill_id == "sk-edited" && u.target_id == "global:cursor" && u.changed));
        assert!(!PathBuf::from(&shared_target.skills_dir)
            .join("good-skill")
            .exists());
        assert!(!cursor_root.join("skills/good-skill").exists());
        assert!(!cursor_root.join("skills/edited-skill").exists());
        assert!(PathBuf::from(&shared_target.skills_dir)
            .join("edited-skill/local-only.txt")
            .is_file());
    }

    #[test]
    fn signoff_delta_missing_agent_placement_receipt() {
        let _lock = R1_CLI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let _runtime = R1RuntimeOverrideGuard::install(tmp.path(), &home);
        let store = SkillStore::new(&tmp.path().join("mixed-undeploy-receipt.db")).unwrap();

        let shared_target =
            app_lib::core::target_registry::ensure_shared_user_agents_target(&store).unwrap();
        assert_eq!(shared_target.id, SHARED_USER_AGENTS_TARGET_ID);

        let cursor_root = home.join(".cursor");
        fs::create_dir_all(cursor_root.join("skills")).unwrap();

        let central = central_repo::skills_dir();
        let good_dir = central.join("good-skill");
        fs::create_dir_all(&good_dir).unwrap();
        fs::write(
            good_dir.join("SKILL.md"),
            "---\nname: good-skill\ndescription: Good skill\n---\n# good\n",
        )
        .unwrap();

        let now = chrono::Utc::now().timestamp_millis();
        store
            .upsert_skill(&SkillRecord {
                id: "sk-good".to_string(),
                name: "good-skill".to_string(),
                description: Some("desc good".to_string()),
                source_type: "local".to_string(),
                source_ref: None,
                source_ref_resolved: None,
                source_subpath: None,
                source_branch: None,
                source_revision: None,
                remote_revision: None,
                central_path: good_dir.to_string_lossy().to_string(),
                content_hash: Some("hash-sk-good".to_string()),
                enabled: true,
                created_at: now,
                updated_at: now,
                status: "ok".to_string(),
                update_status: "local_only".to_string(),
                last_checked_at: None,
                last_check_error: None,
            })
            .unwrap();

        let deploy_rep = run_skill_target_deployment(
            &store,
            &["good-skill".to_string()],
            &["cursor".to_string()],
            &[SHARED_USER_AGENTS_TARGET_ID.to_string()],
            TargetDeployOptions {
                mode_override: Some("copy".to_string()),
                ..TargetDeployOptions::default()
            },
        )
        .unwrap();
        assert!(deploy_rep.ok);

        // Remove Cursor's on-disk placement away before undeploy so only the DB
        // record exists for `global:cursor`, while `shared:user_agents` still
        // exists on disk.
        let cursor_placed = cursor_root.join("skills").join("good-skill");
        assert!(cursor_placed.is_dir());
        fs::remove_dir_all(&cursor_placed).unwrap();

        let undeploy_rep = run_skill_target_undeploy(
            &store,
            &["good-skill".to_string()],
            &["cursor".to_string()],
            &[SHARED_USER_AGENTS_TARGET_ID.to_string()],
            TargetUndeployOptions::default(),
        )
        .unwrap();
        assert!(undeploy_rep.ok);

        let cursor_outcome = undeploy_rep
            .undeployed
            .iter()
            .find(|u| u.skill_id == "sk-good" && u.target_id == "global:cursor")
            .expect("global:cursor undeploy outcome");
        assert!(cursor_outcome.changed);
        assert!(cursor_outcome.removed_db_record);
        assert!(
            !cursor_outcome.removed_from_disk,
            "absent on-disk placement must report removed_from_disk=false: {cursor_outcome:?}"
        );

        let shared_outcome = undeploy_rep
            .undeployed
            .iter()
            .find(|u| u.skill_id == "sk-good" && u.target_id == SHARED_USER_AGENTS_TARGET_ID)
            .expect("shared:user_agents undeploy outcome");
        assert!(shared_outcome.changed);
        assert!(shared_outcome.removed_db_record);
        assert!(shared_outcome.removed_from_disk);
        assert!(!PathBuf::from(&shared_target.skills_dir)
            .join("good-skill")
            .exists());
    }

    #[test]
    fn final_gj_mixed_undeploy_dry_run_and_intermediate_offline_link_receipts() {
        let _lock = R1_CLI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let _runtime = R1RuntimeOverrideGuard::install(tmp.path(), &home);
        let store = SkillStore::new(&tmp.path().join("final-gj-mixed-undeploy.db")).unwrap();

        let shared_target =
            app_lib::core::target_registry::ensure_shared_user_agents_target(&store).unwrap();
        assert_eq!(shared_target.id, SHARED_USER_AGENTS_TARGET_ID);

        let cursor_skills = home.join(".cursor").join("skills");
        fs::create_dir_all(&cursor_skills).unwrap();

        let central = central_repo::skills_dir();
        let now = chrono::Utc::now().timestamp_millis();
        let seed_skill = |id: &str, name: &str| {
            let dir = central.join(name);
            fs::create_dir_all(&dir).unwrap();
            fs::write(
                dir.join("SKILL.md"),
                format!("---\nname: {name}\ndescription: Skill {name}\n---\n# {name}\n"),
            )
            .unwrap();
            store
                .upsert_skill(&SkillRecord {
                    id: id.to_string(),
                    name: name.to_string(),
                    description: Some(format!("Skill {name}")),
                    source_type: "local".to_string(),
                    source_ref: None,
                    source_ref_resolved: None,
                    source_subpath: None,
                    source_branch: None,
                    source_revision: None,
                    remote_revision: None,
                    central_path: dir.to_string_lossy().to_string(),
                    content_hash: Some(format!("hash-{id}")),
                    enabled: true,
                    created_at: now,
                    updated_at: now,
                    status: "ok".to_string(),
                    update_status: "local_only".to_string(),
                    last_checked_at: None,
                    last_check_error: None,
                })
                .unwrap();
        };

        for (id, name) in [
            ("sk-good", "good-skill"),
            ("sk-offline", "offline-skill"),
            ("sk-absent", "absent-skill"),
            ("sk-retained", "retained-skill"),
            ("sk-dangling", "dangling-skill"),
        ] {
            seed_skill(id, name);
        }

        // 1A. Local mixed `--dry-run` performs 0 receipt-sampling stats on Cursor's placement.
        let deploy_good = run_skill_target_deployment(
            &store,
            &["good-skill".to_string()],
            &["cursor".to_string()],
            &[SHARED_USER_AGENTS_TARGET_ID.to_string()],
            TargetDeployOptions {
                mode_override: Some("copy".to_string()),
                ..TargetDeployOptions::default()
            },
        )
        .unwrap();
        assert!(deploy_good.ok);

        {
            let access_log = CliFsAccessLogGuard::start();
            let dry_rep = run_skill_target_undeploy(
                &store,
                &["good-skill".to_string()],
                &["cursor".to_string()],
                &[SHARED_USER_AGENTS_TARGET_ID.to_string()],
                TargetUndeployOptions {
                    dry_run: true,
                    ..TargetUndeployOptions::default()
                },
            )
            .unwrap();
            assert!(dry_rep.ok);
            assert!(dry_rep.dry_run);
            assert_eq!(dry_rep.changed_count, 2);
            let cursor_dry = dry_rep
                .undeployed
                .iter()
                .find(|u| u.skill_id == "sk-good" && u.target_id == "global:cursor")
                .expect("global:cursor dry-run outcome");
            assert!(cursor_dry.changed);
            assert!(!cursor_dry.removed_from_disk);
            assert!(!cursor_dry.removed_db_record);
            assert!(
                access_log.snapshot().is_empty(),
                "dry-run mixed undeploy must perform 0 receipt-sampling stats: {:?}",
                access_log.snapshot()
            );
        }
        assert!(PathBuf::from(&shared_target.skills_dir)
            .join("good-skill/SKILL.md")
            .is_file());
        assert!(cursor_skills.join("good-skill/SKILL.md").is_file());

        // 1B. Mixed `--dry-run` where Cursor's recorded `target_path` traverses an
        //     intermediate directory symlink/junction into an offline root: 0 offline
        //     accesses, 0 disk mutations, and direct non-waking probe returns Unverified
        //     without touching the offline root.
        let deploy_offline_shared = run_skill_target_deployment(
            &store,
            &["offline-skill".to_string()],
            &[],
            &[SHARED_USER_AGENTS_TARGET_ID.to_string()],
            TargetDeployOptions {
                mode_override: Some("copy".to_string()),
                ..TargetDeployOptions::default()
            },
        )
        .unwrap();
        assert!(deploy_offline_shared.ok);

        let offline_root = tmp.path().join("offline-cursor-root");
        let offline_placed = offline_root.join("offline-skill");
        fs::create_dir_all(&offline_placed).unwrap();
        fs::write(
            offline_placed.join("SKILL.md"),
            "---\nname: offline-skill\ndescription: Offline copy\n---\n# offline\n",
        )
        .unwrap();

        let redirect_dir = cursor_skills.join("redirect");
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_dir(&offline_root, &redirect_dir).is_err() {
                junction::create(&offline_root, &redirect_dir).unwrap();
            }
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&offline_root, &redirect_dir).unwrap();
        }
        let redirected_target_path = redirect_dir.join("offline-skill");
        store
            .insert_target(&app_lib::core::skill_store::SkillTargetRecord {
                id: "st-offline-cursor".to_string(),
                skill_id: "sk-offline".to_string(),
                tool: "cursor".to_string(),
                target_path: redirected_target_path.to_string_lossy().to_string(),
                mode: "copy".to_string(),
                status: "ok".to_string(),
                synced_at: Some(now),
                last_error: None,
                source_hash: None,
            })
            .unwrap();

        {
            let _offline_guard = CliOfflineRootGuard::new(vec![offline_root.clone()]);
            let access_log = CliFsAccessLogGuard::start();

            let dry_offline_rep = run_skill_target_undeploy(
                &store,
                &["offline-skill".to_string()],
                &["cursor".to_string()],
                &[SHARED_USER_AGENTS_TARGET_ID.to_string()],
                TargetUndeployOptions {
                    dry_run: true,
                    ..TargetUndeployOptions::default()
                },
            )
            .unwrap();
            assert!(dry_offline_rep.ok);
            assert!(dry_offline_rep.dry_run);
            assert_eq!(dry_offline_rep.changed_count, 2);
            assert!(
                access_log.snapshot().is_empty(),
                "dry-run mixed undeploy must perform 0 probes on redirected offline link: {:?}",
                access_log.snapshot()
            );

            // Live non-waking probe must also stop at the intermediate link with 0 offline accesses.
            assert_eq!(
                probe_slot_presence_non_waking(&redirected_target_path),
                NonWakingSlotPresence::Unverified,
                "intermediate directory link into offline root must report Unverified"
            );
            let offline_key = app_lib::core::target_registry::normalize_platform_dir_key(
                &offline_root.to_string_lossy(),
            );
            let bad_accesses: Vec<PathBuf> = access_log
                .snapshot()
                .into_iter()
                .filter(|p| {
                    let key = app_lib::core::target_registry::normalize_platform_dir_key(
                        &p.to_string_lossy(),
                    );
                    key == offline_key
                        || key
                            .strip_prefix(&offline_key)
                            .is_some_and(|rest| rest.starts_with('/'))
                })
                .collect();
            assert!(
                bad_accesses.is_empty(),
                "zero OS accesses may touch offline_root via intermediate link: {bad_accesses:?}"
            );
        }
        assert!(PathBuf::from(&shared_target.skills_dir)
            .join("offline-skill/SKILL.md")
            .is_file());
        assert!(offline_placed.join("SKILL.md").is_file());

        // 2a. Live mixed undeploy: pre-absent placement -> removed_db_record=true, removed_from_disk=false.
        let deploy_absent = run_skill_target_deployment(
            &store,
            &["absent-skill".to_string()],
            &["cursor".to_string()],
            &[SHARED_USER_AGENTS_TARGET_ID.to_string()],
            TargetDeployOptions {
                mode_override: Some("copy".to_string()),
                ..TargetDeployOptions::default()
            },
        )
        .unwrap();
        assert!(deploy_absent.ok);
        fs::remove_dir_all(cursor_skills.join("absent-skill")).unwrap();

        let absent_rep = run_skill_target_undeploy(
            &store,
            &["absent-skill".to_string()],
            &["cursor".to_string()],
            &[SHARED_USER_AGENTS_TARGET_ID.to_string()],
            TargetUndeployOptions::default(),
        )
        .unwrap();
        assert!(absent_rep.ok);
        let absent_cursor = absent_rep
            .undeployed
            .iter()
            .find(|u| u.skill_id == "sk-absent" && u.target_id == "global:cursor")
            .expect("absent cursor outcome");
        assert!(absent_cursor.changed);
        assert!(absent_cursor.removed_db_record);
        assert!(!absent_cursor.removed_from_disk);
        let absent_shared = absent_rep
            .undeployed
            .iter()
            .find(|u| u.skill_id == "sk-absent" && u.target_id == SHARED_USER_AGENTS_TARGET_ID)
            .expect("absent shared outcome");
        assert!(absent_shared.changed);
        assert!(absent_shared.removed_db_record);
        assert!(absent_shared.removed_from_disk);

        // 2b. Live mixed undeploy: retained replaced placement -> removed_db_record=true,
        //     removed_from_disk=false, and local bytes preserved on disk.
        let deploy_retained = run_skill_target_deployment(
            &store,
            &["retained-skill".to_string()],
            &["cursor".to_string()],
            &[SHARED_USER_AGENTS_TARGET_ID.to_string()],
            TargetDeployOptions {
                mode_override: Some("copy".to_string()),
                ..TargetDeployOptions::default()
            },
        )
        .unwrap();
        assert!(deploy_retained.ok);
        let retained_cursor_path = cursor_skills.join("retained-skill");
        fs::remove_dir_all(&retained_cursor_path).unwrap();
        fs::write(&retained_cursor_path, "preserve-these-local-bytes").unwrap();

        let retained_rep = run_skill_target_undeploy(
            &store,
            &["retained-skill".to_string()],
            &["cursor".to_string()],
            &[SHARED_USER_AGENTS_TARGET_ID.to_string()],
            TargetUndeployOptions::default(),
        )
        .unwrap();
        assert!(retained_rep.ok);
        let retained_cursor = retained_rep
            .undeployed
            .iter()
            .find(|u| u.skill_id == "sk-retained" && u.target_id == "global:cursor")
            .expect("retained cursor outcome");
        assert!(retained_cursor.changed);
        assert!(retained_cursor.removed_db_record);
        assert!(
            !retained_cursor.removed_from_disk,
            "retained placement must report removed_from_disk=false: {retained_cursor:?}"
        );
        assert_eq!(
            fs::read_to_string(&retained_cursor_path).unwrap(),
            "preserve-these-local-bytes",
            "retained local bytes must remain untouched on disk"
        );
        let retained_shared = retained_rep
            .undeployed
            .iter()
            .find(|u| u.skill_id == "sk-retained" && u.target_id == SHARED_USER_AGENTS_TARGET_ID)
            .expect("retained shared outcome");
        assert!(retained_shared.changed);
        assert!(retained_shared.removed_db_record);
        assert!(retained_shared.removed_from_disk);

        // 2c. Live mixed undeploy: normal removed placement + removed dangling-link placement ->
        //     both report removed_db_record=true, removed_from_disk=true.
        let normal_rep = run_skill_target_undeploy(
            &store,
            &["good-skill".to_string()],
            &["cursor".to_string()],
            &[SHARED_USER_AGENTS_TARGET_ID.to_string()],
            TargetUndeployOptions::default(),
        )
        .unwrap();
        assert!(normal_rep.ok);
        for tid in [SHARED_USER_AGENTS_TARGET_ID, "global:cursor"] {
            let outcome = normal_rep
                .undeployed
                .iter()
                .find(|u| u.skill_id == "sk-good" && u.target_id == tid)
                .expect("normal undeploy outcome");
            assert!(outcome.changed);
            assert!(outcome.removed_db_record);
            assert!(outcome.removed_from_disk);
        }
        assert!(!cursor_skills.join("good-skill").exists());
        assert!(!PathBuf::from(&shared_target.skills_dir)
            .join("good-skill")
            .exists());

        // Dangling-link placement on Cursor + normal placement on shared:user_agents.
        let deploy_dangling_shared = run_skill_target_deployment(
            &store,
            &["dangling-skill".to_string()],
            &[],
            &[SHARED_USER_AGENTS_TARGET_ID.to_string()],
            TargetDeployOptions {
                mode_override: Some("copy".to_string()),
                ..TargetDeployOptions::default()
            },
        )
        .unwrap();
        assert!(deploy_dangling_shared.ok);

        let vanished_target = tmp.path().join("vanished-dangling-target");
        fs::create_dir_all(&vanished_target).unwrap();
        let dangling_link = cursor_skills.join("dangling-skill");
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_dir(&vanished_target, &dangling_link).is_err() {
                junction::create(&vanished_target, &dangling_link).unwrap();
            }
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&vanished_target, &dangling_link).unwrap();
        }
        fs::remove_dir(&vanished_target).unwrap();

        assert_eq!(
            probe_slot_presence_non_waking(&dangling_link),
            NonWakingSlotPresence::Present,
            "dangling leaf link must report Present before removal"
        );
        store
            .insert_target(&app_lib::core::skill_store::SkillTargetRecord {
                id: "st-dangling-cursor".to_string(),
                skill_id: "sk-dangling".to_string(),
                tool: "cursor".to_string(),
                target_path: dangling_link.to_string_lossy().to_string(),
                mode: "symlink".to_string(),
                status: "ok".to_string(),
                synced_at: Some(now),
                last_error: None,
                source_hash: None,
            })
            .unwrap();

        let dangling_rep = run_skill_target_undeploy(
            &store,
            &["dangling-skill".to_string()],
            &["cursor".to_string()],
            &[SHARED_USER_AGENTS_TARGET_ID.to_string()],
            TargetUndeployOptions::default(),
        )
        .unwrap();
        assert!(dangling_rep.ok);
        for tid in [SHARED_USER_AGENTS_TARGET_ID, "global:cursor"] {
            let outcome = dangling_rep
                .undeployed
                .iter()
                .find(|u| u.skill_id == "sk-dangling" && u.target_id == tid)
                .expect("dangling undeploy outcome");
            assert!(outcome.changed);
            assert!(outcome.removed_db_record);
            assert!(
                outcome.removed_from_disk,
                "removed dangling link / shared placement must report removed_from_disk=true for {tid}: {outcome:?}"
            );
        }
        assert_eq!(
            probe_slot_presence_non_waking(&dangling_link),
            NonWakingSlotPresence::Absent,
            "unlinked dangling leaf must report Absent after removal"
        );
    }

    #[test]
    fn final_gj_p2_mixed_undeploy_relative_link_with_leading_space_receipt() {
        let _lock = R1_CLI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let _runtime = R1RuntimeOverrideGuard::install(tmp.path(), &home);
        let store = SkillStore::new(&tmp.path().join("final-gj-p2-space-link.db")).unwrap();

        let shared_target =
            app_lib::core::target_registry::ensure_shared_user_agents_target(&store).unwrap();
        assert_eq!(shared_target.id, SHARED_USER_AGENTS_TARGET_ID);

        let cursor_root = home.join(".cursor");
        let spaced_storage = cursor_root.join(" storage");
        fs::create_dir_all(&spaced_storage).unwrap();
        let cursor_skills = cursor_root.join("skills");

        assert_eq!(
            strip_device_prefix_preserve_native_path(Path::new(" storage")),
            Path::new(" storage"),
            "native device-prefix stripping must preserve leading spaces"
        );
        assert_eq!(
            resolve_cli_link_target_lexical(&cursor_skills, Path::new(" storage")),
            spaced_storage,
            "lexical resolution of relative target ' storage' must preserve the leading space"
        );

        #[cfg(windows)]
        {
            match std::os::windows::fs::symlink_dir(Path::new(" storage"), &cursor_skills) {
                Ok(()) => {
                    assert_eq!(
                        std::fs::read_link(&cursor_skills).unwrap(),
                        Path::new(" storage"),
                        "relative directory symlink must read back literal ' storage'"
                    );
                }
                Err(_) => {
                    junction::create(&spaced_storage, &cursor_skills).unwrap();
                }
            }
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(Path::new(" storage"), &cursor_skills).unwrap();
            assert_eq!(
                std::fs::read_link(&cursor_skills).unwrap(),
                Path::new(" storage"),
                "relative directory symlink must read back literal ' storage'"
            );
        }

        let central = central_repo::skills_dir();
        let now = chrono::Utc::now().timestamp_millis();
        let demo_dir = central.join("demo");
        fs::create_dir_all(&demo_dir).unwrap();
        fs::write(
            demo_dir.join("SKILL.md"),
            "---\nname: demo\ndescription: Relative leading-space link fixture\n---\n# demo\n",
        )
        .unwrap();
        store
            .upsert_skill(&SkillRecord {
                id: "sk-demo-space".to_string(),
                name: "demo".to_string(),
                description: Some("Relative leading-space link fixture".to_string()),
                source_type: "local".to_string(),
                source_ref: None,
                source_ref_resolved: None,
                source_subpath: None,
                source_branch: None,
                source_revision: None,
                remote_revision: None,
                central_path: demo_dir.to_string_lossy().to_string(),
                content_hash: Some("hash-sk-demo-space".to_string()),
                enabled: true,
                created_at: now,
                updated_at: now,
                status: "ok".to_string(),
                update_status: "local_only".to_string(),
                last_checked_at: None,
                last_check_error: None,
            })
            .unwrap();

        let deploy_rep = run_skill_target_deployment(
            &store,
            &["demo".to_string()],
            &["cursor".to_string()],
            &[SHARED_USER_AGENTS_TARGET_ID.to_string()],
            TargetDeployOptions {
                mode_override: Some("copy".to_string()),
                ..TargetDeployOptions::default()
            },
        )
        .unwrap();
        assert!(deploy_rep.ok);

        let cursor_demo = cursor_skills.join("demo");
        assert!(spaced_storage.join("demo").join("SKILL.md").is_file());
        assert!(cursor_demo.join("SKILL.md").is_file());
        assert_eq!(
            probe_slot_presence_non_waking(&cursor_demo),
            NonWakingSlotPresence::Present,
            "pre-removal probe through relative ' storage' link must report Present"
        );

        let undeploy_rep = run_skill_target_undeploy(
            &store,
            &["demo".to_string()],
            &["cursor".to_string()],
            &[SHARED_USER_AGENTS_TARGET_ID.to_string()],
            TargetUndeployOptions::default(),
        )
        .unwrap();
        assert!(undeploy_rep.ok);
        assert_eq!(undeploy_rep.changed_count, 2);

        for tid in [SHARED_USER_AGENTS_TARGET_ID, "global:cursor"] {
            let outcome = undeploy_rep
                .undeployed
                .iter()
                .find(|u| u.skill_id == "sk-demo-space" && u.target_id == tid)
                .unwrap_or_else(|| panic!("expected undeploy outcome for {tid}"));
            assert!(outcome.changed, "expected changed=true for {tid}: {outcome:?}");
            assert!(
                outcome.removed_db_record,
                "expected removed_db_record=true for {tid}: {outcome:?}"
            );
            assert!(
                outcome.removed_from_disk,
                "expected removed_from_disk=true for {tid}: {outcome:?}"
            );
        }

        assert!(!spaced_storage.join("demo").exists());
        assert!(!PathBuf::from(&shared_target.skills_dir).join("demo").exists());
        assert_eq!(
            probe_slot_presence_non_waking(&cursor_demo),
            NonWakingSlotPresence::Absent,
            "post-removal probe through relative ' storage' link must report Absent"
        );
    }
}
