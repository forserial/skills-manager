//! Copies written over a recorded link whose rows may not say so yet.
//!
//! A deployment that turns a link into a copy changes the disk first and the
//! rows (`skill_targets`) after. If a row write fails, or the app stops in
//! between, the row still says `symlink` over a real directory, and a link's
//! record does not let anything replace a real directory: every later deploy
//! refuses that copy, and the conversion that made it is never announced.
//!
//! The reconcile in `scenario_service` then has to tell the copy we wrote from
//! a directory someone else put there. Comparing it with the library proves
//! nothing once the owner has edited the skill, so each such write is
//! journaled here before its rows: the directory entry, a digest of exactly
//! what was written and the agents whose rows still have to follow. The
//! digest is taken from the staged copy before it was published
//! ([`crate::core::sync_engine::Deployment::written_digest`]), so an edit made
//! at the target since is never taken for ours. A directory that still has
//! that digest is ours, whatever the library holds now; one that matches
//! neither it nor the library stays the user's.
//!
//! The journal also keeps the conversions a conversion pass at app start could
//! not count. Healing their rows leaves them in; only the start that announces
//! and audits them takes them out, so each is reported once.
//!
//! It is one small JSON file beside the database, in the library's base
//! directory and never in a skills or agent directory, and it needs no
//! migration. Losing it, or failing to write it, costs only that proof: an
//! unrecorded copy is then recognized by the library's current content alone.

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::scenario_service::ownership_key;
use super::skill_store::{SkillStore, SkillTargetRecord};

pub(crate) const FILE_NAME: &str = "pending-sync-conversions.json";

const COPY: &str = "copy";

/// One copy written at a directory entry, and what still has to follow it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct PendingCopy {
    /// The directory entry, as [`ownership_key`] names it.
    pub ownership_key: PathBuf,
    /// The path it was written at, for messages.
    pub target_path: PathBuf,
    pub skill_id: String,
    /// [`crate::core::sync_engine::tree_digest`] of what was written, taken
    /// before it was published.
    pub written_tree_digest: String,
    /// The library's content hash it was written from: what a row brought to
    /// it records, so the next deploy still sees a library edited since.
    pub source_hash: Option<String>,
    /// Agents whose row naming it does not say `copy` yet.
    pub pending_rows: Vec<String>,
    /// Agents whose conversion a conversion pass at app start could not count.
    /// A later start announces and audits it once the agent's row says
    /// `copy`, and only then is it removed.
    #[serde(default)]
    pub pending_startup_report: Vec<String>,
}

#[derive(Default, Deserialize)]
struct StoredJournal {
    #[serde(default)]
    entries: Vec<PendingCopy>,
}

#[derive(Serialize)]
struct StoredJournalRef<'a> {
    entries: &'a [PendingCopy],
}

/// The journal as read from disk, saved back only if it changed.
#[derive(Debug, Default)]
pub(crate) struct Journal {
    entries: Vec<PendingCopy>,
    saved: Vec<PendingCopy>,
    /// False when the file exists but could not be read: it is then never
    /// overwritten.
    writable: bool,
}

fn journal_path(store: &SkillStore) -> PathBuf {
    store.state_dir().join(FILE_NAME)
}

fn row_for<'a>(
    rows: &'a [SkillTargetRecord],
    skill_id: &str,
    tool: &str,
) -> Option<&'a SkillTargetRecord> {
    rows.iter()
        .find(|row| row.skill_id == skill_id && row.tool == tool)
}

fn is_recorded_copy(row: &SkillTargetRecord) -> bool {
    row.status == "ok" && row.mode == COPY
}

/// Whether a real directory is at `path`. One that cannot be inspected counts
/// as there: it may still be the copy.
fn is_real_dir(path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(metadata) => metadata.file_type().is_dir(),
        Err(err) => err.kind() != std::io::ErrorKind::NotFound,
    }
}

impl Journal {
    /// The journal of `store`'s library. An unreadable or garbled file is
    /// logged and read as empty: what it proved is lost, nothing else.
    pub(crate) fn load(store: &SkillStore) -> Self {
        let path = journal_path(store);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Self {
                    writable: true,
                    ..Self::default()
                };
            }
            Err(err) => {
                log::warn!("Cannot read {}: {err}", path.display());
                return Self::default();
            }
        };
        let entries = match serde_json::from_slice::<StoredJournal>(&bytes) {
            Ok(stored) => stored.entries,
            Err(err) => {
                log::warn!("Ignoring {}, which cannot be parsed: {err}", path.display());
                Vec::new()
            }
        };
        Self {
            saved: entries.clone(),
            entries,
            writable: true,
        }
    }

    /// Write the journal back if it changed: through a temporary file and a
    /// rename, so it is never half written, and removed once empty.
    pub(crate) fn save(&mut self, store: &SkillStore) -> anyhow::Result<()> {
        if !self.writable || self.entries == self.saved {
            return Ok(());
        }
        let path = journal_path(store);
        if self.entries.is_empty() {
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(err.into()),
            }
        } else {
            let mut bytes = serde_json::to_vec_pretty(&StoredJournalRef {
                entries: &self.entries,
            })?;
            bytes.push(b'\n');
            let tmp = path.with_extension(format!("json.tmp.{}", uuid::Uuid::now_v7()));
            let written = fs::File::create(&tmp).and_then(|mut file| {
                file.write_all(&bytes)?;
                file.sync_all()
            });
            if let Err(err) = written.and_then(|()| fs::rename(&tmp, &path)) {
                let _ = fs::remove_file(&tmp);
                return Err(err.into());
            }
        }
        self.saved = self.entries.clone();
        Ok(())
    }

    /// The journaled write that `tool`'s row of `skill_id` naming `key` has
    /// still to follow.
    pub(crate) fn pending_write(
        &self,
        skill_id: &str,
        key: &Path,
        tool: &str,
    ) -> Option<&PendingCopy> {
        self.entries.iter().find(|entry| {
            entry.skill_id == skill_id
                && entry.ownership_key == key
                && entry.pending_rows.iter().any(|pending| pending == tool)
        })
    }

    /// A new write at the same entry replaces the digest of the one before;
    /// rows and reports still pending from it are kept.
    fn record(&mut self, written: PendingCopy) {
        let existing = self.entries.iter_mut().find(|entry| {
            entry.skill_id == written.skill_id && entry.ownership_key == written.ownership_key
        });
        let Some(existing) = existing else {
            self.entries.push(written);
            return;
        };
        existing.target_path = written.target_path;
        existing.written_tree_digest = written.written_tree_digest;
        existing.source_hash = written.source_hash;
        for tool in written.pending_rows {
            if !existing.pending_rows.contains(&tool) {
                existing.pending_rows.push(tool);
            }
        }
    }

    /// A conversion pass could not count `tool`'s pair, whose row still has to
    /// follow the copy journaled at `key`: the next pass announces it once the
    /// row does.
    pub(crate) fn defer_report(&mut self, skill_id: &str, key: &Path, tool: &str) {
        let entry = self.entries.iter_mut().find(|entry| {
            entry.skill_id == skill_id
                && entry.ownership_key == key
                && entry.pending_rows.iter().any(|pending| pending == tool)
        });
        if let Some(entry) = entry {
            if !entry
                .pending_startup_report
                .iter()
                .any(|report| report == tool)
            {
                entry.pending_startup_report.push(tool.to_string());
            }
        }
    }

    /// The `(skill_id, tool)` pairs whose conversion is still to be announced
    /// and whose row now says `copy`. They stay in the journal until
    /// [`Self::acknowledge_reports`].
    pub(crate) fn owed_reports(&self, rows: &[SkillTargetRecord]) -> Vec<(String, String)> {
        let mut owed = Vec::new();
        for entry in &self.entries {
            for tool in &entry.pending_startup_report {
                if row_for(rows, &entry.skill_id, tool).is_some_and(is_recorded_copy) {
                    owed.push((entry.skill_id.clone(), tool.clone()));
                }
            }
        }
        owed
    }

    /// The conversions `reported` were announced and audited: forget them.
    pub(crate) fn acknowledge_reports(&mut self, reported: &[(String, String)]) {
        for entry in &mut self.entries {
            entry.pending_startup_report.retain(|tool| {
                !reported
                    .iter()
                    .any(|(skill_id, reported)| *skill_id == entry.skill_id && reported == tool)
            });
        }
        self.drop_settled();
    }

    /// Forget what no longer needs proving, by the current `rows`: a pending
    /// row that says `copy` now, names another entry or is gone; every
    /// pending row of a copy that is gone itself (a link or nothing is there
    /// now); and a report whose row neither records the copy nor still has to
    /// follow it.
    pub(crate) fn prune(&mut self, rows: &[SkillTargetRecord]) {
        let mut memo = HashMap::new();
        for entry in &mut self.entries {
            let mut still_pending = Vec::new();
            for tool in &entry.pending_rows {
                let Some(row) = row_for(rows, &entry.skill_id, tool) else {
                    continue;
                };
                if row.status == "ok"
                    && row.mode != COPY
                    && ownership_key(Path::new(&row.target_path), &mut memo) == entry.ownership_key
                {
                    still_pending.push(tool.clone());
                }
            }
            if !still_pending.is_empty() && !is_real_dir(&entry.target_path) {
                still_pending.clear();
            }
            entry.pending_startup_report.retain(|tool| {
                row_for(rows, &entry.skill_id, tool)
                    .is_some_and(|row| is_recorded_copy(row) || still_pending.contains(tool))
            });
            entry.pending_rows = still_pending;
        }
        self.drop_settled();
    }

    fn drop_settled(&mut self) {
        self.entries.retain(|entry| {
            !entry.pending_rows.is_empty() || !entry.pending_startup_report.is_empty()
        });
    }
}

/// Journal the copy of `skill_id` just written at `target` (directory entry
/// `key`) from content hashed `source_hash`, for the agents whose rows naming
/// it do not say `copy` yet. `written_digest` is the digest of what was
/// written, taken before it was published
/// ([`crate::core::sync_engine::Deployment::written_digest`]): never one read
/// back from `target`, which another program may have changed by now. Call it
/// before those rows are written. Best effort: a journal that cannot be
/// written costs only its proof, so it is logged and the deployment goes on.
pub(crate) fn record_written_copy(
    store: &SkillStore,
    skill_id: &str,
    key: PathBuf,
    target: &Path,
    written_digest: &str,
    pending_rows: Vec<String>,
    source_hash: Option<&str>,
) {
    if pending_rows.is_empty() {
        return;
    }
    let mut journal = Journal::load(store);
    journal.record(PendingCopy {
        ownership_key: key,
        target_path: target.to_path_buf(),
        skill_id: skill_id.to_string(),
        written_tree_digest: written_digest.to_string(),
        source_hash: source_hash.map(str::to_string),
        pending_rows,
        pending_startup_report: Vec::new(),
    });
    if let Err(err) = journal.save(store) {
        log::warn!(
            "Cannot journal the copy written at {}: {err:#}",
            target.display()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn store_in(dir: &Path) -> SkillStore {
        SkillStore::new(&dir.join("test.db")).unwrap()
    }

    fn row(skill_id: &str, tool: &str, target: &Path, mode: &str) -> SkillTargetRecord {
        SkillTargetRecord {
            id: format!("{skill_id}-{tool}"),
            skill_id: skill_id.to_string(),
            tool: tool.to_string(),
            target_path: target.to_string_lossy().to_string(),
            mode: mode.to_string(),
            status: "ok".to_string(),
            synced_at: Some(1),
            last_error: None,
            source_hash: None,
        }
    }

    fn written_copy(dir: &Path) -> PathBuf {
        let target = dir.join("agents").join("demo");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("SKILL.md"), "# demo").unwrap();
        target
    }

    fn key(target: &Path) -> PathBuf {
        ownership_key(target, &mut HashMap::new())
    }

    fn pending(tools: &[&str]) -> Vec<String> {
        tools.iter().map(|tool| tool.to_string()).collect()
    }

    const STAGED_DIGEST: &str = "digest of the staged copy";

    #[test]
    fn a_written_copy_is_journaled_beside_the_database_until_its_rows_follow() {
        let tmp = tempdir().unwrap();
        let store = store_in(tmp.path());
        let target = written_copy(tmp.path());
        let file = tmp.path().join(FILE_NAME);

        record_written_copy(
            &store,
            "demo",
            key(&target),
            &target,
            STAGED_DIGEST,
            Vec::new(),
            Some("h1"),
        );
        assert!(!file.exists(), "no row to follow: nothing journaled");

        record_written_copy(
            &store,
            "demo",
            key(&target),
            &target,
            STAGED_DIGEST,
            pending(&["antigravity", "claude_code"]),
            Some("h1"),
        );
        assert!(file.is_file());
        let journal = Journal::load(&store);
        let entry = journal
            .pending_write("demo", &key(&target), "claude_code")
            .expect("journaled");
        assert_eq!(
            entry.written_tree_digest, STAGED_DIGEST,
            "the digest of what was written, not one read back from the target"
        );
        assert_eq!(entry.source_hash.as_deref(), Some("h1"));
        assert!(journal
            .pending_write("demo", &key(&target), "cursor")
            .is_none());

        // Antigravity's row followed, Claude Code's did not.
        let mut journal = Journal::load(&store);
        let rows = [
            row("demo", "antigravity", &target, "copy"),
            row("demo", "claude_code", &target, "symlink"),
        ];
        journal.prune(&rows);
        journal.save(&store).unwrap();
        let journal = Journal::load(&store);
        assert!(journal
            .pending_write("demo", &key(&target), "antigravity")
            .is_none());
        assert!(journal
            .pending_write("demo", &key(&target), "claude_code")
            .is_some());

        let mut journal = Journal::load(&store);
        journal.prune(&[
            row("demo", "antigravity", &target, "copy"),
            row("demo", "claude_code", &target, "copy"),
        ]);
        journal.save(&store).unwrap();
        assert!(!file.exists(), "removed once nothing is pending");
    }

    #[test]
    fn a_deferred_report_stays_owed_until_acknowledged() {
        let tmp = tempdir().unwrap();
        let store = store_in(tmp.path());
        let target = written_copy(tmp.path());
        record_written_copy(
            &store,
            "demo",
            key(&target),
            &target,
            STAGED_DIGEST,
            pending(&["claude_code"]),
            None,
        );

        let mut journal = Journal::load(&store);
        journal.defer_report("demo", &key(&target), "cursor");
        journal.defer_report("demo", &key(&target), "claude_code");
        let unhealed = [row("demo", "claude_code", &target, "symlink")];
        assert!(
            journal.owed_reports(&unhealed).is_empty(),
            "not recorded yet"
        );
        journal.prune(&unhealed);
        journal.save(&store).unwrap();

        // A pass that heals the row, such as a sync-mode change in Settings,
        // leaves the report for a start to announce.
        let healed = [row("demo", "claude_code", &target, "copy")];
        let mut journal = Journal::load(&store);
        journal.prune(&healed);
        journal.save(&store).unwrap();
        let owed = [("demo".to_string(), "claude_code".to_string())];
        assert_eq!(Journal::load(&store).owed_reports(&healed), owed);
        assert_eq!(
            Journal::load(&store).owed_reports(&healed),
            owed,
            "reading it takes nothing"
        );

        let mut journal = Journal::load(&store);
        journal.acknowledge_reports(&owed);
        journal.save(&store).unwrap();
        assert!(!tmp.path().join(FILE_NAME).exists());
        assert!(Journal::load(&store).owed_reports(&healed).is_empty());
    }

    #[test]
    fn a_copy_gone_from_disk_has_nothing_left_to_prove() {
        let tmp = tempdir().unwrap();
        let store = store_in(tmp.path());
        let target = written_copy(tmp.path());
        record_written_copy(
            &store,
            "demo",
            key(&target),
            &target,
            STAGED_DIGEST,
            pending(&["claude_code"]),
            None,
        );
        let mut journal = Journal::load(&store);
        journal.defer_report("demo", &key(&target), "claude_code");

        fs::remove_dir_all(&target).unwrap();
        journal.prune(&[row("demo", "claude_code", &target, "symlink")]);
        journal.save(&store).unwrap();
        assert!(!tmp.path().join(FILE_NAME).exists());
    }

    #[test]
    fn a_garbled_journal_is_read_as_empty_and_replaced() {
        let tmp = tempdir().unwrap();
        let store = store_in(tmp.path());
        let target = written_copy(tmp.path());
        fs::write(tmp.path().join(FILE_NAME), "{ not json").unwrap();
        assert!(Journal::load(&store)
            .pending_write("demo", &key(&target), "claude_code")
            .is_none());

        record_written_copy(
            &store,
            "demo",
            key(&target),
            &target,
            STAGED_DIGEST,
            pending(&["claude_code"]),
            None,
        );
        assert!(Journal::load(&store)
            .pending_write("demo", &key(&target), "claude_code")
            .is_some());
    }
}
