//! `skills-manager-cli health` (sm-2eo.7) through the production parser and
//! `finish_cli`. The exit code is checked in a child test process, so it is
//! the process's own.
//!
//! These probes open no library. The report and the outcome each exit code
//! stands for are tested against scratch libraries in
//! `core::health_report::tests`, through the same `cli/health.rs`.

use super::*;
use std::process::Command;

const CASE_ENV: &str = "SKILLS_MANAGER_CLI_HEALTH_CASE";

#[test]
fn health_takes_skills_root_json_and_check() {
    let cli = Cli::try_parse_from([
        "skills-manager-cli",
        "--skills-root",
        "checkout",
        "--json",
        "health",
        "--check",
    ])
    .unwrap();
    assert!(cli.json);
    assert_eq!(cli.skills_root.as_deref(), Some(Path::new("checkout")));
    let Commands::Health(args) = cli.command else {
        panic!("not the health command")
    };
    assert!(args.check);

    let cli = Cli::try_parse_from(["skills-manager-cli", "health"]).unwrap();
    let Commands::Health(args) = cli.command else {
        panic!("not the health command")
    };
    assert!(!args.check, "offline unless asked");
}

/// The exit code and standard error of `skills-manager-cli --json health`
/// when the command ends as `case` says.
fn finish(case: &str) -> (Option<i32>, String) {
    let probe = format!("{}::exit_probe", module_path!().split_once("::").unwrap().1);
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            &probe,
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CASE_ENV, case)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    (output.status.code(), stderr)
}

#[test]
fn health_exits_zero_three_or_one_and_two_for_a_bad_argument() {
    assert_eq!(finish("healthy").0, Some(0));

    let (code, stderr) = finish("needs_owner");
    assert_eq!(code, Some(3), "{stderr}");
    assert!(
        stderr.contains("Owner action required: 2 group(s) of skills and the backup."),
        "{stderr}"
    );

    let (code, stderr) = finish("cannot_run");
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("Failed to initialize database"), "{stderr}");

    assert_eq!(finish("bad_argument").0, Some(2));
}

#[test]
#[ignore = "run by health_exits_zero_three_or_one_and_two_for_a_bad_argument in its own process"]
fn exit_probe() {
    let Ok(case) = std::env::var(CASE_ENV) else {
        return;
    };
    let extra = if case == "bad_argument" {
        "--nope"
    } else {
        "--check"
    };
    let parsed = Cli::try_parse_from(["skills-manager-cli", "--json", "health", extra]);
    finish_cli(parsed, true, |cli| {
        let Commands::Health(_) = cli.command else {
            unreachable!()
        };
        match case.as_str() {
            "healthy" => Ok(()),
            "needs_owner" => Err(anyhow::Error::msg(health_cli::NeedsOwner::new(
                "2 group(s) of skills and the backup".to_string(),
            ))),
            _ => Err(anyhow::anyhow!("Failed to initialize database")),
        }
    });
    std::process::exit(0);
}
