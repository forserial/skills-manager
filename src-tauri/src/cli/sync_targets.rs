//! `sync` CLI command family (`sm-w5y.6`): two-way deployment sync status,
//! pull, push, and 3-way merge across copy-mode targets (Hermes profiles, WSL
//! targets, and project directories).
//!
//! All core behavior lives in `app_lib::commands::target_sync`; this module
//! handles argument parsing, non-waking WSL guards, resolution building, and
//! non-zero conflict exits.

use super::*;
use app_lib::commands::target_sync as target_sync_cmd;
use app_lib::core::hermes_profiles::{self, TargetRootAccessibility};
use app_lib::core::target_registry;
use app_lib::core::target_sync::{
    DeploymentSyncStatus, TargetFileResolution, TargetMergeOutcome, TargetResolutionChoice,
};
use std::collections::HashSet;

#[derive(Args, Debug)]
pub(crate) struct SyncTargetsArgs {
    #[command(subcommand)]
    pub command: SyncTargetsCommand,
}

#[derive(Subcommand, Debug)]
pub(crate) enum SyncTargetsCommand {
    /// Classify exact 5-state sync status for a deployment, a target, or all enabled targets.
    Status {
        /// Deployment id to classify.
        #[arg(conflicts_with = "target")]
        deployment_id: Option<String>,
        /// Target id, agent key, instance key, or display name.
        #[arg(long, conflicts_with = "deployment_id")]
        target: Option<String>,
    },
    /// Pull edits from a copy-mode deployment into the central library.
    Pull {
        /// Deployment id to pull from.
        deployment_id: String,
        /// Override non-fast-forward states (`library_ahead`, `diverged`, `diverged_no_base`).
        #[arg(long)]
        force: bool,
        /// Preview affected files and sibling refreshes without modifying disk or SQLite.
        #[arg(long)]
        dry_run: bool,
    },
    /// Push central library edits out to a copy-mode deployment target.
    Push {
        /// Deployment id to push to.
        deployment_id: String,
        /// Override non-fast-forward states (`target_edited`, `diverged`, `diverged_no_base`).
        #[arg(long)]
        force: bool,
        /// Preview affected files without modifying disk or SQLite.
        #[arg(long)]
        dry_run: bool,
    },
    /// Run a 3-way merge between the central library and a copy-mode deployment target.
    Merge {
        /// Deployment id to merge.
        deployment_id: String,
        /// Relative file path(s) to resolve by keeping the central library version.
        #[arg(long = "keep-library", value_name = "REL_PATH")]
        keep_library: Vec<String>,
        /// Relative file path(s) to resolve by taking the target copy version.
        #[arg(long = "keep-target", value_name = "REL_PATH")]
        keep_target: Vec<String>,
        /// Preview merge or unresolved conflicts without modifying disk or SQLite.
        #[arg(long)]
        dry_run: bool,
    },
}

fn ensure_target_not_stopped_wsl(skills_dir: &str) -> anyhow::Result<()> {
    match hermes_profiles::check_target_root_accessibility(skills_dir) {
        TargetRootAccessibility::WslDistroStopped(distro) => {
            bail!(
                "WSL distribution '{distro}' is not running; start it before syncing this target"
            );
        }
        TargetRootAccessibility::WslProbeTimedOut { distro, timeout } => {
            bail!(
                "WSL status probe timed out after {}ms while checking distribution '{distro}'; refusing to sync without confirming it is running",
                timeout.as_millis()
            );
        }
        TargetRootAccessibility::WslProbeUnavailable { distro, detail } => {
            bail!(
                "Could not verify whether WSL distribution '{distro}' is running ({detail}); refusing to sync"
            );
        }
        TargetRootAccessibility::Accessible | TargetRootAccessibility::Inaccessible => Ok(()),
    }
}

fn ensure_deployment_target_not_stopped_wsl(
    store: &SkillStore,
    deployment_id: &str,
) -> anyhow::Result<()> {
    if let Some(dep) = store.get_deployment(deployment_id)? {
        if let Some(target) = store.get_deployment_target(&dep.target_id)? {
            ensure_target_not_stopped_wsl(&target.skills_dir)?;
        }
    }
    Ok(())
}

fn build_merge_resolutions(
    keep_library: &[String],
    keep_target: &[String],
) -> anyhow::Result<Option<Vec<TargetFileResolution>>> {
    if keep_library.is_empty() && keep_target.is_empty() {
        return Ok(None);
    }

    let mut lib_set = HashSet::new();
    let mut resolutions = Vec::with_capacity(keep_library.len() + keep_target.len());
    for raw in keep_library {
        let normalized = target_registry::normalize_relative_path(raw);
        if normalized.is_empty() {
            bail!("--keep-library path must not be empty");
        }
        if lib_set.insert(normalized.clone()) {
            resolutions.push(TargetFileResolution {
                path: normalized,
                choice: TargetResolutionChoice::KeepLibrary,
            });
        }
    }

    let mut target_set = HashSet::new();
    for raw in keep_target {
        let normalized = target_registry::normalize_relative_path(raw);
        if normalized.is_empty() {
            bail!("--keep-target path must not be empty");
        }
        if lib_set.contains(&normalized) {
            bail!(
                "path '{normalized}' cannot be passed to both --keep-library and --keep-target"
            );
        }
        if target_set.insert(normalized.clone()) {
            resolutions.push(TargetFileResolution {
                path: normalized,
                choice: TargetResolutionChoice::KeepTarget,
            });
        }
    }

    Ok(Some(resolutions))
}

pub(crate) fn run_sync_targets(
    args: SyncTargetsArgs,
    store: &SkillStore,
    json: bool,
) -> anyhow::Result<()> {
    hermes_profiles::with_wsl_probe_pass(|| run_sync_targets_in_pass(args, store, json))
}

fn run_sync_targets_in_pass(
    args: SyncTargetsArgs,
    store: &SkillStore,
    json: bool,
) -> anyhow::Result<()> {
    match args.command {
        SyncTargetsCommand::Status {
            deployment_id,
            target,
        } => {
            if let Some(deployment_id) = deployment_id {
                let id = deployment_id.trim();
                ensure_deployment_target_not_stopped_wsl(store, id)?;
                let status =
                    target_sync_cmd::classify_deployment_sync_internal(store, id)
                        .map_err(map_app_err)?;
                print_json(&status, json);
            } else if let Some(raw_target) = target {
                let resolved = targets_cli::resolve_target_ref(store, &raw_target)?;
                ensure_target_not_stopped_wsl(&resolved.skills_dir)?;
                let statuses =
                    target_sync_cmd::classify_target_deployments_internal(store, &resolved.id)
                        .map_err(map_app_err)?;
                print_json(&statuses, json);
            } else {
                let targets = store.list_deployment_targets()?;
                let mut all_statuses: Vec<DeploymentSyncStatus> = Vec::new();
                for target in targets {
                    if !target.enabled || target.hidden {
                        continue;
                    }
                    if hermes_profiles::check_target_root_accessibility(&target.skills_dir)
                        .is_wsl_blocked()
                    {
                        continue;
                    }
                    if store.list_deployments_for_target(&target.id)?.is_empty() {
                        continue;
                    }
                    let mut target_statuses =
                        target_sync_cmd::classify_target_deployments_internal(store, &target.id)
                            .map_err(map_app_err)?;
                    all_statuses.append(&mut target_statuses);
                }
                print_json(&all_statuses, json);
            }
        }
        SyncTargetsCommand::Pull {
            deployment_id,
            force,
            dry_run,
        } => {
            let id = deployment_id.trim();
            ensure_deployment_target_not_stopped_wsl(store, id)?;
            let outcome = target_sync_cmd::pull_from_target_internal(store, id, force, dry_run)
                .map_err(map_app_err)?;
            print_json(&outcome, json);
        }
        SyncTargetsCommand::Push {
            deployment_id,
            force,
            dry_run,
        } => {
            let id = deployment_id.trim();
            ensure_deployment_target_not_stopped_wsl(store, id)?;
            let outcome = target_sync_cmd::push_to_target_internal(store, id, force, dry_run)
                .map_err(map_app_err)?;
            print_json(&outcome, json);
        }
        SyncTargetsCommand::Merge {
            deployment_id,
            keep_library,
            keep_target,
            dry_run,
        } => {
            let id = deployment_id.trim();
            ensure_deployment_target_not_stopped_wsl(store, id)?;
            let resolutions = build_merge_resolutions(&keep_library, &keep_target)?;
            let outcome = target_sync_cmd::merge_with_target_internal(
                store,
                id,
                resolutions,
                None,
                dry_run,
            )
            .map_err(map_app_err)?;
            print_json(&outcome, json);
            if let TargetMergeOutcome::Conflicts { ref conflicts, .. } = outcome {
                bail!(
                    "merge held with {} unresolved conflict(s); re-run with --keep-library <path> or --keep-target <path>",
                    conflicts.len()
                );
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use app_lib::commands::inbox as inbox_cmd;
    use app_lib::core::target_sync::TargetSyncState;
    use std::fs;
    use std::process::Command;
    use tempfile::tempdir;

    const PROBE_ENV: &str = "SKILLS_MANAGER_CLI_SYNC_TARGETS_PROBE";

    fn parse(args: &[&str]) -> Result<SyncTargetsCommand, clap::Error> {
        let mut full = vec!["skills-manager-cli", "sync"];
        full.extend_from_slice(args);
        match Cli::try_parse_from(full).map(|cli| cli.command) {
            Ok(Commands::Sync(SyncTargetsArgs { command })) => Ok(command),
            Ok(other) => panic!("unexpected command {other:?}"),
            Err(err) => Err(err),
        }
    }

    #[test]
    fn sync_targets_commands_parse() {
        assert!(matches!(
            parse(&["status"]).unwrap(),
            SyncTargetsCommand::Status {
                deployment_id: None,
                target: None,
            }
        ));
        assert!(matches!(
            parse(&["status", "dep-1"]).unwrap(),
            SyncTargetsCommand::Status {
                deployment_id: Some(d),
                target: None,
            } if d == "dep-1"
        ));
        assert!(matches!(
            parse(&["status", "--target", "hermes"]).unwrap(),
            SyncTargetsCommand::Status {
                deployment_id: None,
                target: Some(t),
            } if t == "hermes"
        ));
        assert!(
            parse(&["status", "dep-1", "--target", "hermes"]).is_err(),
            "positional deployment_id and --target must conflict"
        );
        assert!(matches!(
            parse(&["pull", "dep-1", "--force", "--dry-run"]).unwrap(),
            SyncTargetsCommand::Pull {
                deployment_id,
                force: true,
                dry_run: true,
            } if deployment_id == "dep-1"
        ));
        assert!(matches!(
            parse(&["push", "dep-1", "--force", "--dry-run"]).unwrap(),
            SyncTargetsCommand::Push {
                deployment_id,
                force: true,
                dry_run: true,
            } if deployment_id == "dep-1"
        ));
        assert!(matches!(
            parse(&[
                "merge",
                "dep-1",
                "--keep-library",
                "SKILL.md",
                "--keep-target",
                "refs/notes.md",
                "--dry-run",
            ])
            .unwrap(),
            SyncTargetsCommand::Merge {
                deployment_id,
                keep_library,
                keep_target,
                dry_run: true,
            } if deployment_id == "dep-1"
                && keep_library == vec!["SKILL.md"]
                && keep_target == vec!["refs/notes.md"]
        ));
        assert!(
            build_merge_resolutions(&["SKILL.md".into()], &["SKILL.md".into()]).is_err(),
            "same path in both --keep-library and --keep-target must fail"
        );
    }

    #[test]
    fn sync_cli_pull_push_merge_conflicts_and_project_exact_state_end_to_end() {
        let root = tempdir().unwrap();
        let name = format!(
            "{}::probe_sync_cli_end_to_end",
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
    #[ignore = "probe: run by sync_cli_pull_push_merge_conflicts_and_project_exact_state_end_to_end"]
    fn probe_sync_cli_end_to_end() {
        let Some(root) = std::env::var_os(PROBE_ENV).map(PathBuf::from) else {
            return;
        };
        let base = root.join("base");
        let skills = root.join("skills");
        let fake_home = root.join("home");
        let profile_skills = root.join("hermes-profile-skills");
        let project_repo = root.join("sample-project");
        fs::create_dir_all(fake_home.join(".claude")).unwrap();
        central_repo::set_runtime_home_dir_override(Some(fake_home));
        central_repo::set_runtime_base_dir_override(Some(base.clone()));
        central_repo::set_runtime_skills_dir_override(Some(skills.clone()));
        fs::create_dir_all(&base).unwrap();
        fs::create_dir_all(&skills).unwrap();
        fs::create_dir_all(&profile_skills).unwrap();
        fs::create_dir_all(&project_repo).unwrap();
        let store = SkillStore::new(&base.join("skills.db")).unwrap();

        // Seed a skill in Hermes profile and adopt it in copy mode (pins base tree).
        let profile_skill = profile_skills.join("notes-skill");
        fs::create_dir_all(&profile_skill).unwrap();
        fs::write(
            profile_skill.join("SKILL.md"),
            "---\nname: notes-skill\n---\nline 1\nline 2\nline 3\n",
        )
        .unwrap();

        let target = inbox_cmd::register_agent_instance_target_internal(
            &store,
            "hermes",
            "profile:syncqa",
            "Hermes (SyncQA)",
            &profile_skills.to_string_lossy(),
            true,
            Some("copy".to_string()),
        )
        .unwrap();
        inbox_cmd::scan_deployment_target_internal(&store, &target.id).unwrap();
        let entry_id = inbox_cmd::list_inbox_items_internal(&store, Some(&target.id), false, false)
            .unwrap()
            .items[0]
            .id
            .clone();
        let adopted = inbox_cmd::adopt_target_entry_internal(&store, &entry_id, None, Some(false), false)
            .unwrap();
        let dep_id = adopted.deployment_id.clone().unwrap();
        let lib_md = PathBuf::from(&adopted.central_path).join("SKILL.md");
        let target_md = PathBuf::from(&adopted.target_path).join("SKILL.md");

        // 1. Target edit -> sync pull --dry-run (no change) -> sync pull (updates library).
        let target_v2 = "---\nname: notes-skill\n---\nline 1\nline 2\nline 3 from target\n";
        fs::write(&target_md, target_v2).unwrap();
        assert_eq!(
            target_sync_cmd::classify_deployment_sync_internal(&store, &dep_id)
                .unwrap()
                .state,
            TargetSyncState::TargetEdited
        );

        run_sync_targets(
            SyncTargetsArgs {
                command: SyncTargetsCommand::Pull {
                    deployment_id: dep_id.clone(),
                    force: false,
                    dry_run: true,
                },
            },
            &store,
            true,
        )
        .unwrap();
        assert_ne!(fs::read_to_string(&lib_md).unwrap(), target_v2);

        run_sync_targets(
            SyncTargetsArgs {
                command: SyncTargetsCommand::Pull {
                    deployment_id: dep_id.clone(),
                    force: false,
                    dry_run: false,
                },
            },
            &store,
            true,
        )
        .unwrap();
        assert_eq!(fs::read_to_string(&lib_md).unwrap(), target_v2);

        // 2. Library edit -> sync push --dry-run (no change) -> sync push (updates target).
        let lib_v3 = "---\nname: notes-skill\n---\nline 1 from lib\nline 2\nline 3 from target\n";
        fs::write(&lib_md, lib_v3).unwrap();
        run_sync_targets(
            SyncTargetsArgs {
                command: SyncTargetsCommand::Push {
                    deployment_id: dep_id.clone(),
                    force: false,
                    dry_run: true,
                },
            },
            &store,
            true,
        )
        .unwrap();
        assert_eq!(fs::read_to_string(&target_md).unwrap(), target_v2);

        run_sync_targets(
            SyncTargetsArgs {
                command: SyncTargetsCommand::Push {
                    deployment_id: dep_id.clone(),
                    force: false,
                    dry_run: false,
                },
            },
            &store,
            true,
        )
        .unwrap();
        assert_eq!(fs::read_to_string(&target_md).unwrap(), lib_v3);

        // 3. Conflicting edit on same line -> sync merge MUST return Err (non-zero exit)!
        let lib_conflict = "---\nname: notes-skill\n---\nline 1 lib-choice\nline 2\nline 3 from target\n";
        let tgt_conflict = "---\nname: notes-skill\n---\nline 1 target-choice\nline 2\nline 3 from target\n";
        fs::write(&lib_md, lib_conflict).unwrap();
        fs::write(&target_md, tgt_conflict).unwrap();

        let err = run_sync_targets(
            SyncTargetsArgs {
                command: SyncTargetsCommand::Merge {
                    deployment_id: dep_id.clone(),
                    keep_library: vec![],
                    keep_target: vec![],
                    dry_run: false,
                },
            },
            &store,
            true,
        )
        .expect_err("unresolved merge conflicts must exit non-zero");
        assert!(err.to_string().contains("unresolved conflict(s)"));
        // Disk must stay untouched (no conflict markers written).
        assert_eq!(fs::read_to_string(&lib_md).unwrap(), lib_conflict);
        assert_eq!(fs::read_to_string(&target_md).unwrap(), tgt_conflict);

        // Dry-run resolution keeps disk untouched; real --keep-target resolves cleanly.
        run_sync_targets(
            SyncTargetsArgs {
                command: SyncTargetsCommand::Merge {
                    deployment_id: dep_id.clone(),
                    keep_library: vec![],
                    keep_target: vec!["SKILL.md".to_string()],
                    dry_run: true,
                },
            },
            &store,
            true,
        )
        .unwrap();
        assert_eq!(fs::read_to_string(&lib_md).unwrap(), lib_conflict);

        run_sync_targets(
            SyncTargetsArgs {
                command: SyncTargetsCommand::Merge {
                    deployment_id: dep_id.clone(),
                    keep_library: vec![],
                    keep_target: vec!["SKILL.md".to_string()],
                    dry_run: false,
                },
            },
            &store,
            true,
        )
        .unwrap();
        assert_eq!(fs::read_to_string(&lib_md).unwrap(), tgt_conflict);
        assert_eq!(fs::read_to_string(&target_md).unwrap(), tgt_conflict);

        // 4. `sync status` with no args, with --target, and with <deployment-id> all work.
        run_sync_targets(
            SyncTargetsArgs {
                command: SyncTargetsCommand::Status {
                    deployment_id: Some(dep_id.clone()),
                    target: None,
                },
            },
            &store,
            true,
        )
        .unwrap();
        run_sync_targets(
            SyncTargetsArgs {
                command: SyncTargetsCommand::Status {
                    deployment_id: None,
                    target: Some("profile:syncqa".to_string()),
                },
            },
            &store,
            true,
        )
        .unwrap();
        run_sync_targets(
            SyncTargetsArgs {
                command: SyncTargetsCommand::Status {
                    deployment_id: None,
                    target: None,
                },
            },
            &store,
            true,
        )
        .unwrap();

        // 5. `projects show` exposes additive `deployment_id` and `exact_sync_state`!
        store.set_setting("sync_mode", "copy").unwrap();
        let proj = project_cmd::add_project_internal(&store, project_repo.to_string_lossy().to_string())
            .unwrap();
        let skill_id = adopted.skill_id.clone().unwrap();
        let proj_skill_dir = project_repo.join(".claude/skills/notes-skill");
        let plan = project_cmd::plan_project_deploy(
            &store,
            &proj.id,
            &[skill_id],
            &["claude_code".to_string()],
        )
        .unwrap();
        project_cmd::apply_project_deploy(&store, &plan).unwrap();

        let show_in_sync = show_project(&store, &proj.id, None).unwrap();
        assert_eq!(show_in_sync.skills.len(), 1);
        assert!(show_in_sync.skills[0].deployment_id.is_some());
        assert_eq!(
            show_in_sync.skills[0].exact_sync_state.as_deref(),
            Some("in_sync")
        );

        // Edit project copy -> exact_sync_state becomes `target_edited` (base tree pinned!).
        fs::write(
            proj_skill_dir.join("SKILL.md"),
            "---\nname: notes-skill\n---\nproject edit\n",
        )
        .unwrap();
        let show_edited = show_project(&store, &proj.id, None).unwrap();
        assert_eq!(
            show_edited.skills[0].exact_sync_state.as_deref(),
            Some("target_edited")
        );
    }
}
