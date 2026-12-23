//! `inbox` CLI command family (`sm-w5y.6`): list, adopt, and ignore unmanaged
//! skills discovered inside deployment targets.
//!
//! All core behavior lives in `app_lib::commands::inbox`; this module handles
//! argument parsing, target resolution, dispatch, and JSON/human output.

use super::*;
use app_lib::commands::inbox as inbox_cmd;
use app_lib::core::target_registry::{OwnershipClass, UserDisposition};

#[derive(Args, Debug)]
pub(crate) struct InboxArgs {
    #[command(subcommand)]
    pub command: InboxCommand,
}

#[derive(Subcommand, Debug)]
pub(crate) enum InboxCommand {
    /// List unmanaged target entries awaiting review.
    List {
        /// Filter to one deployment target (id, agent key, instance key, or display name).
        #[arg(long)]
        target: Option<String>,
        /// Include untouched vendor-bundled skills (hidden by default).
        #[arg(long)]
        include_bundled: bool,
        /// Include entries marked `ignored` or `external_owned`.
        #[arg(long)]
        include_ignored: bool,
    },
    /// Adopt an unmanaged real skill directory into the central library and bind it in place.
    Adopt {
        /// Inbox entry id (from `inbox list`).
        entry_id: String,
        /// Override the destination skill slug in the central library.
        #[arg(long)]
        name: Option<String>,
        /// Bind the originating target path as a directory symlink (fails if disallowed).
        #[arg(long, conflicts_with = "copy")]
        link: bool,
        /// Keep the originating target path as a copy-mode deployment.
        #[arg(long, conflicts_with = "link")]
        copy: bool,
        /// Validate safety, containment, collision, and mode rules without touching disk or SQLite.
        #[arg(long)]
        dry_run: bool,
    },
    /// Dismiss an inbox entry so future scans keep it out of the default review queue.
    Ignore {
        /// Inbox entry id (from `inbox list`).
        entry_id: String,
        /// Mark as `external_owned` (third-party managed) instead of `ignored`.
        #[arg(long)]
        external_owned: bool,
        /// Preview disposition change without mutating SQLite.
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Debug, Serialize)]
pub(crate) struct InboxIgnoreReport {
    pub ok: bool,
    pub dry_run: bool,
    pub entry_id: String,
    pub target_id: String,
    pub relative_path: String,
    pub ownership_class: OwnershipClass,
    pub user_disposition: UserDisposition,
}

pub(crate) fn run_inbox(args: InboxArgs, store: &SkillStore, json: bool) -> anyhow::Result<()> {
    app_lib::core::target_registry::hermes_profiles::with_wsl_probe_pass(|| {
        run_inbox_in_pass(args, store, json)
    })
}

fn run_inbox_in_pass(args: InboxArgs, store: &SkillStore, json: bool) -> anyhow::Result<()> {
    match args.command {
        InboxCommand::List {
            target,
            include_bundled,
            include_ignored,
        } => {
            let target_id = match target {
                Some(raw) => Some(targets_cli::resolve_target_ref(store, &raw)?.id),
                None => None,
            };
            let list = inbox_cmd::list_inbox_items_internal(
                store,
                target_id.as_deref(),
                include_bundled,
                include_ignored,
            )
            .map_err(map_app_err)?;
            print_json(&list, json);
        }
        InboxCommand::Adopt {
            entry_id,
            name,
            link,
            copy,
            dry_run,
        } => {
            let prefer_link = if link {
                Some(true)
            } else if copy {
                Some(false)
            } else {
                None
            };
            let result = inbox_cmd::adopt_target_entry_internal(
                store,
                entry_id.trim(),
                name,
                prefer_link,
                dry_run,
            )
            .map_err(map_app_err)?;
            print_json(&result, json);
        }
        InboxCommand::Ignore {
            entry_id,
            external_owned,
            dry_run,
        } => {
            let disposition = if external_owned {
                UserDisposition::ExternalOwned
            } else {
                UserDisposition::Ignored
            };
            let entry_id = entry_id.trim();
            let report = if dry_run {
                let existing = store
                    .get_target_entry(entry_id)?
                    .ok_or_else(|| anyhow!("inbox entry not found: {entry_id}"))?;
                let ownership_class = if disposition == UserDisposition::ExternalOwned {
                    OwnershipClass::ThirdParty
                } else {
                    existing.ownership_class
                };
                InboxIgnoreReport {
                    ok: true,
                    dry_run: true,
                    entry_id: existing.id,
                    target_id: existing.target_id,
                    relative_path: existing.relative_path,
                    ownership_class,
                    user_disposition: disposition,
                }
            } else {
                let updated =
                    inbox_cmd::set_inbox_entry_disposition_internal(store, entry_id, disposition)
                        .map_err(map_app_err)?;
                InboxIgnoreReport {
                    ok: true,
                    dry_run: false,
                    entry_id: updated.id,
                    target_id: updated.target_id,
                    relative_path: updated.relative_path,
                    ownership_class: updated.ownership_class,
                    user_disposition: updated.user_disposition,
                }
            };
            print_json(&report, json);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::process::Command;
    use tempfile::tempdir;

    const PROBE_ENV: &str = "SKILLS_MANAGER_CLI_INBOX_PROBE";

    fn parse(args: &[&str]) -> Result<InboxCommand, clap::Error> {
        let mut full = vec!["skills-manager-cli", "inbox"];
        full.extend_from_slice(args);
        match Cli::try_parse_from(full).map(|cli| cli.command) {
            Ok(Commands::Inbox(InboxArgs { command })) => Ok(command),
            Ok(other) => panic!("unexpected command {other:?}"),
            Err(err) => Err(err),
        }
    }

    #[test]
    fn inbox_commands_parse() {
        assert!(matches!(
            parse(&["list", "--target", "hermes", "--include-bundled", "--include-ignored"]).unwrap(),
            InboxCommand::List {
                target: Some(t),
                include_bundled: true,
                include_ignored: true,
            } if t == "hermes"
        ));
        assert!(matches!(
            parse(&["adopt", "entry-1", "--name", "custom-slug", "--copy", "--dry-run"]).unwrap(),
            InboxCommand::Adopt {
                entry_id,
                name: Some(slug),
                link: false,
                copy: true,
                dry_run: true,
            } if entry_id == "entry-1" && slug == "custom-slug"
        ));
        assert!(
            parse(&["adopt", "entry-1", "--link", "--copy"]).is_err(),
            "--link and --copy must conflict"
        );
        assert!(matches!(
            parse(&["ignore", "entry-2", "--external-owned", "--dry-run"]).unwrap(),
            InboxCommand::Ignore {
                entry_id,
                external_owned: true,
                dry_run: true,
            } if entry_id == "entry-2"
        ));
    }

    #[test]
    fn inbox_cli_adopt_and_ignore_dry_run_parity_on_scratch_library() {
        let root = tempdir().unwrap();
        let name = format!(
            "{}::probe_inbox_cli_end_to_end",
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
    #[ignore = "probe: run by inbox_cli_adopt_and_ignore_dry_run_parity_on_scratch_library"]
    fn probe_inbox_cli_end_to_end() {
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

        let authored = profile_skills.join("taught/smart-home-stack");
        fs::create_dir_all(&authored).unwrap();
        fs::write(
            authored.join("SKILL.md"),
            "---\nname: smart-home-stack\ndescription: smart home\n---\nbody v1\n",
        )
        .unwrap();

        let ignored_dir = profile_skills.join("noise-skill");
        fs::create_dir_all(&ignored_dir).unwrap();
        fs::write(
            ignored_dir.join("SKILL.md"),
            "---\nname: noise-skill\n---\nnoise\n",
        )
        .unwrap();

        let target = inbox_cmd::register_agent_instance_target_internal(
            &store,
            "hermes",
            "profile:lumen",
            "Hermes (Lumen)",
            &profile_skills.to_string_lossy(),
            true,
            Some("copy".to_string()),
        )
        .unwrap();
        inbox_cmd::scan_deployment_target_internal(&store, &target.id).unwrap();

        let listed = inbox_cmd::list_inbox_items_internal(&store, Some(&target.id), false, false)
            .unwrap();
        assert_eq!(listed.items.len(), 2);

        let adopt_entry = listed
            .items
            .iter()
            .find(|i| i.relative_path == "taught/smart-home-stack")
            .unwrap()
            .id
            .clone();
        let ignore_entry = listed
            .items
            .iter()
            .find(|i| i.relative_path == "noise-skill")
            .unwrap()
            .id
            .clone();

        // 1. inbox list succeeds in JSON mode.
        run_inbox(
            InboxArgs {
                command: InboxCommand::List {
                    target: Some("lumen".to_string()),
                    include_bundled: false,
                    include_ignored: false,
                },
            },
            &store,
            true,
        )
        .unwrap();

        // 2. inbox ignore --dry-run leaves DB untouched; real ignore updates disposition.
        run_inbox(
            InboxArgs {
                command: InboxCommand::Ignore {
                    entry_id: ignore_entry.clone(),
                    external_owned: true,
                    dry_run: true,
                },
            },
            &store,
            true,
        )
        .unwrap();
        assert_eq!(
            store.get_target_entry(&ignore_entry).unwrap().unwrap().user_disposition,
            UserDisposition::Inbox
        );

        run_inbox(
            InboxArgs {
                command: InboxCommand::Ignore {
                    entry_id: ignore_entry.clone(),
                    external_owned: true,
                    dry_run: false,
                },
            },
            &store,
            true,
        )
        .unwrap();
        let after_ignore = store.get_target_entry(&ignore_entry).unwrap().unwrap();
        assert_eq!(after_ignore.user_disposition, UserDisposition::ExternalOwned);
        assert_eq!(after_ignore.ownership_class, OwnershipClass::ThirdParty);

        // 3. inbox adopt --dry-run leaves disk and DB untouched.
        run_inbox(
            InboxArgs {
                command: InboxCommand::Adopt {
                    entry_id: adopt_entry.clone(),
                    name: None,
                    link: false,
                    copy: true,
                    dry_run: true,
                },
            },
            &store,
            true,
        )
        .unwrap();
        assert!(store.get_all_skills().unwrap().is_empty());
        assert!(!skills.join("smart-home-stack").exists());
        assert!(store.get_target_entry(&adopt_entry).unwrap().is_some());

        // 4. Real inbox adopt --copy adopts skill, preserves nested path, pins base tree.
        run_inbox(
            InboxArgs {
                command: InboxCommand::Adopt {
                    entry_id: adopt_entry.clone(),
                    name: None,
                    link: false,
                    copy: true,
                    dry_run: false,
                },
            },
            &store,
            true,
        )
        .unwrap();
        assert_eq!(store.get_all_skills().unwrap().len(), 1);
        assert!(skills.join("smart-home-stack/SKILL.md").is_file());
        assert!(store.get_target_entry(&adopt_entry).unwrap().is_none());
        let deps = store.list_deployments_for_target(&target.id).unwrap();
        assert_eq!(deps.len(), 1);
        assert_eq!(deps[0].relative_path, "taught/smart-home-stack");
        assert!(deps[0].deployed_tree_oid.is_some());
    }
}
