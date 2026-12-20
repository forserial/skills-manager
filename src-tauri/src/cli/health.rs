//! `skills-manager-cli health` (sm-2eo.7): the Health view's report, plain or
//! JSON. The desktop app renders the same `health_report` value.
use super::health_report::{
    self, ContactScope, HealthReport, OwnerGroup, RemoteHealth, RemoteRole, SuggestedSource,
};
use super::SkillStore;
use anyhow::Result;
use std::fmt::Write;

/// Exit codes, as `skills update` has them (sm-2eo.1): 0 when nothing needs
/// the owner, these two otherwise.
pub const EXIT_CANNOT_RUN: i32 = 1;
pub const EXIT_NEEDS_OWNER: i32 = 3;

/// The command ran and something needs the owner.
#[derive(Debug)]
pub struct NeedsOwner(String);

impl NeedsOwner {
    /// `summary` says what needs the owner.
    pub fn new(summary: String) -> Self {
        Self(summary)
    }

    pub fn of(report: &HealthReport) -> Self {
        Self::new(owner_summary(report))
    }
}

impl std::fmt::Display for NeedsOwner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Owner action required: {}. See the health report.",
            self.0
        )
    }
}

/// The report, rendered for printing.
pub struct Rendered {
    pub output: String,
    pub report: HealthReport,
}

impl Rendered {
    /// `Err(NeedsOwner)` when something needs the owner, so the process exits
    /// with [`EXIT_NEEDS_OWNER`] after the report is printed.
    pub fn finish(&self) -> Result<()> {
        if self.report.needs_owner {
            anyhow::bail!(NeedsOwner::of(&self.report));
        }
        Ok(())
    }
}

/// Build the report, from what is on record unless `check` asks to check the
/// sources and the backup remote first, and render it.
pub fn run(store: &SkillStore, check: bool, json: bool) -> Result<Rendered> {
    let report = if check {
        health_report::check_and_build(store)
    } else {
        health_report::build(store)
    }
    .map_err(|err| anyhow::anyhow!(err.message))?;
    let output = if json {
        serde_json::to_string(&report)?
    } else {
        render_plain(&report)
    };
    Ok(Rendered { output, report })
}

/// The exit code for an error the command ended with.
pub fn exit_code_for(err: &anyhow::Error) -> i32 {
    if err.is::<NeedsOwner>() {
        EXIT_NEEDS_OWNER
    } else {
        EXIT_CANNOT_RUN
    }
}

/// What needs the owner, as one phrase.
fn owner_summary(report: &HealthReport) -> String {
    let updates = &report.updates;
    let mut parts = Vec::new();
    if !updates.groups.is_empty() {
        parts.push(format!("{} group(s) of skills", updates.groups.len()));
    }
    if !updates.unrecorded_checks.is_empty() {
        parts.push(format!(
            "{} check(s) that could not be recorded",
            updates.unrecorded_checks.len()
        ));
    }
    if report.backup.needs_owner {
        parts.push("the backup".to_string());
    }
    if report.legacy_adoption.is_some() {
        parts.push("the old library".to_string());
    }
    if !report.preset_drift.composition_diagnostics.is_empty() {
        parts.push(format!(
            "{} preset composition issue(s)",
            report.preset_drift.composition_diagnostics.len()
        ));
    } else if report.preset_drift.inspection_error.is_some() {
        parts.push("preset drift inspection failed".to_string());
    }
    parts.join(" and ")
}

pub fn render_plain(report: &HealthReport) -> String {
    let mut out = String::new();
    let headline = if report.needs_owner {
        format!("Health: needs the owner ({})", owner_summary(report))
    } else {
        "Health: nothing needs the owner".to_string()
    };
    let source = if report.checked {
        "checked the sources and the backup remote first"
    } else {
        "recorded state, no network"
    };
    let _ = writeln!(out, "{headline}\nFrom: {source}, {}", report.generated_at);

    render_legacy_adoption(&mut out, report);
    render_updates(&mut out, report);
    render_backup(&mut out, report);
    render_remotes(&mut out, &report.remotes);
    render_rounds(&mut out, report);
    render_local_edits(&mut out, report);
    render_deployment_integrity(&mut out, report);
    render_preset_drift(&mut out, report);
    out.trim_end().to_string()
}

fn render_legacy_adoption(out: &mut String, report: &HealthReport) {
    let Some(legacy) = &report.legacy_adoption else {
        return;
    };
    let _ = writeln!(
        out,
        "\nThe old library {} is still being taken in; sync metadata is not reindexed until \
         it is all in.",
        legacy.legacy_root
    );
    if !legacy.skills_left.is_empty() {
        let _ = writeln!(
            out,
            "  Skills still in it: {}",
            legacy.skills_left.join(", ")
        );
    }
}

fn render_updates(out: &mut String, report: &HealthReport) {
    let updates = &report.updates;
    let counts: Vec<String> = updates
        .counts
        .iter()
        .filter(|(_, count)| **count > 0)
        .map(|(state, count)| format!("{} {count}", state.as_str()))
        .collect();
    let _ = writeln!(
        out,
        "\nUpdates: {} skill(s); {}",
        updates.total,
        if counts.is_empty() {
            "none".to_string()
        } else {
            counts.join(", ")
        }
    );
    for group in &updates.groups {
        render_group(out, group);
    }
    if !updates.unrecorded_checks.is_empty() {
        let _ = writeln!(
            out,
            "  ! {} check(s) could not be recorded; the record still says what an older check found",
            updates.unrecorded_checks.len()
        );
        for check in &updates.unrecorded_checks {
            let _ = writeln!(out, "    - {} ({}): {}", check.name, check.id, check.error);
        }
    }
    for pinned in &updates.pinned_in_source_state {
        let _ = writeln!(
            out,
            "  Pinned beside {}: {}{}",
            pinned.source_state.as_str(),
            pinned.name,
            switch_hints(&pinned.suggested_sources)
        );
    }
}

/// `; could switch to <address> [<subpath>] [on branch <branch>]` for each
/// suggestion, saying when its folder and branch are to be confirmed first.
fn switch_hints(suggestions: &[SuggestedSource]) -> String {
    let mut hints = String::new();
    for suggestion in suggestions {
        let _ = write!(hints, "; could switch to {}", suggestion.git_url);
        if let Some(subpath) = &suggestion.subpath {
            let _ = write!(hints, " {subpath}");
        }
        if let Some(branch) = &suggestion.branch {
            let _ = write!(hints, " on branch {branch}");
        }
        if suggestion.location_unverified {
            hints.push_str(" (confirm its folder and branch)");
        }
    }
    hints
}

fn render_group(out: &mut String, group: &OwnerGroup) {
    let from = group.repository.as_ref().map_or_else(
        || "local skills".to_string(),
        |repository| repository.url.clone(),
    );
    let _ = write!(
        out,
        "  ! {}: {} skill(s) from {from}",
        group.cause.as_str(),
        group.skills.len()
    );
    if let Some(since) = &group.since {
        let _ = write!(out, ", since {since}");
    } else if let Some(checked) = &group.last_checked_at {
        let _ = write!(out, ", last checked {checked}");
    }
    out.push('\n');
    if let Some(error) = &group.error {
        let _ = writeln!(out, "    Error: {error}");
    }
    if let Some(retry) = &group.next_retry_at {
        let _ = writeln!(out, "    Automatic reads wait until: {retry}");
    }
    for skill in &group.skills {
        let mut line = format!("    - {} ({})", skill.name, skill.id);
        if let Some(hold) = &skill.hold {
            line.push_str(if hold.automatic {
                "; held by an automatic round"
            } else {
                "; held"
            });
            if let Some(revision) = &hold.remote_revision {
                let _ = write!(line, " at {}", &revision[..revision.len().min(12)]);
            }
        }
        line.push_str(&switch_hints(&skill.suggested_sources));
        let _ = writeln!(out, "{line}");
    }
    let actions: Vec<&str> = group.actions.iter().map(|action| action.as_str()).collect();
    let _ = writeln!(out, "    Actions: {}", actions.join(", "));
}

fn render_backup(out: &mut String, report: &HealthReport) {
    let backup = &report.backup;
    let verdict = if backup.needs_owner {
        " — needs the owner"
    } else if !backup.configured {
        " — not configured"
    } else {
        ""
    };
    let _ = writeln!(out, "\nBackup: {}{verdict}", backup.status);
    let waiting = backup
        .commits_waiting
        .map_or_else(|| "unknown".to_string(), |count| count.to_string());
    let credential = backup.credential_source.map(|source| {
        let outcome = match backup.last_contact_succeeded {
            Some(true) => ", succeeded",
            Some(false) => ", failed",
            None => "",
        };
        format!("{}{outcome}", source.as_str())
    });
    let order = backup
        .prefer_stored_token
        .then(|| "stored token first, then the credential helpers".to_string());
    for (label, value) in [
        ("Remote", backup.remote_url.clone()),
        ("Branch", backup.branch.clone()),
        ("Last successful push", backup.last_successful_push.clone()),
        ("Last failed push", backup.last_failed_push.clone()),
        ("Commits waiting", backup.configured.then_some(waiting)),
        ("Last contact credential", credential),
        ("Credential order", order.filter(|_| backup.configured)),
        ("Error", backup.last_error.clone()),
        ("Check could not fetch", backup.fetch_error.clone()),
    ] {
        if let Some(value) = value {
            let _ = writeln!(out, "  {label}: {value}");
        }
    }
}

fn render_remotes(out: &mut String, remotes: &[RemoteHealth]) {
    if remotes.is_empty() {
        return;
    }
    out.push_str("\nRemotes:\n");
    for remote in remotes {
        let role = match (remote.scope, remote.role) {
            (ContactScope::Backup, RemoteRole::Fetch) => "backup, fetch".to_string(),
            (ContactScope::Backup, RemoteRole::Push) => "backup, push".to_string(),
            (ContactScope::Backup, RemoteRole::FetchAndPush) => "backup".to_string(),
            (ContactScope::Source, _) => format!("source, {} skill(s)", remote.skill_count),
        };
        let contact = remote
            .last_successful_contact
            .as_deref()
            .unwrap_or("never on record");
        let mut line = format!(
            "  {} ({role}): last successful contact {contact}",
            remote.url
        );
        if let Some(source) = remote.credential_source {
            let _ = write!(line, " via {}", source.as_str());
        }
        if remote.consecutive_failures > 0 {
            let _ = write!(
                line,
                "; {} failure(s) in a row",
                remote.consecutive_failures
            );
        }
        if let Some(retry) = &remote.retry_after {
            let _ = write!(line, "; automatic reads wait until {retry}");
        }
        let _ = writeln!(out, "{line}");
    }
}

fn render_rounds(out: &mut String, report: &HealthReport) {
    let rounds = &report.automatic_rounds;
    let setting = match rounds.interval_secs {
        None => "off".to_string(),
        Some(secs) => format!(
            "every {}h, {}",
            secs / 3600,
            if rounds.applies_updates {
                "applying updates"
            } else {
                "checking only"
            }
        ),
    };
    let _ = writeln!(out, "\nAutomatic rounds: {setting}");
    match &rounds.last_round {
        Some(round) => {
            let counts = serde_json::to_value(round.counts)
                .ok()
                .and_then(|value| value.as_object().cloned())
                .unwrap_or_default();
            let counts: Vec<String> = counts
                .iter()
                .map(|(name, count)| format!("{name} {count}"))
                .collect();
            let _ = writeln!(
                out,
                "  Last round: {}; {}",
                round.finished_at,
                counts.join(", ")
            );
        }
        None => out.push_str("  Last round: none on record\n"),
    }
    if let Some(next) = &rounds.next_due_at {
        let _ = writeln!(out, "  Next due: {next}");
    }
    if rounds.repositories_backing_off > 0 {
        let _ = writeln!(
            out,
            "  Repositories automatic reads wait for: {}",
            rounds.repositories_backing_off
        );
    }
}

/// Informational review queue for uncheckpointed `local`/`import` edits and
/// unannotated `git`/`skills.sh` edits (sm-w5y.2). Omitted when empty so
/// healthy reports stay concise; never affects `needs_owner` or exit codes.
fn render_local_edits(out: &mut String, report: &HealthReport) {
    let edits = &report.local_edits;
    if edits.uncheckpointed_local_skills.is_empty()
        && edits.unannotated_git_skills.is_empty()
        && edits.unseeded_local_count == 0
        && edits.inbox_pending_count == 0
    {
        return;
    }
    out.push_str("\nLocal edits (review only; does not require owner action):\n");
    if !edits.uncheckpointed_local_skills.is_empty() {
        let _ = writeln!(
            out,
            "  Uncheckpointed local/import skills ({}):",
            edits.uncheckpointed_local_skills.len()
        );
        for item in &edits.uncheckpointed_local_skills {
            let files = preview_paths(&item.changed_files);
            let _ = writeln!(
                out,
                "    - {} ({}): {} changed file(s) ({files})",
                item.name, item.id, item.changed_file_count
            );
        }
    }
    if !edits.unannotated_git_skills.is_empty() {
        let _ = writeln!(
            out,
            "  Unannotated git/skills.sh edits ({}):",
            edits.unannotated_git_skills.len()
        );
        for item in &edits.unannotated_git_skills {
            let files = preview_paths(&item.changed_files);
            let _ = writeln!(
                out,
                "    - {} ({}): {}/{} changed file(s) without notes ({files})",
                item.name, item.id, item.unannotated_file_count, item.changed_file_count
            );
        }
    }
    if edits.unseeded_local_count > 0 {
        let _ = writeln!(
            out,
            "  Unseeded local/import skills: {} (run `skills checkpoint --seed-missing` to track edits)",
            edits.unseeded_local_count
        );
    }
    if edits.inbox_pending_count > 0 {
        let _ = writeln!(
            out,
            "  Pending inbox items: {} (run `inbox list` to review)",
            edits.inbox_pending_count
        );
    }
}

/// Informational deployment integrity & skill-identity summary (Stage 2 Track 1).
/// Omitted only when every integrity signal is zero and inspection completed
/// cleanly; never affects `needs_owner`.
fn render_deployment_integrity(out: &mut String, report: &HealthReport) {
    let integrity = &report.deployment_integrity;
    if integrity.foreign_replaced_count == 0
        && integrity.missing_deployment_count == 0
        && integrity.broken_link_count == 0
        && integrity.identity_collision_count == 0
        && integrity.slug_mismatch_count == 0
        && integrity.hindsight_diverged_count == 0
        && !integrity.inspection_incomplete
        && integrity.inspection_warnings.is_empty()
    {
        return;
    }

    out.push_str("\nDeployment Integrity (review only; does not require owner action):\n");

    if integrity.foreign_replaced_count > 0 {
        let _ = writeln!(
            out,
            "  Foreign-replaced deployments ({}):",
            integrity.foreign_replaced_count
        );
        for item in &integrity.foreign_replaced {
            let mut line = format!(
                "    - {} ({}) on {}",
                item.skill_name, item.deployment_id, item.target_label
            );
            if let Some(ref actual) = item.actual_link_target {
                let _ = write!(line, " -> {actual}");
            }
            if let Some(ref owner) = item.owner_hint {
                let _ = write!(line, " [owner: {owner}]");
            }
            let _ = writeln!(out, "{line}");
        }
        out.push_str("    Hint: run `targets reconcile` or `targets forget-deployment <id>`\n");
    }

    if integrity.missing_deployment_count > 0 {
        let _ = writeln!(
            out,
            "  Missing deployments ({}):",
            integrity.missing_deployment_count
        );
        for item in &integrity.missing_deployments {
            let _ = writeln!(
                out,
                "    - {} ({}) on {} ({})",
                item.skill_name, item.deployment_id, item.target_label, item.target_path
            );
        }
    }

    if integrity.broken_link_count > 0 {
        let _ = writeln!(out, "  Broken links ({}):", integrity.broken_link_count);
        let mut has_unmanaged = false;
        let mut has_tracked = false;
        for item in &integrity.broken_links {
            let mut line = if let Some(ref dep_id) = item.deployment_id {
                has_tracked = true;
                let label = item
                    .skill_name
                    .as_deref()
                    .unwrap_or(item.relative_path.as_str());
                format!("    - {label} (deployment {dep_id}) on {}", item.target_label)
            } else {
                has_unmanaged = true;
                let entry_id = item.entry_id.as_deref().unwrap_or("unmanaged");
                format!(
                    "    - {} ({entry_id}) on {}",
                    item.relative_path, item.target_label
                )
            };
            if let Some(ref target) = item.link_target {
                let _ = write!(line, " -> {target}");
            }
            let _ = writeln!(out, "{line}");
        }
        if has_unmanaged {
            out.push_str("    Hint: run `targets clean-broken <entry_id>`\n");
        }
        if has_tracked {
            out.push_str(
                "    Hint: run `targets forget-deployment <id>` or re-link the broken deployment\n",
            );
        }
    }

    if integrity.identity_collision_count > 0 {
        let _ = writeln!(
            out,
            "  Identity collisions ({} group(s), {} slug mismatch(es)):",
            integrity.identity_collision_count, integrity.slug_mismatch_count
        );
        for group in &integrity.identity_report.duplicate_frontmatter_groups {
            let members: Vec<String> = group
                .members
                .iter()
                .map(|m| format!("{} ({})", m.folder_slug, m.skill_id))
                .collect();
            let _ = writeln!(
                out,
                "    - '{}': {}",
                group.frontmatter_name,
                members.join(", ")
            );
        }
        out.push_str("    Hint: run `skills identity`\n");
    }

    if integrity.slug_mismatch_count > 0 {
        let _ = writeln!(
            out,
            "  Slug/frontmatter mismatches ({}):",
            integrity.slug_mismatch_count
        );
        for mismatch in &integrity.identity_report.slug_name_mismatches {
            let _ = writeln!(
                out,
                "    - {} ({}) declares name: '{}'",
                mismatch.folder_slug, mismatch.skill_id, mismatch.frontmatter_name
            );
        }
        if integrity.identity_collision_count == 0 {
            out.push_str("    Hint: run `skills identity`\n");
        }
    }

    if integrity.hindsight_diverged_count > 0 {
        let _ = writeln!(
            out,
            "  Diverged Hindsight copies: {}",
            integrity.hindsight_diverged_count
        );
    }

    if integrity.inspection_incomplete || !integrity.inspection_warnings.is_empty() {
        let _ = writeln!(
            out,
            "  Inspection warnings ({}):",
            integrity.inspection_warnings.len()
        );
        for warning in &integrity.inspection_warnings {
            let _ = writeln!(out, "    - {warning}");
        }
    }
}

fn render_preset_drift(out: &mut String, report: &HealthReport) {
    let pd = &report.preset_drift;
    if pd.bound_targets_count == 0
        && pd.composition_diagnostics.is_empty()
        && pd.inspection_error.is_none()
    {
        return;
    }
    out.push_str("\nPresets:\n");
    if let Some(ref err) = pd.inspection_error {
        let _ = writeln!(out, "  ! Preset inspection failed: {err}");
    }
    if pd.bound_targets_count > 0 {
        let _ = writeln!(
            out,
            "  Bound targets: {} ({} drifted; {} missing, {} excluded present, {} blocked)",
            pd.bound_targets_count,
            pd.drifted_targets_count,
            pd.missing_count,
            pd.excluded_present_count,
            pd.blocked_count
        );
        for target in &pd.drifted_targets {
            let _ = writeln!(
                out,
                "    - {} [{}]: {} missing, {} excluded present, {} blocked (+{} ad-hoc)",
                target.target_display_name,
                target.target_id,
                target.missing_count,
                target.excluded_present_count,
                target.blocked_count,
                target.ad_hoc_extra_count
            );
        }
        if pd.drifted_targets_count > 0 {
            out.push_str("    Hint: run `presets drift` or `presets sync --dry-run`\n");
        }
    }
    if !pd.composition_diagnostics.is_empty() {
        let _ = writeln!(
            out,
            "  ! Composition issues ({}):",
            pd.composition_diagnostics.len()
        );
        for diag in &pd.composition_diagnostics {
            let _ = writeln!(
                out,
                "    - [{}] {}: {}",
                diag.kind, diag.preset_id, diag.message
            );
        }
    }
}

fn preview_paths(paths: &[String]) -> String {
    const MAX_SHOWN: usize = 5;
    let shown: Vec<&str> = paths.iter().take(MAX_SHOWN).map(String::as_str).collect();
    match paths.len().saturating_sub(MAX_SHOWN) {
        0 => shown.join(", "),
        extra => format!("{}, +{extra} more", shown.join(", ")),
    }
}

#[cfg(test)]
mod local_edits_render_tests {
    use super::*;
    use std::collections::BTreeMap;

    fn empty_report() -> HealthReport {
        HealthReport {
            generated_at: "2026-12-18T12:00:00Z".to_string(),
            checked: false,
            needs_owner: false,
            updates: health_report::UpdatesHealth {
                total: 0,
                needs_owner: 0,
                counts: BTreeMap::new(),
                groups: Vec::new(),
                pinned_in_source_state: Vec::new(),
                unrecorded_checks: Vec::new(),
            },
            backup: health_report::BackupHealth {
                configured: false,
                needs_owner: false,
                status: "no_remote".to_string(),
                remote_url: None,
                branch: None,
                last_successful_push: None,
                last_failed_push: None,
                consecutive_push_failures: 0,
                commits_waiting: None,
                last_error: None,
                credential_source: None,
                last_contact_at: None,
                last_contact_succeeded: None,
                prefer_stored_token: true,
                fetch_error: None,
                actions: Vec::new(),
            },
            remotes: Vec::new(),
            automatic_rounds: health_report::AutomaticRounds {
                enabled: false,
                interval_secs: None,
                applies_updates: false,
                last_run_at: None,
                last_round: None,
                next_due_at: None,
                repositories_backing_off: 0,
            },
            legacy_adoption: None,
            local_edits: health_report::LocalEditsHealthSummary::default(),
            deployment_integrity: health_report::DeploymentIntegrityReport::default(),
            preset_drift: health_report::PresetDriftHealthSummary::default(),
        }
    }

    #[test]
    fn render_plain_omits_local_edits_when_empty_and_renders_review_queue_without_failing() {
        let clean = empty_report();
        let clean_text = render_plain(&clean);
        assert!(
            !clean_text.contains("Local edits"),
            "empty review queue should be omitted: {clean_text}"
        );

        let mut with_edits = empty_report();
        with_edits.local_edits = health_report::LocalEditsHealthSummary {
            uncheckpointed_local_skills: vec![health_report::LocalEditHealthItem {
                id: "local-1".to_string(),
                name: "hermes-skill".to_string(),
                source_type: "local".to_string(),
                changed_file_count: 1,
                unannotated_file_count: 1,
                changed_files: vec!["SKILL.md".to_string()],
                baseline_revision: Some("checkpoint:abcdef012345".to_string()),
                checkpoint_note: None,
            }],
            unannotated_git_skills: vec![health_report::LocalEditHealthItem {
                id: "git-1".to_string(),
                name: "forked-skill".to_string(),
                source_type: "git".to_string(),
                changed_file_count: 2,
                unannotated_file_count: 1,
                changed_files: vec!["SKILL.md".to_string(), "refs/notes.md".to_string()],
                baseline_revision: Some("1".repeat(40)),
                checkpoint_note: None,
            }],
            unseeded_local_count: 3,
            inbox_pending_count: 2,
        };

        let rendered = Rendered {
            output: render_plain(&with_edits),
            report: with_edits,
        };
        assert!(
            rendered.finish().is_ok(),
            "informational local_edits must never trigger EXIT_NEEDS_OWNER"
        );
        assert!(rendered.output.contains("Health: nothing needs the owner"));
        assert!(rendered
            .output
            .contains("Local edits (review only; does not require owner action):"));
        assert!(rendered.output.contains("Uncheckpointed local/import skills (1):"));
        assert!(rendered.output.contains("hermes-skill (local-1): 1 changed file(s) (SKILL.md)"));
        assert!(rendered.output.contains("Unannotated git/skills.sh edits (1):"));
        assert!(rendered
            .output
            .contains("forked-skill (git-1): 1/2 changed file(s) without notes (SKILL.md, refs/notes.md)"));
        assert!(rendered
            .output
            .contains("Unseeded local/import skills: 3 (run `skills checkpoint --seed-missing` to track edits)"));
        assert!(rendered
            .output
            .contains("Pending inbox items: 2 (run `inbox list` to review)"));
    }

    #[test]
    fn render_plain_renders_deployment_integrity_when_non_empty_without_tripping_needs_owner() {
        let clean = empty_report();
        assert!(
            !render_plain(&clean).contains("Deployment Integrity"),
            "clean report must omit Deployment Integrity section"
        );

        let mut report = empty_report();
        report.deployment_integrity = health_report::DeploymentIntegrityReport {
            foreign_replaced_count: 1,
            foreign_replaced: vec![health_report::DeploymentIntegrityItem {
                deployment_id: "dep-orca".to_string(),
                skill_id: "sk-orca".to_string(),
                skill_name: "orca-cli".to_string(),
                target_id: "global:claude_code".to_string(),
                target_label: "Claude Code".to_string(),
                target_path: "/home/user/.claude/skills/orca-cli".to_string(),
                actual_link_target: Some("/home/user/.agents/skills/orca-cli".to_string()),
                owner_hint: Some("orca".to_string()),
                can_relink: true,
                relink_blocked_reason: None,
            }],
            missing_deployment_count: 0,
            missing_deployments: Vec::new(),
            broken_link_count: 1,
            broken_links: vec![health_report::BrokenLinkIntegrityItem {
                entry_id: Some("entry-broken".to_string()),
                deployment_id: None,
                skill_id: None,
                skill_name: None,
                source_kind: "unmanaged_entry".to_string(),
                target_id: "global:codex".to_string(),
                target_label: "Codex".to_string(),
                relative_path: "stale-link".to_string(),
                path: "/home/user/.codex/skills/stale-link".to_string(),
                link_target: Some("/missing/target".to_string()),
                can_remove: true,
                can_relink: false,
                blocked_reason: None,
            }],
            identity_collision_count: 1,
            slug_mismatch_count: 1,
            identity_report: serde_json::from_value(serde_json::json!({
                "total_skills_scanned": 2,
                "duplicate_frontmatter_groups": [{
                    "frontmatter_name": "handoff",
                    "normalized_key": "handoff",
                    "members": [
                        {
                            "skill_id": "sk-1",
                            "name": "handoff",
                            "folder_slug": "handoff",
                            "frontmatter_name": "handoff",
                            "central_path": "/lib/handoff",
                            "active_deployment_count": 1
                        },
                        {
                            "skill_id": "sk-2",
                            "name": "handoff-2",
                            "folder_slug": "handoff-2",
                            "frontmatter_name": "handoff",
                            "central_path": "/lib/handoff-2",
                            "active_deployment_count": 1
                        }
                    ]
                }],
                "slug_name_mismatches": []
            }))
            .unwrap(),
            hindsight_diverged_count: 1,
            inspection_incomplete: false,
            inspection_warnings: Vec::new(),
        };

        let rendered = Rendered {
            output: render_plain(&report),
            report,
        };
        assert!(rendered.finish().is_ok());
        assert!(rendered
            .output
            .contains("Deployment Integrity (review only; does not require owner action):"));
        assert!(rendered.output.contains("Foreign-replaced deployments (1):"));
        assert!(rendered
            .output
            .contains("orca-cli (dep-orca) on Claude Code -> /home/user/.agents/skills/orca-cli [owner: orca]"));
        assert!(rendered.output.contains("Broken links (1):"));
        assert!(rendered
            .output
            .contains("stale-link (entry-broken) on Codex -> /missing/target"));
        assert!(rendered
            .output
            .contains("Identity collisions (1 group(s), 1 slug mismatch(es)):"));
        assert!(rendered
            .output
            .contains("'handoff': handoff (sk-1), handoff-2 (sk-2)"));
        assert!(rendered.output.contains("Diverged Hindsight copies: 1"));
    }

    #[test]
    fn w2_r1_render_plain_shows_missing_only_slug_mismatch_only_tracked_broken_and_incomplete() {
        // 1. Missing-only report must render Deployment Integrity + Missing deployments.
        let mut missing_only = empty_report();
        missing_only.deployment_integrity.missing_deployment_count = 1;
        missing_only.deployment_integrity.missing_deployments =
            vec![health_report::DeploymentIntegrityItem {
                deployment_id: "dep-miss".to_string(),
                skill_id: "sk-miss".to_string(),
                skill_name: "missing-skill".to_string(),
                target_id: "global:claude_code".to_string(),
                target_label: "Claude Code".to_string(),
                target_path: "/home/user/.claude/skills/missing-skill".to_string(),
                actual_link_target: None,
                owner_hint: None,
                can_relink: false,
                relink_blocked_reason: None,
            }];
        let rendered_missing = Rendered {
            output: render_plain(&missing_only),
            report: missing_only,
        };
        assert!(rendered_missing.finish().is_ok());
        assert!(rendered_missing.output.contains("Missing deployments (1):"));
        assert!(rendered_missing
            .output
            .contains("missing-skill (dep-miss) on Claude Code"));

        // 2. Slug-mismatch-only report must render Deployment Integrity + Slug/frontmatter mismatches.
        let mut slug_only = empty_report();
        slug_only.deployment_integrity.slug_mismatch_count = 1;
        slug_only.deployment_integrity.identity_report = serde_json::from_value(serde_json::json!({
            "total_skills_scanned": 1,
            "duplicate_frontmatter_groups": [],
            "slug_name_mismatches": [{
                "skill_id": "sk-renamed",
                "name": "my-folder",
                "folder_slug": "my-folder",
                "frontmatter_name": "canonical-name",
                "central_path": "/lib/my-folder",
                "collides_with_skill_ids": []
            }]
        }))
        .unwrap();
        let rendered_slug = Rendered {
            output: render_plain(&slug_only),
            report: slug_only,
        };
        assert!(rendered_slug.finish().is_ok());
        assert!(rendered_slug
            .output
            .contains("Slug/frontmatter mismatches (1):"));
        assert!(rendered_slug
            .output
            .contains("my-folder (sk-renamed) declares name: 'canonical-name'"));

        // 3. Tracked broken link shows tracked remediation (not clean-broken), and
        //    inspection_incomplete-only report renders Inspection warnings.
        let mut tracked_broken = empty_report();
        tracked_broken.deployment_integrity.broken_link_count = 1;
        tracked_broken.deployment_integrity.broken_links =
            vec![health_report::BrokenLinkIntegrityItem {
                entry_id: None,
                deployment_id: Some("dep-dangling".to_string()),
                skill_id: Some("sk-1".to_string()),
                skill_name: Some("dangling-skill".to_string()),
                source_kind: "tracked_deployment".to_string(),
                target_id: "global:codex".to_string(),
                target_label: "Codex".to_string(),
                relative_path: "dangling-skill".to_string(),
                path: "/home/user/.codex/skills/dangling-skill".to_string(),
                link_target: Some("/gone/skill".to_string()),
                can_remove: false,
                can_relink: true,
                blocked_reason: None,
            }];
        let text_tracked = render_plain(&tracked_broken);
        assert!(text_tracked.contains("dangling-skill (deployment dep-dangling) on Codex"));
        assert!(text_tracked.contains("targets forget-deployment"));
        assert!(!text_tracked.contains("targets clean-broken"));

        let mut incomplete_only = empty_report();
        incomplete_only.deployment_integrity.inspection_incomplete = true;
        incomplete_only.deployment_integrity.inspection_warnings =
            vec!["Skipped target Codex: wsl_distro_stopped:ubuntu".to_string()];
        let rendered_incomplete = Rendered {
            output: render_plain(&incomplete_only),
            report: incomplete_only,
        };
        assert!(rendered_incomplete.finish().is_ok());
        assert!(rendered_incomplete
            .output
            .contains("Inspection warnings (1):"));
        assert!(rendered_incomplete
            .output
            .contains("wsl_distro_stopped:ubuntu"));
    }
}
