//! `skills checkpoint` and `skills revert` (sm-w5y.2): CLI surface for
//! universal checkpoint baselines and safe staged reverts.
//!
//! All core logic lives in `app_lib::core::baseline`; this module handles CLI
//! argument parsing, dispatch, and JSON/human output.

use super::*;
use app_lib::core::baseline;

#[derive(Args, Debug)]
pub(crate) struct CheckpointArgs {
    /// Skill ref (id / name / dir basename / central path). Omit with --seed-missing.
    #[arg(required_unless_present = "seed_missing", conflicts_with = "seed_missing")]
    pub reference: Option<String>,
    /// Optional summary note explaining the checkpoint
    #[arg(long, conflicts_with = "seed_missing")]
    pub note: Option<String>,
    /// Seed initial checkpoint baselines for all legacy local/import skills lacking one
    #[arg(long)]
    pub seed_missing: bool,
    /// Preview what would be checkpointed or seeded without writing anything
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Args, Debug)]
pub(crate) struct RevertArgs {
    /// Skill ref (id / name / dir basename / central path)
    pub reference: String,
    /// Revert only the given relative file path(s); repeat for multiple files
    #[arg(long = "file", value_name = "REL_PATH")]
    pub files: Vec<String>,
    /// Preview which files would be restored, added, or deleted without touching disk
    #[arg(long)]
    pub dry_run: bool,
}

pub(crate) fn run_checkpoint(
    store: &SkillStore,
    args: CheckpointArgs,
    json: bool,
) -> anyhow::Result<()> {
    if args.seed_missing {
        let report = baseline::seed_missing_local_checkpoints(store, args.dry_run)?;
        print_json(&report, json);
        if report.failed > 0 {
            anyhow::bail!(
                "checkpoint seeding failed for {} skill(s); see report above for details",
                report.failed
            );
        }
        return Ok(());
    }
    let reference = args
        .reference
        .context("a skill reference is required (or pass --seed-missing)")?;
    let skill = resolve_skill(store, &reference)?;
    let result = baseline::accept_checkpoint(store, &skill.id, args.note.as_deref(), args.dry_run)?;
    print_json(&result, json);
    Ok(())
}

pub(crate) fn run_revert(store: &SkillStore, args: RevertArgs, json: bool) -> anyhow::Result<()> {
    let skill = resolve_skill(store, &args.reference)?;
    let paths = (!args.files.is_empty()).then_some(args.files.as_slice());
    let result = baseline::revert_to_baseline(store, &skill.id, paths, args.dry_run)?;
    print_json(&result, json);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use app_lib::core::baseline::{LocalState, Origin};
    use app_lib::core::skill_store::SkillRecord;
    use std::fs;
    use std::process::Command;
    use tempfile::tempdir;

    const PROBE_ENV: &str = "SKILLS_MANAGER_CLI_CHECKPOINTS_PROBE";

    fn parse(args: &[&str]) -> Result<SkillsCommand, clap::Error> {
        let mut full = vec!["skills-manager-cli", "skills"];
        full.extend_from_slice(args);
        match Cli::try_parse_from(full).map(|cli| cli.command) {
            Ok(Commands::Skills(SkillsArgs { command })) => Ok(command),
            Ok(other) => panic!("unexpected command {other:?}"),
            Err(err) => Err(err),
        }
    }

    #[test]
    fn checkpoint_and_revert_commands_parse() {
        assert!(matches!(
            parse(&["checkpoint", "my-skill", "--note", "reviewed edits", "--dry-run"]).unwrap(),
            SkillsCommand::Checkpoint(CheckpointArgs {
                reference: Some(r),
                note: Some(n),
                seed_missing: false,
                dry_run: true,
            }) if r == "my-skill" && n == "reviewed edits"
        ));
        assert!(matches!(
            parse(&["checkpoint", "--seed-missing", "--dry-run"]).unwrap(),
            SkillsCommand::Checkpoint(CheckpointArgs {
                reference: None,
                note: None,
                seed_missing: true,
                dry_run: true,
            })
        ));
        assert!(parse(&["checkpoint"]).is_err(), "reference or --seed-missing required");
        assert!(
            parse(&["checkpoint", "my-skill", "--seed-missing"]).is_err(),
            "cannot pass both reference and --seed-missing"
        );
        assert!(
            parse(&["checkpoint", "--seed-missing", "--note", "x"]).is_err(),
            "--note conflicts with --seed-missing"
        );

        assert!(matches!(
            parse(&["revert", "my-skill", "--file", "SKILL.md", "--file", "refs/a.md", "--dry-run"]).unwrap(),
            SkillsCommand::Revert(RevertArgs {
                reference,
                files,
                dry_run: true,
            }) if reference == "my-skill" && files == vec!["SKILL.md", "refs/a.md"]
        ));
        assert!(matches!(
            parse(&["revert", "my-skill"]).unwrap(),
            SkillsCommand::Revert(RevertArgs {
                reference,
                files,
                dry_run: false,
            }) if reference == "my-skill" && files.is_empty()
        ));
    }

    #[test]
    fn checkpoint_revert_and_status_end_to_end_on_scratch_library() {
        let root = tempdir().unwrap();
        let name = format!(
            "{}::probe_checkpoint_revert_and_status",
            module_path!().split_once("::").unwrap().1
        );
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &name, "--ignored", "--nocapture", "--test-threads=1"])
            .env(PROBE_ENV, root.path())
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
    #[ignore = "probe: run by checkpoint_revert_and_status_end_to_end_on_scratch_library in a child process"]
    fn probe_checkpoint_revert_and_status() {
        let Some(root) = std::env::var_os(PROBE_ENV).map(PathBuf::from) else {
            return;
        };
        let base = root.join("base");
        let skills = root.join("skills");
        central_repo::set_runtime_base_dir_override(Some(base.clone()));
        central_repo::set_runtime_skills_dir_override(Some(skills.clone()));
        fs::create_dir_all(&base).unwrap();
        fs::create_dir_all(&skills).unwrap();
        let store = SkillStore::new(&base.join("skills.db")).unwrap();

        // Legacy unseeded import skill -> untracked in `skills status` until seeded.
        let legacy_dir = skills.join("legacy-import");
        fs::create_dir_all(&legacy_dir).unwrap();
        fs::write(legacy_dir.join("SKILL.md"), "---\nname: legacy-import\n---\nv1\n").unwrap();
        store
            .insert_skill(&SkillRecord {
                id: "legacy-id".to_string(),
                name: "legacy-import".to_string(),
                description: None,
                source_type: "import".to_string(),
                source_ref: None,
                source_ref_resolved: None,
                source_subpath: None,
                source_branch: None,
                source_revision: None,
                remote_revision: None,
                central_path: legacy_dir.to_string_lossy().to_string(),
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

        let status_unseeded = skill_status(&store, "legacy-import").unwrap();
        assert!(status_unseeded.baseline.is_none());
        assert_eq!(
            status_unseeded.local_changes.as_ref().unwrap().state,
            LocalState::Untracked
        );

        // Seed via checkpoint --seed-missing (dry-run first, then real).
        let seed_dry = baseline::seed_missing_local_checkpoints(&store, true).unwrap();
        assert_eq!(seed_dry.seeded, 1);
        assert!(skill_status(&store, "legacy-import").unwrap().baseline.is_none());

        let seed_real = baseline::seed_missing_local_checkpoints(&store, false).unwrap();
        assert_eq!(seed_real.seeded, 1);

        let status_seeded = skill_status(&store, "legacy-import").unwrap();
        let seeded_base = status_seeded.baseline.as_ref().expect("checkpoint baseline");
        assert_eq!(seeded_base.origin, Origin::Checkpoint);
        assert_eq!(
            status_seeded.local_changes.as_ref().unwrap().state,
            LocalState::Clean
        );

        // Edit in place -> status shows Changed.
        fs::write(legacy_dir.join("SKILL.md"), "---\nname: legacy-import\n---\nv2\n").unwrap();
        let status_edited = skill_status(&store, "legacy-import").unwrap();
        assert_eq!(
            status_edited.local_changes.as_ref().unwrap().state,
            LocalState::Changed
        );

        // Accept checkpoint with a note -> status shows Clean + checkpoint_note.
        let accepted = baseline::accept_checkpoint(
            &store,
            "legacy-id",
            Some("accepted hermes refinement"),
            false,
        )
        .unwrap();
        assert_eq!(accepted.checkpoint_note.as_deref(), Some("accepted hermes refinement"));

        let status_after_cp = skill_status(&store, "legacy-import").unwrap();
        assert_eq!(
            status_after_cp.baseline.as_ref().unwrap().checkpoint_note.as_deref(),
            Some("accepted hermes refinement")
        );
        assert_eq!(
            status_after_cp.local_changes.as_ref().unwrap().state,
            LocalState::Clean
        );

        // Edit again, dry-run revert, then real revert -> restored to v2.
        fs::write(legacy_dir.join("SKILL.md"), "---\nname: legacy-import\n---\nv3-bad\n").unwrap();
        let revert_dry = baseline::revert_to_baseline(
            &store,
            "legacy-id",
            Some(&["SKILL.md".to_string()]),
            true,
        )
        .unwrap();
        assert_eq!(revert_dry.restored_files, vec!["SKILL.md"]);
        assert!(fs::read_to_string(legacy_dir.join("SKILL.md")).unwrap().contains("v3-bad"));

        let revert_real = baseline::revert_to_baseline(
            &store,
            "legacy-id",
            Some(&["SKILL.md".to_string()]),
            false,
        )
        .unwrap();
        assert_eq!(revert_real.restored_files, vec!["SKILL.md"]);
        assert_eq!(
            fs::read_to_string(legacy_dir.join("SKILL.md")).unwrap(),
            "---\nname: legacy-import\n---\nv2\n"
        );
        assert_eq!(
            skill_status(&store, "legacy-import")
                .unwrap()
                .local_changes
                .unwrap()
                .state,
            LocalState::Clean
        );
    }

    #[test]
    fn codex22_cli_seed_missing_exits_nonzero_on_per_skill_failure_json_and_plain() {
        let root = tempdir().unwrap();
        let name = format!(
            "{}::probe_seed_missing_nonzero_exit",
            module_path!().split_once("::").unwrap().1
        );
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &name, "--ignored", "--nocapture", "--test-threads=1"])
            .env(PROBE_ENV, root.path())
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
    #[ignore = "probe: run by codex22_cli_seed_missing_exits_nonzero_on_per_skill_failure_json_and_plain"]
    fn probe_seed_missing_nonzero_exit() {
        let Some(root) = std::env::var_os(PROBE_ENV).map(PathBuf::from) else {
            return;
        };
        let base = root.join("base");
        let skills = root.join("skills");
        central_repo::set_runtime_base_dir_override(Some(base.clone()));
        central_repo::set_runtime_skills_dir_override(Some(skills.clone()));
        fs::create_dir_all(&base).unwrap();
        fs::create_dir_all(&skills).unwrap();
        let store = SkillStore::new(&base.join("skills.db")).unwrap();

        let good_dir = skills.join("good-local");
        fs::create_dir_all(&good_dir).unwrap();
        fs::write(good_dir.join("SKILL.md"), "---\nname: good-local\n---\nv1\n").unwrap();
        let missing_dir = skills.join("missing-local");
        for (id, dir) in [("good-id", &good_dir), ("missing-id", &missing_dir)] {
            store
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

        // Both JSON (`json = true`) and plain (`json = false`) modes must fail
        // with a non-zero outcome when `report.failed > 0`, after printing the report.
        for (json_mode, dry_run) in [(true, true), (false, true), (true, false), (false, false)] {
            let err = run_checkpoint(
                &store,
                CheckpointArgs {
                    reference: None,
                    note: None,
                    seed_missing: true,
                    dry_run,
                },
                json_mode,
            )
            .expect_err("seed_missing with failed > 0 must return Err");
            assert!(
                err.to_string().contains("failed for 1 skill(s)"),
                "json={json_mode}, dry_run={dry_run}: {err}"
            );
        }

        // Good skill was still seeded during the non-dry-run pass while missing failed.
        assert!(baseline::load_checkpoint("good-id").unwrap().is_some());
        assert!(baseline::load_checkpoint("missing-id").unwrap().is_none());
    }
}
