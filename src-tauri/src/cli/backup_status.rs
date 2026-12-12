use super::git_backup;
use anyhow::Result;
use std::fmt::Write;
use std::path::Path;

pub fn render(dir: &Path, json: bool) -> Result<String> {
    let status = git_backup::get_status(dir)?;
    if json {
        return Ok(serde_json::to_string(&status)?);
    }
    let waiting = status
        .commits_waiting
        .map(|n| n.to_string())
        .unwrap_or_else(|| "unknown".into());
    let mut output = format!(
        "Backup status: {}\nRemote: {}\nBranch: {}\nUncommitted changes: {}\nCommits waiting: {}\nCommits behind: {}",
        status.upstream_health, status.remote_url.as_deref().unwrap_or("none"),
        status.branch.as_deref().unwrap_or("none"), status.has_changes, waiting, status.behind
    );
    let history = &status.push_history;
    write!(
        output,
        "\nConsecutive failed pushes: {}",
        history.consecutive_push_failures
    )?;
    match &status.last_remote_contact {
        Some(contact) => write!(
            output,
            "\nLast contact credential: {} ({}, {})",
            contact.credential_source.as_str(),
            if contact.succeeded {
                "succeeded"
            } else {
                "failed"
            },
            contact.at
        )?,
        None => output.push_str("\nLast contact credential: unknown"),
    }
    for (label, value) in [
        ("Last successful push", &history.last_push_success_at),
        ("Last failed push", &history.last_push_failure_at),
        ("Push error", &history.last_push_error),
        ("Last commit", &status.last_commit),
        ("Last commit time", &status.last_commit_time),
        ("Snapshot", &status.current_snapshot_tag),
        ("Restored from", &status.restored_from_tag),
    ] {
        if let Some(value) = value {
            write!(output, "\n{label}: {value}")?;
        }
    }
    Ok(output)
}
