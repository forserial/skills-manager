//! sm-wm7: "Use remote" sets the local skill folder aside instead of deleting it.
//!
//! The check before "Use remote" ([`super::ensure_use_remote_loses_nothing`])
//! reads the local skill folder once. An editor or an agent can still save a
//! file into it afterwards, or into the remote copy once that is in place, and
//! deleting either folder would take the file with it. So the local folder is
//! moved, never deleted, to a private folder beside the library: on the same
//! volume, and out of every Git commit. A record there says what the
//! resolution changes, each change before it is made. No move replaces what is
//! at its destination.
//!
//! A copy set aside is deleted only once a check against the safety snapshot,
//! or the pinned remote version, and the app's standard ignore lines finds
//! nothing new in it, and then file by file, each only while it holds what the
//! check read ([`super::checked_removal`]). Whatever cannot go back, or holds
//! files that no backup holds, stays in the private folder: the record says so
//! before anything more is deleted, and the message says where.
//!
//! When the app stops part way, the next start finishes the resolution if its
//! commit landed, or undoes it, before the reindex looks for folders. Each
//! step looks at what an earlier run left, so a start that stops too is taken
//! up by the one after. A start touches only the folders whose record names
//! its own library, and keeps the reindex off the library while one is left.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use git2::{Commit, ObjectType, Oid, Repository, Tree, TreeWalkMode, TreeWalkResult};
use serde::{Deserialize, Serialize};

use super::checked_removal;
use super::hidden_edits::{self, TrackedFile};
use super::ignore_rules::IgnoreRules;
use super::{LOST_FILES, SafetySnapshot, collect_files, git_path_text, name_paths, open_repository, with_slashes};
use crate::core::central_repo;
use crate::core::fork_files::{self, ForkConcern};
use crate::core::git_command::git_command;
use crate::core::merge::protocol::{self, TRAILER_RESOLVED};
use crate::core::repo_lock::{self, RepoLock};

/// Beside the library: one folder in it for each "Use remote" under way.
/// Libraries in one folder share it.
const RECOVERY_ROOT: &str = ".sm-use-remote-recovery";
const RECORD: &str = "record.json";
/// The skill's record file as it was before "Use remote".
const PRIOR_RECORD: &str = "prior-record.json";
/// Written right after the resolution commit, with its id.
const COMMITTED: &str = "committed.json";
/// The local skill folder, below its path in the library.
const PARKED: &str = "parked";
/// The remote copy taken back out of the library, below its path there.
const PLACED: &str = "placed";
/// The skill's files beside its record that the resolution rewrites or
/// removes, with the names of their copies as they were before it.
const FORK_FILES: [(ForkConcern, &str); 2] =
    [(ForkConcern::Baseline, "prior-baseline.json"), (ForkConcern::AutoHold, "prior-auto-hold.json")];

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Record {
    library: PathBuf,
    skill_id: String,
    /// The skill's record file in the library.
    record_file: PathBuf,
    /// Whether that file was there. `prior-record.json` holds it if so.
    had_record: bool,
    /// The skill's baseline and automatic hold as they were (Codex #26).
    fork_files: Vec<PriorFile>,
    /// Where the local skill folder is in the library.
    local_path: Option<String>,
    /// None when the remote side deleted the skill.
    remote: Option<RemoteCopy>,
    /// Set before the remote copy moves into the library, and cleared once it
    /// is taken back out: meanwhile, what is at its path is the remote copy,
    /// or what was written into it since (AGY MINOR-2).
    placed_remote: bool,
    /// The folders made in the library for the remote copy, outermost first.
    /// An undo removes these, when empty, and no other (Codex #18).
    created_parents: Vec<String>,
    /// HEAD before the resolution.
    head_before: String,
    safety_tree: String,
    /// Something here is kept for the user: nothing more is deleted from it.
    kept: bool,
    /// The resolution was finished or undone, and the user told what is kept.
    /// The next start leaves it alone.
    settled: bool,
}

impl Record {
    /// Whether this is the record of the library at `skills_dir`. Another
    /// library in the same folder shares the recovery folder (Codex #3).
    fn belongs_to(&self, skills_dir: &Path) -> bool {
        match (std::fs::canonicalize(&self.library), std::fs::canonicalize(skills_dir)) {
            (Ok(recorded), Ok(library)) => recorded == library,
            _ => false,
        }
    }
}

/// A file that the resolution may change, and the name of its copy here.
/// `None` when it was not there.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PriorFile {
    path: PathBuf,
    copy: Option<String>,
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct RemoteCopy {
    path: String,
    /// The tree of the skill folder in the pinned remote commit.
    content: String,
    /// Where it is extracted before it moves into the library.
    staged: PathBuf,
}

#[derive(Serialize, Deserialize)]
struct Committed {
    commit: String,
}

/// Why a copy set aside was not deleted.
enum NotDeleted {
    /// It was kept before, for a reason given then.
    KeptBefore,
    Unreadable(anyhow::Error),
    Unbacked(BTreeSet<String>),
    /// A file in it changed, was held open for writing or arrived while it
    /// was being deleted.
    Changed(String),
}

impl NotDeleted {
    /// Says why `copy`, set aside at `folder`, is kept there.
    fn about(&self, copy: &str, folder: &Path) -> String {
        let folder = folder.display();
        match self {
            Self::KeptBefore => format!("{copy} is kept at {folder}"),
            Self::Unreadable(e) => format!("{copy} could not be checked ({e:#}); it is kept at {folder}"),
            Self::Unbacked(files) => format!(
                "{LOST_FILES} were written into {copy} while it ran: {} — kept at {folder}",
                name_paths(files)
            ),
            Self::Changed(what) => format!(
                "{LOST_FILES} may have been written into {copy} while it was deleted: {what} — the \
                 rest is kept at {folder}"
            ),
        }
    }
}

/// A "Use remote" under way, from before it changes the library until its
/// commit has landed or it has been undone.
pub(crate) struct UseRemoteRecovery {
    dir: PathBuf,
    record: Record,
}

impl UseRemoteRecovery {
    /// Writes the record of a "Use remote" that replaces the skill folder at
    /// `local_path` with the remote one at `remote` (its path, its content
    /// tree and where it is staged), or deletes it, before the library
    /// changes. Once it has, the staged folder is this record's to remove.
    pub(crate) fn begin(
        skills_dir: &Path,
        skill_id: &str,
        safety_tree: Oid,
        record_file: &Path,
        local_path: Option<&str>,
        remote: Option<(&str, Oid, &Path)>,
    ) -> Result<Self> {
        let head_before = open_repository(skills_dir)?.head()?.peel_to_commit()?.id();
        let dir = recovery_root(skills_dir)?.join(uuid::Uuid::now_v7().to_string());
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("failed to create {}", dir.display()))?;

        let mut recovery = Self {
            dir,
            record: Record {
                library: skills_dir.to_path_buf(),
                skill_id: skill_id.to_string(),
                record_file: record_file.to_path_buf(),
                had_record: false,
                fork_files: Vec::new(),
                local_path: local_path.map(str::to_string),
                remote: remote.map(|(path, content, staged)| RemoteCopy {
                    path: path.to_string(),
                    content: content.to_string(),
                    staged: staged.to_path_buf(),
                }),
                placed_remote: false,
                created_parents: Vec::new(),
                head_before: head_before.to_string(),
                safety_tree: safety_tree.to_string(),
                kept: false,
                settled: false,
            },
        };
        // A start never touches a folder without its record (Codex #3), and
        // the record appears whole, by a rename, once the folder is ready.
        if let Err(e) = recovery.save_prior_files() {
            if let Err(err) = recovery.remove() {
                log::warn!("\"Use remote\": could not remove {}: {err:#}", recovery.dir.display());
            }
            return Err(e);
        }
        Ok(recovery)
    }

    fn save_prior_files(&mut self) -> Result<()> {
        self.record.had_record = save_copy(&self.record.record_file, &self.dir.join(PRIOR_RECORD))?;
        for (concern, copy) in FORK_FILES {
            let path = fork_files::path_for(concern, &self.record.skill_id)?;
            let was_there = save_copy(&path, &self.dir.join(copy))?;
            self.record.fork_files.push(PriorFile { path, copy: was_there.then(|| copy.to_string()) });
        }
        self.save()
    }

    /// Moves the local skill folder out of the library. Stops when the folder
    /// cannot move, or holds a file that no backup holds: one saved since the
    /// check before "Use remote".
    pub(crate) fn park(&self) -> Result<()> {
        let Some(local) = &self.record.local_path else {
            return Ok(());
        };
        let folder = self.record.library.join(local);
        hooks::run("use_remote.before_park", &folder);
        match std::fs::symlink_metadata(&folder) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e).with_context(|| format!("failed to read {}", folder.display())),
            Ok(_) => {}
        }

        let parked = self.dir.join(PARKED).join(local);
        create_parent(&parked)?;
        crate::core::fail_points::hit("use_remote.park")
            .and_then(|()| move_no_replace(&folder, &parked))
            .with_context(|| {
                format!("\"Use remote\" could not move the local skill folder {} aside", folder.display())
            })?;
        hooks::run("use_remote.after_park", &parked);

        let arrived = self.unbacked_in_parked()?;
        if !arrived.is_empty() {
            bail!(
                "\"Use remote\" stopped: {LOST_FILES} arrived in the local skill folder while it \
                 ran: {} — move them out of the library, then try again",
                name_paths(&arrived)
            );
        }
        hooks::run("use_remote.after_check", &parked);
        Ok(())
    }

    /// Records that the remote copy moves into the library, then makes the
    /// folders around it that are missing, each recorded before it is made.
    pub(crate) fn make_room_for_remote_copy(&mut self) -> Result<()> {
        let Some(remote) = &self.record.remote else {
            return Ok(());
        };
        let library = self.record.library.clone();
        let mut missing: Vec<String> = Path::new(&remote.path)
            .ancestors()
            .skip(1)
            .filter(|folder| !folder.as_os_str().is_empty())
            .take_while(|folder| !is_there(&library.join(folder)))
            .map(with_slashes)
            .collect();
        missing.reverse();
        self.record.placed_remote = true;
        self.record.created_parents.clone_from(&missing);
        self.save()?;

        for folder in &missing {
            match std::fs::create_dir(library.join(folder)) {
                Ok(()) => {}
                // Made by someone else meanwhile: not this resolution's to remove.
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                    self.record.created_parents.retain(|made| made != folder);
                    self.save()?;
                }
                Err(e) => {
                    return Err(e)
                        .with_context(|| format!("failed to create {}", library.join(folder).display()));
                }
            }
        }
        Ok(())
    }

    /// Notes, right after the resolution commit, that it landed: from then on
    /// a start finishes the resolution, and never undoes it (Codex #4).
    pub(crate) fn committed(&self) {
        let written = open_repository(&self.record.library)
            .and_then(|repo| Ok(repo.head()?.peel_to_commit()?.id().to_string()))
            .and_then(|commit| Ok(serde_json::to_vec(&Committed { commit })?))
            .and_then(|bytes| write_atomically(&self.dir, COMMITTED, &bytes));
        if let Err(e) = written {
            // A start then looks for the commit in the history instead.
            log::warn!("\"Use remote\": could not note its commit in {}: {e:#}", self.dir.display());
        }
    }

    /// Puts the library back as it was before "Use remote", and returns
    /// `failure` with where anything that could not go back is kept.
    pub(crate) fn roll_back(mut self, failure: anyhow::Error) -> anyhow::Error {
        hooks::run("use_remote.before_roll_back", &self.record.library);
        let kept = self.undo();
        match self.settle(kept) {
            None => failure,
            Some(kept) => failure.context(format!("\"Use remote\" was undone, but {kept}")),
        }
    }

    /// After the resolution commit: deletes the local copy, unless a file
    /// that no backup holds was written into it meanwhile.
    pub(crate) fn finish(mut self) -> Result<()> {
        hooks::run("use_remote.before_finish", &self.dir);
        let mut kept = Vec::new();
        if let Some(parked) = self.parked_folder() {
            if let Err(why) = self.delete_checked(&parked, Self::unbacked_in_parked) {
                kept.push(why.about("the local copy", &parked));
            }
        }
        match self.settle(kept) {
            None => Ok(()),
            Some(kept) => bail!("\"Use remote\" finished, but {kept}"),
        }
    }

    /// Takes the remote copy out of the library, puts the skill's record and
    /// the local folder back, and says what is kept instead. Each step looks
    /// at what an earlier run of it left (Codex #1).
    fn undo(&mut self) -> Vec<String> {
        let mut kept = Vec::new();
        if let Some(remote) = &self.record.remote {
            remove_dir_all_if_there(&remote.staged);
        }
        kept.extend(self.take_out_remote_copy());
        if let Err(e) = self.reset_index() {
            kept.push(format!("the index still holds what the resolution staged ({e:#})"));
        }
        self.remove_created_parents();
        if let Err(e) = self.put_back_record_file() {
            kept.push(format!(
                "the skill's record could not go back ({e:#}); its copy is kept at {}",
                self.dir.join(PRIOR_RECORD).display()
            ));
        }
        kept.extend(self.put_back_fork_files());
        if let Err(e) = self.put_back_local_folder() {
            let parked = self.parked_folder().unwrap_or_else(|| self.dir.clone());
            kept.push(format!(
                "the local skill folder could not go back ({e:#}); it is kept at {}",
                parked.display()
            ));
        }
        kept
    }

    /// Moves the remote copy out of the library, unless an earlier run did,
    /// and deletes it when it holds only the pinned remote version. Otherwise
    /// says where it is kept.
    fn take_out_remote_copy(&mut self) -> Option<String> {
        let remote = self.record.remote.clone()?;
        let placed = self.dir.join(PLACED).join(&remote.path);
        if self.record.placed_remote {
            let in_library = self.record.library.join(&remote.path);
            if !is_there(&placed) && is_there(&in_library) {
                let moved = create_parent(&placed).and_then(|()| Ok(move_no_replace(&in_library, &placed)?));
                if let Err(e) = moved {
                    return Some(format!("the remote copy was kept at {} ({e:#})", in_library.display()));
                }
                hooks::run("use_remote.after_take_out", &placed);
            }
            // What comes to that path from now on, the local folder put back
            // included, is no remote copy.
            self.record.placed_remote = false;
            if let Err(e) = self.save() {
                self.keep();
                return Some(format!(
                    "the remote copy is kept at {} (its record could not be saved: {e:#})",
                    self.dir.display()
                ));
            }
        }
        if !is_there(&placed) {
            return None;
        }
        let deleted = self.delete_checked(&placed, Self::unbacked_in_placed);
        deleted.err().map(|why| why.about("the remote copy", &placed))
    }

    /// Deletes the copy set aside at `folder` when `unbacked` finds nothing
    /// in it that no backup holds: file by file, each while it still holds
    /// what was read before the check (Codex #2). Whatever stops that is
    /// kept, and the record says so before this returns.
    fn delete_checked(
        &mut self,
        folder: &Path,
        unbacked: fn(&Self) -> Result<BTreeSet<String>>,
    ) -> Result<(), NotDeleted> {
        if self.record.kept {
            return Err(NotDeleted::KeptBefore);
        }
        let deleted = checked_removal::look(folder)
            .map_err(NotDeleted::Unreadable)
            .and_then(|seen| match unbacked(self) {
                Ok(files) if files.is_empty() => Ok(seen),
                Ok(files) => Err(NotDeleted::Unbacked(files)),
                Err(e) => Err(NotDeleted::Unreadable(e)),
            })
            .and_then(|seen| {
                hooks::run("use_remote.before_delete", folder);
                seen.delete().map_err(NotDeleted::Changed)
            });
        if deleted.is_err() {
            self.keep();
        }
        deleted
    }

    /// Puts the index back as HEAD has the paths the resolution changes: a
    /// commit refused after they were staged leaves them there (Codex #26).
    fn reset_index(&self) -> Result<()> {
        let library = &self.record.library;
        let record_file = with_slashes(self.record.record_file.strip_prefix(library)?);
        let remote_path = self.record.remote.as_ref().map(|remote| &remote.path);
        let fork_files: Vec<String> = self
            .record
            .fork_files
            .iter()
            .filter_map(|file| Some(with_slashes(file.path.strip_prefix(library).ok()?)))
            .collect();
        let paths = self.record.local_path.iter().chain(remote_path).chain([&record_file]).chain(&fork_files);

        let mut command = git_command();
        command.arg("-C").arg(library).args(["reset", "-q", "HEAD", "--"]);
        command.args(paths.map(|path| format!(":(literal){path}")));
        let output = command.output().context("failed to run git")?;
        if !output.status.success() {
            bail!("git reset failed: {}", String::from_utf8_lossy(&output.stderr).trim());
        }
        Ok(())
    }

    /// Removes the folders made for the remote copy, innermost first, each
    /// only when empty (Codex #18).
    fn remove_created_parents(&mut self) {
        if self.record.created_parents.is_empty() {
            return;
        }
        for folder in self.record.created_parents.iter().rev() {
            let _ = std::fs::remove_dir(self.record.library.join(folder));
        }
        // Once the local folder is back, one of these may be its own.
        self.record.created_parents.clear();
        if let Err(e) = self.save() {
            log::warn!("\"Use remote\": could not update {}: {e:#}", self.dir.display());
        }
    }

    fn put_back_record_file(&self) -> Result<()> {
        let copy = self.record.had_record.then(|| self.dir.join(PRIOR_RECORD));
        put_back(&self.record.record_file, copy.as_deref())
    }

    /// Puts the skill's baseline and automatic hold back as they were: the
    /// resolution set them for the remote version (Codex #26). Says where
    /// the copy of each that could not go back is kept.
    fn put_back_fork_files(&self) -> Vec<String> {
        let mut kept = Vec::new();
        for file in &self.record.fork_files {
            let copy = file.copy.as_ref().map(|copy| self.dir.join(copy));
            if let Err(e) = put_back(&file.path, copy.as_deref()) {
                kept.push(match copy {
                    Some(copy) => format!(
                        "{} could not go back ({e:#}); its copy is kept at {}",
                        file.path.display(),
                        copy.display()
                    ),
                    None => format!("{} could not be removed ({e:#})", file.path.display()),
                });
            }
        }
        kept
    }

    fn put_back_local_folder(&self) -> Result<()> {
        let (Some(local), Some(parked)) = (&self.record.local_path, self.parked_folder()) else {
            return Ok(());
        };
        let folder = self.record.library.join(local);
        create_parent(&folder)?;
        Ok(move_no_replace(&parked, &folder)?)
    }

    /// The local skill folder, when it is set aside here.
    fn parked_folder(&self) -> Option<PathBuf> {
        let parked = self.dir.join(PARKED).join(self.record.local_path.as_ref()?);
        is_there(&parked).then_some(parked)
    }

    /// The files in the local folder set aside that neither the safety
    /// snapshot nor the standard ignore lines account for.
    fn unbacked_in_parked(&self) -> Result<BTreeSet<String>> {
        let Some(local) = &self.record.local_path else {
            return Ok(BTreeSet::new());
        };
        let skills_dir = &self.record.library;
        let repo = open_repository(skills_dir)?;
        let safety = SafetySnapshot::read(&repo, skills_dir, Oid::from_str(&self.record.safety_tree)?)?;
        let folder = format!("{local}/");
        let held: HashMap<String, Oid> = safety
            .tracked
            .iter()
            .filter(|file| file.path.starts_with(&folder))
            .map(|file| (safety.key(&file.path), file.blob))
            .collect();
        unaccounted(skills_dir, &self.dir.join(PARKED), local, &held, |path| safety.key(path))
    }

    /// The files in the remote copy taken out that the pinned remote version
    /// and the standard ignore lines do not account for.
    fn unbacked_in_placed(&self) -> Result<BTreeSet<String>> {
        let Some(remote) = &self.record.remote else {
            return Ok(BTreeSet::new());
        };
        let skills_dir = &self.record.library;
        let repo = open_repository(skills_dir)?;
        let content = repo.find_tree(Oid::from_str(&remote.content)?)?;
        let mut held = HashMap::new();
        content.walk(TreeWalkMode::PreOrder, |folder, entry| {
            if entry.kind() == Some(ObjectType::Blob) {
                let name = git_path_text(entry.name_bytes());
                held.insert(format!("{}/{folder}{name}", remote.path), entry.id());
            }
            TreeWalkResult::Ok
        })?;
        unaccounted(skills_dir, &self.dir.join(PLACED), &remote.path, &held, str::to_string)
    }

    /// Whether the resolution commit landed: `committed.json` says so, or,
    /// for a stop just before that was written, a commit since `head_before`
    /// resolves this skill to this record's remote side. Any other commit
    /// made since says nothing about it (Codex #4).
    fn resolution_landed(&self) -> Result<bool> {
        if is_there(&self.dir.join(COMMITTED)) {
            return Ok(true);
        }
        let repo = open_repository(&self.record.library)?;
        let mut since = repo.revwalk()?;
        since.push_head()?;
        since.hide(Oid::from_str(&self.record.head_before)?)?;
        for commit in since {
            if self.is_the_resolution(&repo, &repo.find_commit(commit?)?)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn is_the_resolution(&self, repo: &Repository, commit: &Commit) -> Result<bool> {
        let message = String::from_utf8_lossy(commit.message_bytes());
        if !protocol::parse_trailer_ids(&message, TRAILER_RESOLVED).contains(&self.record.skill_id) {
            return Ok(false);
        }
        let tree = commit.tree()?;
        Ok(match &self.record.remote {
            // The remote copy is extracted with each link as a file that holds
            // its target: the commit holds the same blobs, under other modes.
            Some(remote) => match tree.get_path(Path::new(&remote.path)) {
                Ok(entry) if entry.kind() == Some(ObjectType::Tree) => {
                    let pinned = repo.find_tree(Oid::from_str(&remote.content)?)?;
                    blobs_by_path(&repo.find_tree(entry.id())?)? == blobs_by_path(&pinned)?
                }
                _ => false,
            },
            None => self
                .record
                .local_path
                .as_ref()
                .is_none_or(|local| tree.get_path(Path::new(local)).is_err()),
        })
    }

    fn save(&self) -> Result<()> {
        write_atomically(&self.dir, RECORD, &serde_json::to_vec_pretty(&self.record)?)
    }

    /// Marks what is here as kept, before anything more happens to it.
    fn keep(&mut self) {
        if self.record.kept {
            return;
        }
        self.record.kept = true;
        if let Err(e) = self.save() {
            log::warn!("\"Use remote\": could not mark {} as kept: {e:#}", self.dir.display());
        }
        hooks::run("use_remote.kept", &self.dir);
    }

    /// Ends the resolution's record. With nothing in `kept`, the private
    /// folder goes; otherwise the record says it was settled, and the text of
    /// `kept` is returned.
    fn settle(&mut self, mut kept: Vec<String>) -> Option<String> {
        if kept.is_empty() {
            match self.remove() {
                Ok(()) => return None,
                Err(e) => kept.push(format!("its private folder is kept at {} ({e:#})", self.dir.display())),
            }
        }
        self.keep();
        self.record.settled = true;
        if let Err(e) = self.save() {
            log::warn!("\"Use remote\": could not mark {} as settled: {e:#}", self.dir.display());
        }
        Some(kept.join("; "))
    }

    /// Deletes the private folder when it holds only the app's own files and
    /// empty folders. The record goes last, so that what a failure leaves
    /// still has one.
    fn remove(&self) -> Result<()> {
        for entry in std::fs::read_dir(&self.dir)? {
            let entry = entry?;
            let path = entry.path();
            match entry.file_name().to_str() {
                Some(PARKED | PLACED) => remove_empty_folders(&path)?,
                Some(RECORD) => {}
                Some(PRIOR_RECORD | COMMITTED) => std::fs::remove_file(&path)?,
                Some(name) if FORK_FILES.iter().any(|(_, copy)| *copy == name) => std::fs::remove_file(&path)?,
                Some(name) if is_written_atomically(name) => std::fs::remove_file(&path)?,
                _ => bail!("{} is not the app's", path.display()),
            }
        }
        match std::fs::remove_file(self.dir.join(RECORD)) {
            Err(e) if e.kind() != ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
        std::fs::remove_dir(&self.dir)?;
        if let Some(root) = self.dir.parent() {
            // Only when empty: another resolution, or another library, may
            // have a folder there.
            let _ = std::fs::remove_dir(root);
        }
        Ok(())
    }
}

/// Finishes or undoes each "Use remote" of the library that the app stopped
/// in, before the reindex looks for folders (sm-wm7). `false` when one was
/// left as it was, or something of it could not be settled: the reindex then
/// waits for a later start (Codex #17).
pub(crate) fn recover_at_startup() -> bool {
    recover_waiting(&central_repo::skills_dir(), repo_lock::FOREGROUND_WAIT)
}

/// [`recover_at_startup`] for the library at `skills_dir`, waiting up to
/// `wait` for the repo lock.
pub(crate) fn recover_waiting(skills_dir: &Path, wait: Duration) -> bool {
    // Every CLI command starts here: look first, so that a library with
    // nothing to recover is not locked for it.
    match needs_recovery(skills_dir) {
        Ok(false) => return true,
        Ok(true) => {}
        Err(e) => {
            note(format!("startup: could not look for an interrupted \"Use remote\": {e:#}"));
            return false;
        }
    }
    let _lock = match RepoLock::acquire_blocking("recover an interrupted \"Use remote\"", wait) {
        Ok(lock) => lock,
        Err(e) => {
            note(format!("startup: left an interrupted \"Use remote\" for the next start: {e:#}"));
            return false;
        }
    };
    recover_unlocked(skills_dir)
}

/// The work of [`recover_at_startup`]; the caller holds the repo lock.
pub(crate) fn recover_unlocked(skills_dir: &Path) -> bool {
    let Ok(root) = recovery_root(skills_dir) else { return true };
    let dirs = match folders_in(&root) {
        Ok(dirs) => dirs,
        Err(e) => {
            note(format!("startup: could not look for an interrupted \"Use remote\": {e:#}"));
            return false;
        }
    };
    let mut settled = true;
    for dir in dirs {
        match recover(skills_dir, dir) {
            Recovered::Nothing => {}
            Recovered::Noted(message) => note(message),
            Recovered::Failed(message) => {
                note(message);
                settled = false;
            }
        }
    }
    let _ = std::fs::remove_dir(&root);
    settled
}

enum Recovered {
    Nothing,
    /// Kept files of a resolution that may be another library's.
    Noted(String),
    /// This library's resolution, with what could not be settled.
    Failed(String),
}

/// Whether the recovery folder holds a record of this library that is not
/// settled yet, or one that cannot be read.
fn needs_recovery(skills_dir: &Path) -> Result<bool> {
    let Ok(root) = recovery_root(skills_dir) else { return Ok(false) };
    for dir in folders_in(&root)? {
        match read_record(&dir) {
            Ok(Some(record)) if !record.settled && record.belongs_to(skills_dir) => return Ok(true),
            Err(_) => return Ok(true),
            _ => {}
        }
    }
    Ok(false)
}

fn recover(skills_dir: &Path, dir: PathBuf) -> Recovered {
    let record = match read_record(&dir) {
        Ok(Some(record)) => record,
        // A resolution writing its first record now, or a folder that is no
        // resolution's: never touched (Codex #3).
        Ok(None) => return Recovered::Nothing,
        Err(e) if is_there(&dir.join(PARKED)) || is_there(&dir.join(PLACED)) => {
            return Recovered::Noted(format!(
                "startup: an interrupted \"Use remote\" left files that no backup holds, kept at \
                 {} (its record is unreadable: {e:#})",
                dir.display()
            ));
        }
        Err(_) => return Recovered::Nothing,
    };
    if record.settled || !record.belongs_to(skills_dir) {
        return Recovered::Nothing;
    }

    let mut recovery = UseRemoteRecovery { dir, record };
    match recovery.resolution_landed() {
        Ok(true) => match recovery.finish() {
            Ok(()) => Recovered::Nothing,
            Err(e) => Recovered::Failed(format!("startup: {e:#}")),
        },
        Ok(false) => {
            let kept = recovery.undo();
            match recovery.settle(kept) {
                None => Recovered::Nothing,
                Some(kept) => Recovered::Failed(format!(
                    "startup: an interrupted \"Use remote\" of {} was undone, but {kept}",
                    recovery.record.skill_id
                )),
            }
        }
        Err(e) => Recovered::Failed(format!(
            "startup: could not tell whether an interrupted \"Use remote\" finished ({e:#}); its \
             files are kept at {}",
            recovery.dir.display()
        )),
    }
}

/// The record in `dir`, or `None` when there is none.
fn read_record(dir: &Path) -> Result<Option<Record>> {
    match std::fs::read(dir.join(RECORD)) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn note(message: String) {
    log::warn!("{message}");
    central_repo::record_startup_error(message);
}

fn recovery_root(skills_dir: &Path) -> Result<PathBuf> {
    let beside = skills_dir.parent().context("the library has no folder around it")?;
    Ok(beside.join(RECOVERY_ROOT))
}

fn folders_in(root: &Path) -> Result<Vec<PathBuf>> {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("failed to read {}", root.display())),
    };
    let mut folders = Vec::new();
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            folders.push(entry.path());
        }
    }
    Ok(folders)
}

/// Writes `bytes` to `name` in `dir` through a temporary name: a stop part
/// way leaves the file as it was.
fn write_atomically(dir: &Path, name: &str, bytes: &[u8]) -> Result<()> {
    let temporary = dir.join(format!("{name}.tmp"));
    std::fs::write(&temporary, bytes)?;
    std::fs::rename(&temporary, dir.join(name))
        .with_context(|| format!("failed to write {}", dir.join(name).display()))
}

fn is_written_atomically(name: &str) -> bool {
    name.strip_suffix(".tmp").is_some_and(|name| [RECORD, COMMITTED].contains(&name))
}

/// The files under `root/folder`, a folder laid out by its path in the
/// library, that neither `held` (library paths by `key`, with their blobs)
/// nor the app's standard ignore lines account for, by library path.
fn unaccounted(
    skills_dir: &Path,
    root: &Path,
    folder: &str,
    held: &HashMap<String, Oid>,
    key: impl Fn(&str) -> String,
) -> Result<BTreeSet<String>> {
    let mut on_disk = Vec::new();
    collect_files(root, Path::new(folder), &mut on_disk)?;

    let mut unaccounted = Vec::new();
    let mut tracked = Vec::new();
    for path in on_disk {
        match held.get(&key(&path)) {
            Some(blob) => tracked.push(TrackedFile { path, blob: *blob }),
            None => unaccounted.push(path),
        }
    }
    unaccounted.extend(hidden_edits::find_under(root, skills_dir, &tracked)?.changed);
    if unaccounted.is_empty() {
        return Ok(BTreeSet::new());
    }

    let disposable = IgnoreRules::standard(skills_dir)?.ignored(&unaccounted)?;
    Ok(unaccounted.into_iter().filter(|path| !disposable.contains(path)).collect())
}

/// Copies `file` to `copy`, and says whether it was there to copy.
fn save_copy(file: &Path, copy: &Path) -> Result<bool> {
    match std::fs::read(file) {
        Ok(bytes) => {
            std::fs::write(copy, bytes).with_context(|| format!("failed to write {}", copy.display()))?;
            Ok(true)
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| format!("failed to read {}", file.display())),
    }
}

/// Puts `file` back as `copy` holds it, or removes it when there was no copy
/// because it was not there.
fn put_back(file: &Path, copy: Option<&Path>) -> Result<()> {
    let Some(copy) = copy else {
        return match std::fs::remove_file(file) {
            Err(e) if e.kind() != ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        };
    };
    let bytes = std::fs::read(copy)?;
    // Through a temporary name, as the app writes these files: `.tmp.` names
    // are swept and never committed (sm-69q.20).
    let temporary = file.with_extension(format!("json.tmp.{}", uuid::Uuid::now_v7()));
    std::fs::write(&temporary, bytes)?;
    if let Err(e) = std::fs::rename(&temporary, file) {
        let _ = std::fs::remove_file(&temporary);
        return Err(e.into());
    }
    Ok(())
}

/// The blobs in `tree` by their paths in it, whatever their modes.
fn blobs_by_path(tree: &Tree) -> Result<BTreeMap<String, Oid>> {
    let mut blobs = BTreeMap::new();
    tree.walk(TreeWalkMode::PreOrder, |folder, entry| {
        if entry.kind() == Some(ObjectType::Blob) {
            blobs.insert(format!("{folder}{}", git_path_text(entry.name_bytes())), entry.id());
        }
        TreeWalkResult::Ok
    })?;
    Ok(blobs)
}

fn is_there(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

fn create_parent(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    Ok(())
}

/// Removes `folder` and the folders in it, innermost first, as long as they
/// hold nothing else.
fn remove_empty_folders(folder: &Path) -> Result<()> {
    let entries = match std::fs::read_dir(folder) {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("failed to read {}", folder.display())),
    };
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            remove_empty_folders(&entry.path())?;
        }
    }
    std::fs::remove_dir(folder).with_context(|| format!("{} is not empty", folder.display()))
}

/// For the staged copy only: the app extracted it from Git beside the
/// library, under a name of its own.
fn remove_dir_all_if_there(path: &Path) {
    match std::fs::remove_dir_all(path) {
        Err(e) if e.kind() != ErrorKind::NotFound => {
            log::warn!("\"Use remote\": could not remove {}: {e}", path.display());
        }
        _ => {}
    }
}

/// Moves the folder at `from` to `to` only while nothing is at `to`, and only
/// on the same volume: a writer may have made either path again meanwhile,
/// and nothing there may be replaced.
#[cfg(windows)]
pub(super) fn move_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;
    let (from_wide, to_wide) = (wide_path(from)?, wide_path(to)?);
    // SAFETY: both are NUL-terminated UTF-16 paths that outlive the call.
    // Without MOVEFILE_REPLACE_EXISTING an occupied destination fails the
    // move, and without MOVEFILE_COPY_ALLOWED so does another volume.
    if unsafe { MoveFileExW(from_wide.as_ptr(), to_wide.as_ptr(), 0) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(windows))]
pub(super) fn move_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    match rename_no_replace(from, to) {
        // A file system, or a kernel, without it (Codex #18).
        Err(e) if matches!(e.kind(), ErrorKind::InvalidInput | ErrorKind::Unsupported) => {}
        moved => return moved,
    }
    // rename(2) never puts a folder over a file, a link or a non-empty
    // folder, but it does replace an empty one: look first. Only an empty
    // folder made in the instant between could still go, and it holds
    // nothing to lose. Another volume fails with EXDEV.
    match std::fs::symlink_metadata(to) {
        Ok(_) => return Err(ErrorKind::AlreadyExists.into()),
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    std::fs::rename(from, to)
}

/// rename(2) that fails with EEXIST when anything is at `to`. The libc crate
/// is not a dependency, so the call is declared here.
#[cfg(target_os = "linux")]
fn rename_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::ffi::{CString, c_char, c_int, c_uint};
    use std::os::unix::ffi::OsStrExt;

    unsafe extern "C" {
        fn renameat2(
            olddirfd: c_int,
            oldpath: *const c_char,
            newdirfd: c_int,
            newpath: *const c_char,
            flags: c_uint,
        ) -> c_int;
    }
    const AT_FDCWD: c_int = -100;
    const RENAME_NOREPLACE: c_uint = 1;

    let from = CString::new(from.as_os_str().as_bytes())?;
    let to = CString::new(to.as_os_str().as_bytes())?;
    // SAFETY: both are NUL-terminated paths that outlive the call.
    if unsafe { renameat2(AT_FDCWD, from.as_ptr(), AT_FDCWD, to.as_ptr(), RENAME_NOREPLACE) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// rename(2) that fails with EEXIST when anything is at `to`. The libc crate
/// is not a dependency, so the call is declared here.
#[cfg(target_os = "macos")]
fn rename_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::ffi::{CString, c_char, c_int, c_uint};
    use std::os::unix::ffi::OsStrExt;

    unsafe extern "C" {
        fn renamex_np(from: *const c_char, to: *const c_char, flags: c_uint) -> c_int;
    }
    const RENAME_EXCL: c_uint = 0x0000_0004;

    let from = CString::new(from.as_os_str().as_bytes())?;
    let to = CString::new(to.as_os_str().as_bytes())?;
    // SAFETY: both are NUL-terminated paths that outlive the call.
    if unsafe { renamex_np(from.as_ptr(), to.as_ptr(), RENAME_EXCL) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// `path` as a NUL-terminated wide string for a Win32 call, made absolute and
/// given the `\\?\` prefix when long, as std does for its own file calls.
#[cfg(windows)]
fn wide_path(path: &Path) -> std::io::Result<Vec<u16>> {
    use std::os::windows::ffi::OsStrExt;
    let absolute = std::path::absolute(path)?;
    let text = absolute.as_os_str();
    let is_short = text.len() < 248;
    let verbatim: std::ffi::OsString = if is_short || text.to_string_lossy().starts_with(r"\\") {
        text.to_os_string()
    } else {
        let mut prefixed = std::ffi::OsString::from(r"\\?\");
        prefixed.push(text);
        prefixed
    };
    Ok(verbatim.encode_wide().chain(std::iter::once(0)).collect())
}

/// Test steps that run code of a test's own at a named point of "Use remote",
/// with the folder the point is about.
#[cfg(test)]
pub(crate) mod hooks {
    use std::cell::RefCell;
    use std::path::Path;

    type Hook = Box<dyn Fn(&Path)>;

    thread_local! {
        static HOOKS: RefCell<Vec<(&'static str, Hook)>> = const { RefCell::new(Vec::new()) };
    }

    /// Runs `hook` at `name` on this thread until the guard is dropped.
    #[must_use]
    pub(crate) fn on(name: &'static str, hook: impl Fn(&Path) + 'static) -> Installed {
        HOOKS.with(|hooks| hooks.borrow_mut().push((name, Box::new(hook))));
        Installed(name)
    }

    pub(crate) struct Installed(&'static str);

    impl Drop for Installed {
        fn drop(&mut self) {
            HOOKS.with(|hooks| hooks.borrow_mut().retain(|(name, _)| *name != self.0));
        }
    }

    pub(super) fn run(name: &'static str, folder: &Path) {
        HOOKS.with(|hooks| {
            for (_, hook) in hooks.borrow().iter().filter(|(hooked, _)| *hooked == name) {
                hook(folder);
            }
        });
    }
}

#[cfg(not(test))]
mod hooks {
    #[inline(always)]
    pub(super) fn run(_name: &'static str, _folder: &std::path::Path) {}
}
