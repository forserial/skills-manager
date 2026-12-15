use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Runtime};

use crate::commands::skills::{
    check_with_fresh_reads, prefetch_skill_remote, update_git_skill_internal,
};
use crate::core::auto_round_state::{self, AutomaticAttempt};
use crate::core::error::{AppError, ErrorKind};
use crate::core::repo_lock::RepoLock;
use crate::core::skill_store::SkillStore;
use crate::core::update_outcome::UpdateOutcome;

const SETTING_INTERVAL: &str = "auto_update_check_interval";
const SETTING_LAST_RUN: &str = "auto_update_last_run_at";
const SETTING_APPLY: &str = "auto_update_apply";
const EVENT_AUTO_UPDATED: &str = "skills-auto-updated";

/// Initial delay before the first scheduler tick. Gives the app a chance to
/// finish startup work (file watcher, tray, window paint) before the scheduler
/// starts hitting the network / git.
const INITIAL_DELAY: Duration = Duration::from_secs(60);

/// Polling cadence — we wake every 15 minutes to re-read settings and decide
/// whether a round is due. Kept well below the shortest (1h) interval so an
/// "hourly" setting is honoured reasonably promptly; also the cadence at which
/// a changed interval setting takes effect.
const POLL_INTERVAL: Duration = Duration::from_secs(15 * 60);

/// Brief pause between per-skill checks. Each check holds the central-repo lock
/// for a network round-trip; without a gap, this loop re-acquires the lock so
/// quickly that a waiting user-initiated operation can be starved for the whole
/// round. The pause must exceed the foreground poll cadence in `repo_lock`
/// (50ms) so a foreground waiter reliably wins the lock during the gap.
const FOREGROUND_YIELD: Duration = Duration::from_millis(200);

#[derive(Serialize, Clone)]
struct AutoUpdatePayload {
    ran_at: String,
}

pub fn start<R: Runtime>(app: AppHandle<R>, store: Arc<SkillStore>) {
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(INITIAL_DELAY).await;
        loop {
            if let Some(interval) = read_interval(&store) {
                if is_due(read_last_run(&store), interval) {
                    match run_round(&app, &store).await {
                        Ok(()) => record_round_completion(&app, &store),
                        Err(err) => {
                            log::warn!("skill auto-updater: round errored: {err}")
                        }
                    }
                }
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    });
}

/// Single source of truth for "a check round just completed": persist
/// `auto_update_last_run_at`, emit `skills-auto-updated` with the standard
/// payload so the frontend Settings listener can update its "last checked"
/// label, and refresh the tray menu so the updates badge reflects new state.
///
/// Called by both the background scheduler and the tray's manual
/// "Check for skill updates" so the user-visible bookkeeping stays in sync
/// regardless of which surface triggered the check.
pub fn record_round_completion<R: Runtime>(app: &AppHandle<R>, store: &SkillStore) {
    let now = Utc::now();
    write_last_run(store, now);
    let payload = AutoUpdatePayload {
        ran_at: now.to_rfc3339(),
    };
    if let Err(err) = app.emit(EVENT_AUTO_UPDATED, payload) {
        log::debug!("skill auto-updater: emit failed: {err}");
    }
    if let Err(err) = crate::refresh_tray_menu(app) {
        log::debug!("skill auto-updater: refresh_tray_menu failed: {err}");
    }
}

pub(crate) fn read_interval(store: &SkillStore) -> Option<Duration> {
    let raw = store.get_setting(SETTING_INTERVAL).ok().flatten()?;
    parse_interval(raw.trim())
}

fn parse_interval(raw: &str) -> Option<Duration> {
    match raw.to_ascii_lowercase().as_str() {
        "" | "off" | "manual" | "disabled" => None,
        "1h" | "hourly" => Some(Duration::from_secs(60 * 60)),
        "6h" => Some(Duration::from_secs(6 * 60 * 60)),
        "24h" | "1d" | "daily" => Some(Duration::from_secs(24 * 60 * 60)),
        _ => None,
    }
}

pub(crate) fn read_last_run(store: &SkillStore) -> Option<DateTime<Utc>> {
    let raw = store.get_setting(SETTING_LAST_RUN).ok().flatten()?;
    DateTime::parse_from_rfc3339(raw.trim())
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

fn write_last_run(store: &SkillStore, at: DateTime<Utc>) {
    if let Err(err) = store.set_setting(SETTING_LAST_RUN, &at.to_rfc3339()) {
        log::warn!("skill auto-updater: failed to persist {SETTING_LAST_RUN}: {err}");
    }
}

fn is_due(last_run: Option<DateTime<Utc>>, interval: Duration) -> bool {
    let Some(last) = last_run else {
        return true;
    };
    let elapsed = Utc::now().signed_duration_since(last);
    // If we can't represent the interval as chrono::Duration (unrealistic for
    // our 6h–7d values), prefer "not due" so we don't accidentally run a
    // round on every tick.
    let Some(interval_chrono) = chrono::Duration::from_std(interval).ok() else {
        log::warn!(
            "skill auto-updater: failed to convert interval to chrono::Duration ({}s)",
            interval.as_secs()
        );
        return false;
    };
    elapsed >= interval_chrono
}

async fn run_round<R: Runtime>(_app: &AppHandle<R>, store: &Arc<SkillStore>) -> Result<(), String> {
    let store_for_task = store.clone();
    tauri::async_runtime::spawn_blocking(move || run_round_blocking(&store_for_task))
        .await
        .map_err(|err| format!("join error: {err}"))??;
    Ok(())
}

/// Whether the user has opted in to applying updates automatically (vs. only
/// checking and surfacing the badge).
pub(crate) fn apply_enabled(store: &SkillStore) -> bool {
    matches!(
        store.get_setting(SETTING_APPLY).ok().flatten().as_deref(),
        Some("on")
    )
}

pub(crate) fn run_round_blocking(store: &SkillStore) -> Result<RoundCounts, String> {
    let proxy = store.proxy_url();
    let apply = apply_enabled(store);
    let all_skills = store
        .get_all_skills()
        .map_err(|err| format!("get_all_skills failed: {err}"))?;
    let probes = auto_round_state::due_probes(&all_skills); // sm-2eo.3
    auto_round_state::forget_settled_holds(store, &all_skills); // sm-2eo.3
    let skills = all_skills
        .iter()
        .filter(|skill| !crate::core::source_state::skipped_by_rounds(skill)); // sm-2eo.4

    // Take and release the central-repo lock around each individual skill
    // check. This bounds the worst-case wait for any user-initiated manual
    // operation to a single skill's network round-trip (rather than the
    // entire round). A skill whose lock is busy — a manual install/update is
    // running — is simply skipped; the next scheduled round picks it up.
    let mut counts = RoundCounts::default();
    for skill in skills {
        let skill_id = skill.id.as_str();
        if auto_round_state::backing_off(skill) {
            counts.skipped_backoff += 1; // sm-2eo.3: its repository failed lately
            continue;
        }
        // Yield the lock to any waiting user-initiated operation before taking
        // it again for the next skill (see FOREGROUND_YIELD).
        std::thread::sleep(FOREGROUND_YIELD);
        counts.checked += 1;

        // Resolve the remote before taking the lock: the lock must never be
        // held across a network round-trip, or a slow remote fails every
        // concurrent user-initiated operation with a 20s "busy" (#315).
        // `git_fetcher` notes whether the repository answered (sm-2eo.3),
        // whatever happens to the skill next.
        let prefetched = prefetch_skill_remote(store, skill_id, true, proxy.as_deref());

        // The check holds the repo lock for each write only; it is released
        // before applying, because update_git_skill_internal acquires the lock
        // itself.
        let status = {
            let busy = std::cell::Cell::new(false);
            let checked =
                check_with_fresh_reads(store, skill_id, true, proxy.as_deref(), prefetched, || {
                    RepoLock::acquire("auto-update check").map_err(|err| {
                        busy.set(true);
                        AppError::db(err)
                    })
                });
            match checked {
                Ok(dto) => dto.update_status,
                Err(_) if busy.get() => {
                    counts.failed += 1;
                    log::info!("skill auto-updater: skipping {skill_id} (repo busy)");
                    continue;
                }
                Err(err) => {
                    // A check that could not reach the repository has an
                    // answer: it recorded the state.
                    let status = stored_status(store, skill_id);
                    if !crate::core::source_state::is_source_state(&status) {
                        counts.failed += 1;
                        log::warn!("skill auto-updater: check failed for {skill_id}: {err}");
                        continue;
                    }
                    status
                }
            }
        };

        if counts.count_source_state(&status) {
            continue;
        }
        if status != "update_available" {
            continue;
        }
        counts.available += 1;
        if !apply {
            continue;
        }
        if crate::core::pinning::holds(skill_id) {
            counts.pinned += 1; // sm-69q.5: checked, never applied
            continue;
        }
        if auto_round_state::held_at_checked_remote(store, skill_id) {
            counts.skipped_held += 1; // sm-2eo.3: held at this revision last time
            log::debug!(
                "skill auto-updater: {skill_id} was held at this remote revision; not tried again"
            );
            continue;
        }
        // sm-2eo.3: the update remembers a hold it decides on, at the
        // revision it staged.
        let _attempt = AutomaticAttempt::begin(skill_id);
        match update_git_skill_internal(store, skill_id, proxy.as_deref(), None, None) {
            Ok(result) => {
                counts.count_update(UpdateOutcome::from_git_update(&result));
                if result.is_held() {
                    log::info!(
                        "skill auto-updater: holding back {skill_id} — updating would remove {} \
                         path(s) the new version does not have; update it by hand to review",
                        result.pending_removals.len()
                    );
                    crate::core::baseline::log_held_overwrites(skill_id, &result); // sm-69q.4
                }
            }
            Err(err) => {
                counts.count_failed_update(&err);
                log::warn!(
                    "skill auto-updater: update failed for {skill_id}: {}",
                    err.message
                );
            }
        }
    }
    // sm-2eo.3: repositories only their skills in source states point at.
    for probe in &probes {
        probe.run(proxy.as_deref());
        counts.probed += 1;
    }
    // sm-69q.13: watched upstreams too, within the TTL; logs its own summary.
    crate::core::watched_upstreams::batch::check_library(store, false, proxy.as_deref());
    let RoundCounts {
        checked,
        available,
        updated,
        unchanged,
        held_back,
        pinned,
        skipped_held,
        skipped_backoff,
        probed,
        source_gone,
        source_unreachable,
        failed,
    } = counts;
    log::info!(
        "skill auto-updater: round done — checked={checked} available={available} updated={updated} unchanged={unchanged} held_back={held_back} pinned={pinned} skipped_held={skipped_held} skipped_backoff={skipped_backoff} probed={probed} source_gone={source_gone} source_unreachable={source_unreachable} failed={failed}"
    );
    auto_round_state::finish_round(&all_skills, counts, read_interval(store)); // sm-2eo.3
    Ok(counts)
}

/// When the next automatic round is due (sm-2eo.3), for a round that
/// finished at `finished_at`, in Unix milliseconds: the interval rounds are
/// set to now, after that round or a later check from the tray, whichever
/// came last. `None` when rounds are off.
pub(crate) fn next_due_at(store: &SkillStore, finished_at: i64) -> Option<i64> {
    let interval = i64::try_from(read_interval(store)?.as_millis()).ok()?;
    let last_run = read_last_run(store).map_or(finished_at, |last_run| {
        last_run.timestamp_millis().max(finished_at)
    });
    Some(last_run.saturating_add(interval))
}

fn stored_status(store: &SkillStore, skill_id: &str) -> String {
    store
        .get_skill_by_id(skill_id)
        .ok()
        .flatten()
        .map(|skill| skill.update_status)
        .unwrap_or_default()
}

/// What a round did (sm-69q.5), as its log line reports it and
/// `auto_round_state::last_round` keeps it (sm-2eo.3).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RoundCounts {
    pub checked: usize,
    /// Checked and found to have an update.
    pub available: usize,
    /// Applied or merged (sm-2eo.3).
    pub updated: usize,
    /// Updated to a revision that changed none of the skill's files
    /// (sm-2eo.3).
    pub unchanged: usize,
    /// Held for approval: removals or overwrites (sm-69q.4).
    pub held_back: usize,
    /// Pinned, including a pin taken while the round ran.
    pub pinned: usize,
    /// Not updated again: held at the same remote revision last time
    /// (sm-2eo.3).
    pub skipped_held: usize,
    /// Not checked: their repository could not be reached lately (sm-2eo.3).
    pub skipped_backoff: usize,
    /// Repositories asked once by the round itself, because all their skills
    /// are in source states (sm-2eo.3).
    pub probed: usize,
    /// Found this round with their source gone or unreachable (sm-2eo.4).
    /// Rounds pass over skills already in one, so each counts a skill that
    /// entered it this round.
    pub source_gone: usize,
    pub source_unreachable: usize,
    pub failed: usize,
}

impl RoundCounts {
    /// Count `update_status` if it is a source state; `true` when it was.
    fn count_source_state(&mut self, update_status: &str) -> bool {
        match update_status {
            crate::core::source_state::SOURCE_GONE => self.source_gone += 1,
            crate::core::source_state::SOURCE_UNREACHABLE => self.source_unreachable += 1,
            _ => return false,
        }
        true
    }

    /// Count what a round's update of a skill came to (sm-2eo.3).
    fn count_update(&mut self, outcome: UpdateOutcome) {
        match outcome {
            UpdateOutcome::Applied | UpdateOutcome::Merged => self.updated += 1,
            UpdateOutcome::Unchanged => self.unchanged += 1,
            UpdateOutcome::HeldRemovals
            | UpdateOutcome::HeldOverwrites
            | UpdateOutcome::HeldMergeConflict => self.held_back += 1,
            UpdateOutcome::SourceGone => self.source_gone += 1,
            UpdateOutcome::SourceUnreachable => self.source_unreachable += 1,
            UpdateOutcome::Pinned => self.pinned += 1,
            UpdateOutcome::Failed => self.failed += 1,
            UpdateOutcome::Skipped => {}
        }
    }

    /// Count a round's update of a skill that returned `err`: a pin taken
    /// after the round looked refuses it, and is a pin, not a failure
    /// (sm-2eo.3).
    fn count_failed_update(&mut self, err: &AppError) {
        if matches!(err.kind, ErrorKind::SkillPinned) {
            self.pinned += 1;
        } else {
            self.failed += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// From upstream 2962ed0. A round reads pins, fork files and the repo lock
    /// under the base folder, so this fork's version runs in a temporary one.
    #[test]
    fn background_round_leaves_terminal_sources_untouched() {
        use crate::core::central_repo;
        use crate::core::skill_store::SkillRecord;
        let _lock = central_repo::test_base_dir_lock();
        let tmp = tempfile::tempdir().unwrap();
        central_repo::set_test_home_dir_override(Some(tmp.path().join("home")));
        central_repo::set_test_config_path_override(Some(tmp.path().join("config.json")));
        central_repo::set_test_base_dir_override(Some(tmp.path().join("base")));
        let store = SkillStore::new(&tmp.path().join("skills.db")).unwrap();
        store
            .insert_skill(&SkillRecord {
                id: "gone".into(),
                name: "gone".into(),
                description: None,
                source_type: "git".into(),
                source_ref: Some("file:///missing".into()),
                source_ref_resolved: None,
                source_subpath: Some("skills/gone".into()),
                source_branch: None,
                source_revision: None,
                remote_revision: None,
                central_path: tmp.path().join("gone").display().to_string(),
                content_hash: None,
                enabled: true,
                created_at: 1,
                updated_at: 1,
                status: "ok".into(),
                update_status: "source_gone".into(),
                last_checked_at: Some(1),
                last_check_error: None,
            })
            .unwrap();
        store.set_setting(SETTING_APPLY, "on").unwrap();
        let rounds = (run_round_blocking(&store), run_round_blocking(&store));
        let stored = store.get_skill_by_id("gone").unwrap().unwrap();
        central_repo::set_test_base_dir_override(None);
        central_repo::set_test_config_path_override(None);
        central_repo::set_test_home_dir_override(None);
        rounds.0.unwrap();
        rounds.1.unwrap();
        assert_eq!(stored.update_status, "source_gone");
        assert_eq!(stored.last_checked_at, Some(1));
    }

    /// sm-2eo.3: only an applied or merged update counts as updated, and a
    /// pin taken after the round looked refuses the update as a pin.
    #[test]
    fn a_round_counts_canonical_outcomes_and_a_late_pin_as_a_pin() {
        use crate::core::central_repo;
        use crate::core::skill_store::SkillRecord;
        use UpdateOutcome::*;

        let mut counts = RoundCounts::default();
        for outcome in [
            Applied,
            Merged,
            Unchanged,
            HeldRemovals,
            HeldOverwrites,
            HeldMergeConflict,
            SourceGone,
            SourceUnreachable,
            Pinned,
            Failed,
            Skipped,
        ] {
            counts.count_update(outcome);
        }
        let expected = RoundCounts {
            updated: 2,
            unchanged: 1,
            held_back: 3,
            source_gone: 1,
            source_unreachable: 1,
            pinned: 1,
            failed: 1,
            ..RoundCounts::default()
        };
        assert_eq!(counts, expected);

        let _lock = central_repo::test_base_dir_lock();
        let tmp = tempfile::tempdir().unwrap();
        central_repo::set_test_home_dir_override(Some(tmp.path().join("home")));
        central_repo::set_test_config_path_override(Some(tmp.path().join("config.json")));
        central_repo::set_test_base_dir_override(Some(tmp.path().join("base")));
        let store = SkillStore::new(&tmp.path().join("skills.db")).unwrap();
        let central_path = central_repo::skills_dir().join("late");
        std::fs::create_dir_all(&central_path).unwrap();
        store
            .insert_skill(&SkillRecord {
                id: "late".into(),
                name: "late".into(),
                description: None,
                source_type: "git".into(),
                source_ref: Some("https://example.invalid/o/r.git".into()),
                source_ref_resolved: None,
                source_subpath: None,
                source_branch: None,
                source_revision: Some("a".repeat(40)),
                remote_revision: Some("b".repeat(40)),
                central_path: central_path.display().to_string(),
                content_hash: None,
                enabled: true,
                created_at: 1,
                updated_at: 1,
                status: "ok".into(),
                update_status: "update_available".into(),
                last_checked_at: Some(1),
                last_check_error: None,
            })
            .unwrap();
        crate::core::pinning::pin(&store, "late", None).unwrap();
        let refused = update_git_skill_internal(&store, "late", None, None, None);
        central_repo::set_test_base_dir_override(None);
        central_repo::set_test_config_path_override(None);
        central_repo::set_test_home_dir_override(None);

        let mut counts = RoundCounts::default();
        counts.count_failed_update(&refused.unwrap_err());
        assert_eq!((counts.pinned, counts.failed), (1, 0));
    }

    #[test]
    fn parse_interval_known_values() {
        assert_eq!(parse_interval("off"), None);
        assert_eq!(parse_interval(""), None);
        assert_eq!(parse_interval("1h"), Some(Duration::from_secs(3600)));
        assert_eq!(parse_interval("hourly"), Some(Duration::from_secs(3600)));
        assert_eq!(parse_interval("6h"), Some(Duration::from_secs(6 * 3600)));
        assert_eq!(parse_interval("24h"), Some(Duration::from_secs(86_400)));
        assert_eq!(parse_interval("daily"), Some(Duration::from_secs(86_400)));
        assert_eq!(parse_interval("7d"), None);
        assert_eq!(parse_interval("nonsense"), None);
    }

    #[test]
    fn is_due_when_no_history() {
        assert!(is_due(None, Duration::from_secs(60)));
    }

    #[test]
    fn is_due_after_interval() {
        let past = Utc::now() - chrono::Duration::hours(7);
        assert!(is_due(Some(past), Duration::from_secs(6 * 3600)));
    }

    #[test]
    fn not_due_within_interval() {
        let past = Utc::now() - chrono::Duration::hours(1);
        assert!(!is_due(Some(past), Duration::from_secs(6 * 3600)));
    }

    #[test]
    fn is_due_returns_false_when_interval_overflow() {
        // Duration::MAX is far larger than chrono::Duration can represent in
        // milliseconds, so the conversion fails. We must NOT then run on
        // every tick — the fallback should be "not due".
        let past = Utc::now() - chrono::Duration::hours(1);
        assert!(!is_due(Some(past), Duration::MAX));
    }
}
