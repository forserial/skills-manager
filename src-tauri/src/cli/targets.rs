//! `targets` CLI command family (`sm-w5y.6`): list, scan, add-instance,
//! auto-link, link-identical, convert-to-symlink, and forget-deployment.
//!
//! All core behavior lives in `app_lib::commands::{inbox, target_sync}` and
//! `app_lib::core::target_registry`; this module handles argument parsing,
//! target resolution, dispatch, and JSON/human output.

use super::*;
use app_lib::commands::{inbox as inbox_cmd, target_sync as target_sync_cmd};
use app_lib::core::hermes_profiles;
use app_lib::core::target_registry::{
    DeploymentTargetRecord, TargetKind, SHARED_USER_AGENTS_KEY, SHARED_USER_AGENTS_TARGET_ID,
};
use app_lib::core::target_sync;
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

pub(crate) fn run_targets(args: TargetsArgs, store: &SkillStore, json: bool) -> anyhow::Result<()> {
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
}
