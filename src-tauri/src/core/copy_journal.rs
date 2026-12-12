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
//! The journal also keeps what a conversion pass at app start owes its notice
//! and audit. A copy that pass writes is owed with its journal entry, and a
//! link it publishes on its own, before any row, so neither a row that fails
//! nor another pass that heals it can lose the conversion. Every conversion a
//! start announces stays owed until its audit row is written, and only then
//! is it taken out, so each is audited once.
//!
//! It is one small JSON file beside the database, in the library's base
//! directory and never in a skills or agent directory, and it needs no
//! migration. Losing it, or failing to write it, costs only what it keeps: an
//! unrecorded copy is then recognized by the library's current content alone,
//! and a conversion still owed is not announced.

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
}

/// A conversion at app start still to be announced and audited.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct OwedReport {
    skill_id: String,
    tool: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct StoredJournal {
    #[serde(default)]
    entries: Vec<PendingCopy>,
    /// Kept apart from the entries: a conversion stays owed after the rows of
    /// its copy followed and its entry is gone.
    #[serde(default)]
    owed_reports: Vec<OwedReport>,
}

/// The journal as read from disk, saved back only if it changed.
#[derive(Debug, Default)]
pub(crate) struct Journal {
    stored: StoredJournal,
    saved: StoredJournal,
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
        let stored = match serde_json::from_slice::<StoredJournal>(&bytes) {
            Ok(stored) => stored,
            Err(err) => {
                log::warn!("Ignoring {}, which cannot be parsed: {err}", path.display());
                StoredJournal::default()
            }
        };
        Self {
            saved: stored.clone(),
            stored,
            writable: true,
        }
    }

    /// Write the journal back if it changed: through a temporary file and a
    /// rename, so it is never half written, and removed once empty.
    pub(crate) fn save(&mut self, store: &SkillStore) -> anyhow::Result<()> {
        if !self.writable || self.stored == self.saved {
            return Ok(());
        }
        let path = journal_path(store);
        if self.stored.entries.is_empty() && self.stored.owed_reports.is_empty() {
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(err.into()),
            }
        } else {
            let mut bytes = serde_json::to_vec_pretty(&self.stored)?;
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
        self.saved = self.stored.clone();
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
        self.stored.entries.iter().find(|entry| {
            entry.skill_id == skill_id
                && entry.ownership_key == key
                && entry.pending_rows.iter().any(|pending| pending == tool)
        })
    }

    /// A new write at the same entry replaces the digest of the one before;
    /// rows still pending from it are kept.
    fn record(&mut self, written: PendingCopy) {
        let existing = self.stored.entries.iter_mut().find(|entry| {
            entry.skill_id == written.skill_id && entry.ownership_key == written.ownership_key
        });
        let Some(existing) = existing else {
            self.stored.entries.push(written);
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

    /// The conversions of these `(skill_id, tool)` pairs at app start are to
    /// be announced and audited: they stay owed until
    /// [`Self::acknowledge_reports`].
    pub(crate) fn owe_reports(&mut self, pairs: &[(String, String)]) {
        for (skill_id, tool) in pairs {
            let owed = OwedReport {
                skill_id: skill_id.clone(),
                tool: tool.clone(),
            };
            if !self.stored.owed_reports.contains(&owed) {
                self.stored.owed_reports.push(owed);
            }
        }
    }

    /// The `(skill_id, tool)` pairs whose conversion at app start is still to
    /// be announced and audited, whatever their rows say now. Reading them
    /// takes nothing.
    pub(crate) fn owed_reports(&self) -> Vec<(String, String)> {
        self.stored
            .owed_reports
            .iter()
            .map(|owed| (owed.skill_id.clone(), owed.tool.clone()))
            .collect()
    }

    /// The conversions `reported` were announced and audited: forget them.
    pub(crate) fn acknowledge_reports(&mut self, reported: &[(String, String)]) {
        self.stored.owed_reports.retain(|owed| {
            !reported
                .iter()
                .any(|(skill_id, tool)| *skill_id == owed.skill_id && *tool == owed.tool)
        });
    }

    /// Forget what no longer needs proving, by the current `rows`: a pending
    /// row that says `copy` now, names another entry or is gone; every
    /// pending row of a copy that is gone itself (a link or nothing is there
    /// now); and the entries left with none. A conversion stays owed while
    /// its row exists: only an undeployed pair has nothing to announce.
    pub(crate) fn prune(&mut self, rows: &[SkillTargetRecord]) {
        let mut memo = HashMap::new();
        for entry in &mut self.stored.entries {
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
            entry.pending_rows = still_pending;
        }
        self.stored
            .entries
            .retain(|entry| !entry.pending_rows.is_empty());
        self.stored
            .owed_reports
            .retain(|owed| row_for(rows, &owed.skill_id, &owed.tool).is_some());
    }
}

/// A copy just written over a recorded link, to journal before the rows that
/// name it are brought to it.
pub(crate) struct WrittenCopy<'a> {
    pub skill_id: &'a str,
    /// The directory entry, as [`ownership_key`] names it.
    pub key: PathBuf,
    pub target: &'a Path,
    /// The digest of what was written, taken before it was published
    /// ([`crate::core::sync_engine::Deployment::written_digest`]): never one
    /// read back from `target`, which another program may have changed by now.
    pub written_digest: &'a str,
    /// The library's content hash it was written from.
    pub source_hash: Option<&'a str>,
    /// Agents whose rows naming it do not say `copy` yet.
    pub pending_rows: Vec<String>,
    /// Those of them whose conversion at app start the copy makes: owed to
    /// the start's notice and audit from now on ([`Journal::owe_reports`]).
    pub owed_reports: Vec<String>,
}

/// Journal `written`, in one write with the conversions it owes. Call it
/// before the rows naming the copy are written. Best effort: a journal that
/// cannot be written costs only its proof, so it is logged and the deployment
/// goes on.
pub(crate) fn record_written_copy(store: &SkillStore, written: WrittenCopy<'_>) {
    if written.pending_rows.is_empty() {
        return;
    }
    let mut journal = Journal::load(store);
    let owed: Vec<(String, String)> = written
        .owed_reports
        .into_iter()
        .map(|tool| (written.skill_id.to_string(), tool))
        .collect();
    journal.owe_reports(&owed);
    journal.record(PendingCopy {
        ownership_key: written.key,
        target_path: written.target.to_path_buf(),
        skill_id: written.skill_id.to_string(),
        written_tree_digest: written.written_digest.to_string(),
        source_hash: written.source_hash.map(str::to_string),
        pending_rows: written.pending_rows,
    });
    if let Err(err) = journal.save(store) {
        log::warn!(
            "Cannot journal the copy written at {}: {err:#}",
            written.target.display()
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

    fn tools(tools: &[&str]) -> Vec<String> {
        tools.iter().map(|tool| tool.to_string()).collect()
    }

    const STAGED_DIGEST: &str = "digest of the staged copy";

    /// Journal the copy of `demo` written at `target`, for the rows of
    /// `pending` agents, owing the conversion of `owed` ones.
    fn journal_copy(store: &SkillStore, target: &Path, pending: &[&str], owed: &[&str]) {
        record_written_copy(
            store,
            WrittenCopy {
                skill_id: "demo",
                key: key(target),
                target,
                written_digest: STAGED_DIGEST,
                source_hash: Some("h1"),
                pending_rows: tools(pending),
                owed_reports: tools(owed),
            },
        );
    }

    fn owed(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(skill_id, tool)| (skill_id.to_string(), tool.to_string()))
            .collect()
    }

    #[test]
    fn a_written_copy_is_journaled_beside_the_database_until_its_rows_follow() {
        let tmp = tempdir().unwrap();
        let store = store_in(tmp.path());
        let target = written_copy(tmp.path());
        let file = tmp.path().join(FILE_NAME);

        journal_copy(&store, &target, &[], &[]);
        assert!(!file.exists(), "no row to follow: nothing journaled");

        journal_copy(&store, &target, &["antigravity", "claude_code"], &[]);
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
        assert!(
            journal.owed_reports().is_empty(),
            "no conversion at startup"
        );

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

    /// Round 6: a conversion at app start is owed from the moment its copy is
    /// journaled, and outlives the entry once the rows follow, whichever pass
    /// brings them there.
    #[test]
    fn a_conversion_owed_with_its_copy_stays_owed_until_acknowledged() {
        let tmp = tempdir().unwrap();
        let store = store_in(tmp.path());
        let target = written_copy(tmp.path());
        let file = tmp.path().join(FILE_NAME);

        journal_copy(
            &store,
            &target,
            &["antigravity", "claude_code"],
            &["antigravity"],
        );
        journal_copy(&store, &target, &["antigravity"], &["antigravity"]);
        let expected = owed(&[("demo", "antigravity")]);
        assert_eq!(Journal::load(&store).owed_reports(), expected, "owed once");

        let mut journal = Journal::load(&store);
        journal.prune(&[
            row("demo", "antigravity", &target, "copy"),
            row("demo", "claude_code", &target, "copy"),
        ]);
        journal.save(&store).unwrap();
        let journal = Journal::load(&store);
        assert!(journal
            .pending_write("demo", &key(&target), "antigravity")
            .is_none());
        assert!(
            file.is_file(),
            "the rows followed, the report is still owed"
        );
        assert_eq!(journal.owed_reports(), expected);
        assert_eq!(
            Journal::load(&store).owed_reports(),
            expected,
            "reading it takes nothing"
        );

        let mut journal = Journal::load(&store);
        journal.acknowledge_reports(&expected);
        journal.save(&store).unwrap();
        assert!(!file.exists());
        assert!(Journal::load(&store).owed_reports().is_empty());
    }

    #[test]
    fn a_copy_gone_from_disk_has_nothing_left_to_prove() {
        let tmp = tempdir().unwrap();
        let store = store_in(tmp.path());
        let target = written_copy(tmp.path());
        journal_copy(&store, &target, &["claude_code"], &[]);

        let mut journal = Journal::load(&store);
        fs::remove_dir_all(&target).unwrap();
        journal.prune(&[row("demo", "claude_code", &target, "symlink")]);
        journal.save(&store).unwrap();
        assert!(!tmp.path().join(FILE_NAME).exists());
    }

    /// Round 6: what a start owes is not judged by the copy or the row's mode,
    /// only forgotten with the deployment itself.
    #[test]
    fn an_owed_conversion_is_forgotten_only_with_its_deployment() {
        let tmp = tempdir().unwrap();
        let store = store_in(tmp.path());
        let target = written_copy(tmp.path());
        journal_copy(&store, &target, &["claude_code"], &["claude_code"]);

        let mut journal = Journal::load(&store);
        fs::remove_dir_all(&target).unwrap();
        journal.prune(&[row("demo", "claude_code", &target, "symlink")]);
        journal.save(&store).unwrap();
        let journal = Journal::load(&store);
        assert!(journal
            .pending_write("demo", &key(&target), "claude_code")
            .is_none());
        assert_eq!(journal.owed_reports(), owed(&[("demo", "claude_code")]));

        let mut journal = Journal::load(&store);
        journal.prune(&[row("demo", "cursor", &target, "copy")]);
        journal.save(&store).unwrap();
        assert!(!tmp.path().join(FILE_NAME).exists(), "undeployed");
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

        journal_copy(&store, &target, &["claude_code"], &[]);
        assert!(Journal::load(&store)
            .pending_write("demo", &key(&target), "claude_code")
            .is_some());
    }
}
