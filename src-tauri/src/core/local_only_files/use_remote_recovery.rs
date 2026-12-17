//! sm-wm7: "Use remote" sets the local skill folder aside instead of deleting it.
//!
//! The check before "Use remote" ([`super::ensure_use_remote_loses_nothing`])
//! reads the local skill folder once. An editor or an agent can still save a
//! file into it afterwards, or into the remote copy once that is in place, and
//! deleting either folder would take the file with it. So the local folder is
//! moved, never deleted, to a private folder beside the library: on the same
//! volume, and out of every Git commit. A record there says what the
//! resolution changed. No move replaces what is at its destination.
//!
//! The folder set aside is compared with the safety snapshot and the app's
//! standard ignore lines by the paths it had in the library: right after the
//! move, which stops "Use remote" when anything new is in it, and again after
//! the resolution commit, before it is deleted. A failure puts the folders and
//! the skill's record back. What cannot go back, or holds files that no
//! backup holds, stays in the private folder, and the message says where.
//! When the app stops part way, the next start finishes or undoes the
//! resolution from the record, before the reindex looks for folders.

use std::collections::{BTreeSet, HashMap};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use git2::{ObjectType, Oid, TreeWalkMode, TreeWalkResult};
use serde::{Deserialize, Serialize};

use super::hidden_edits::{self, TrackedFile};
use super::ignore_rules::IgnoreRules;
use super::{LOST_FILES, SafetySnapshot, name_paths, open_repository, with_slashes};
use crate::core::central_repo;
use crate::core::repo_lock::{self, RepoLock};

/// Beside the library: one folder in it for each "Use remote" under way.
const RECOVERY_ROOT: &str = ".sm-use-remote-recovery";
const RECORD: &str = "record.json";
/// The skill's record file as it was before "Use remote".
const PRIOR_RECORD: &str = "prior-record.json";
/// The local skill folder, below its path in the library.
const PARKED: &str = "parked";
/// The remote copy taken back out of the library, below its path there.
const PLACED: &str = "placed";

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Record {
    library: PathBuf,
    skill_id: String,
    /// The skill's record file in the library.
    record_file: PathBuf,
    /// Whether that file was there. `prior-record.json` holds it if so.
    had_record: bool,
    /// Where the local skill folder is in the library.
    local_path: Option<String>,
    /// None when the remote side deleted the skill.
    remote: Option<RemoteCopy>,
    /// HEAD before the resolution. Until the resolution commit moves it, the
    /// resolution can be undone.
    head_before: String,
    safety_tree: String,
    /// What is here is kept for the user, who was told where. The next start
    /// leaves it alone.
    kept: bool,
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
                local_path: local_path.map(str::to_string),
                remote: remote.map(|(path, content, staged)| RemoteCopy {
                    path: path.to_string(),
                    content: content.to_string(),
                    staged: staged.to_path_buf(),
                }),
                head_before: head_before.to_string(),
                safety_tree: safety_tree.to_string(),
                kept: false,
            },
        };
        if let Err(e) = recovery.save_prior_record() {
            return Err(recovery.discard(e));
        }
        Ok(recovery)
    }

    fn save_prior_record(&mut self) -> Result<()> {
        match std::fs::read(&self.record.record_file) {
            Ok(bytes) => {
                std::fs::write(self.dir.join(PRIOR_RECORD), bytes)?;
                self.record.had_record = true;
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => {
                return Err(e).with_context(|| {
                    format!("failed to read {}", self.record.record_file.display())
                });
            }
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

    /// Puts the library back as it was before "Use remote", and returns
    /// `failure` with where anything that could not go back is kept.
    pub(crate) fn roll_back(mut self, failure: anyhow::Error) -> anyhow::Error {
        hooks::run("use_remote.before_roll_back", &self.record.library);
        let kept = self.undo();
        if kept.is_empty() {
            self.remove();
            return failure;
        }
        self.keep();
        failure.context(format!("\"Use remote\" was undone, but {}", kept.join("; ")))
    }

    /// After the resolution commit: deletes the local copy, unless a file
    /// that no backup holds was written into it meanwhile.
    pub(crate) fn finish(mut self) -> Result<()> {
        hooks::run("use_remote.before_finish", &self.dir);
        let written = self.unbacked_in_parked();
        if matches!(&written, Ok(files) if files.is_empty()) {
            self.remove();
            return Ok(());
        }
        self.keep();
        let kept_at = self.parked_folder().unwrap_or_else(|| self.dir.clone());
        match written {
            Ok(files) => bail!(
                "\"Use remote\" finished, but {LOST_FILES} were written into the local copy while \
                 it ran: {} — kept at {}",
                name_paths(&files),
                kept_at.display()
            ),
            Err(e) => Err(e.context(format!(
                "\"Use remote\" finished, but could not check the local copy; it is kept at {}",
                kept_at.display()
            ))),
        }
    }

    /// Takes the remote copy out of the library, puts the skill's record and
    /// the local folder back, and says what is kept instead.
    fn undo(&self) -> Vec<String> {
        let mut kept = Vec::new();
        if let Some(remote) = self.record.remote.clone() {
            remove_dir_all_if_there(&remote.staged);
            if self.remote_copy_is_ours(&remote.path) {
                if let Some(what) = self.take_out_remote_copy(&remote) {
                    kept.push(what);
                }
            }
        }
        if let Err(e) = self.put_back_record_file() {
            kept.push(format!(
                "the skill's record could not go back ({e:#}); its copy is kept at {}",
                self.dir.join(PRIOR_RECORD).display()
            ));
        }
        if let Err(e) = self.put_back_local_folder() {
            let parked = self.parked_folder().unwrap_or_else(|| self.dir.clone());
            kept.push(format!(
                "the local skill folder could not go back ({e:#}); it is kept at {}",
                parked.display()
            ));
        }
        kept
    }

    /// Whether what is at the remote copy's path was put there by this
    /// resolution. Where it overlaps the local folder, it was only once the
    /// local folder was moved out; before that, it is the local folder.
    fn remote_copy_is_ours(&self, remote: &str) -> bool {
        let overlaps = self.record.local_path.as_deref().is_some_and(|local| {
            local == remote
                || remote.starts_with(&format!("{local}/"))
                || local.starts_with(&format!("{remote}/"))
        });
        !overlaps || self.parked_folder().is_some()
    }

    /// Moves the remote copy out of the library, and deletes it when it holds
    /// only the pinned remote version. Otherwise says where it is kept.
    fn take_out_remote_copy(&self, remote: &RemoteCopy) -> Option<String> {
        let in_library = self.record.library.join(&remote.path);
        if std::fs::symlink_metadata(&in_library).is_err() {
            return None;
        }
        let placed = self.dir.join(PLACED).join(&remote.path);
        let moved = create_parent(&placed).and_then(|()| Ok(move_no_replace(&in_library, &placed)?));
        if let Err(e) = moved {
            return Some(format!("the remote copy is still at {} ({e:#})", in_library.display()));
        }
        match self.unbacked_in_placed(remote) {
            Ok(written) if written.is_empty() => {
                remove_dir_all_if_there(&self.dir.join(PLACED));
                None
            }
            Ok(written) => Some(format!(
                "{LOST_FILES} were written into the remote copy ({}); it is kept at {}",
                name_paths(&written),
                placed.display()
            )),
            Err(e) => Some(format!(
                "the remote copy could not be checked ({e:#}); it is kept at {}",
                placed.display()
            )),
        }
    }

    fn put_back_record_file(&self) -> Result<()> {
        let record_file = &self.record.record_file;
        if !self.record.had_record {
            return match std::fs::remove_file(record_file) {
                Err(e) if e.kind() != ErrorKind::NotFound => Err(e.into()),
                _ => Ok(()),
            };
        }
        let bytes = std::fs::read(self.dir.join(PRIOR_RECORD))?;
        // Through a temporary name, as the resolution writes it: `.tmp.` names
        // are swept and never committed (sm-69q.20).
        let temporary = record_file.with_extension(format!("json.tmp.{}", uuid::Uuid::now_v7()));
        std::fs::write(&temporary, bytes)?;
        if let Err(e) = std::fs::rename(&temporary, record_file) {
            let _ = std::fs::remove_file(&temporary);
            return Err(e.into());
        }
        Ok(())
    }

    fn put_back_local_folder(&self) -> Result<()> {
        let (Some(local), Some(parked)) = (&self.record.local_path, self.parked_folder()) else {
            return Ok(());
        };
        let folder = self.record.library.join(local);
        // A remote copy placed inside the local folder's path left that folder
        // behind, empty since the copy went out.
        if is_empty_folder(&folder) {
            let _ = std::fs::remove_dir(&folder);
        }
        create_parent(&folder)?;
        Ok(move_no_replace(&parked, &folder)?)
    }

    /// The local skill folder, when it is set aside here.
    fn parked_folder(&self) -> Option<PathBuf> {
        let parked = self.dir.join(PARKED).join(self.record.local_path.as_ref()?);
        std::fs::symlink_metadata(&parked).is_ok().then_some(parked)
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
    fn unbacked_in_placed(&self, remote: &RemoteCopy) -> Result<BTreeSet<String>> {
        let skills_dir = &self.record.library;
        let repo = open_repository(skills_dir)?;
        let content = repo.find_tree(Oid::from_str(&remote.content)?)?;
        let mut held = HashMap::new();
        content.walk(TreeWalkMode::PreOrder, |folder, entry| {
            if let (Some(ObjectType::Blob), Some(name)) = (entry.kind(), entry.name()) {
                held.insert(format!("{}/{folder}{name}", remote.path), entry.id());
            }
            TreeWalkResult::Ok
        })?;
        unaccounted(skills_dir, &self.dir.join(PLACED), &remote.path, &held, str::to_string)
    }

    fn save(&self) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(&self.record)?;
        let temporary = self.dir.join(format!("{RECORD}.tmp"));
        std::fs::write(&temporary, bytes)?;
        std::fs::rename(&temporary, self.dir.join(RECORD))
            .with_context(|| format!("failed to write {}", self.dir.join(RECORD).display()))
    }

    fn keep(&mut self) {
        self.record.kept = true;
        if let Err(e) = self.save() {
            log::warn!("\"Use remote\": could not mark {} as kept: {e:#}", self.dir.display());
        }
    }

    /// Deletes the private folder. The record goes last, so that what a
    /// failure leaves still has one.
    fn remove(&self) {
        remove_dir_all_if_there(&self.dir.join(PARKED));
        remove_dir_all_if_there(&self.dir.join(PLACED));
        remove_dir_all_if_there(&self.dir);
        if let Some(root) = self.dir.parent() {
            // Only when empty: another resolution may have kept its folder.
            let _ = std::fs::remove_dir(root);
        }
    }

    fn discard(&self, failure: anyhow::Error) -> anyhow::Error {
        self.remove();
        failure
    }
}

/// Finishes or undoes each "Use remote" that the app stopped in, before the
/// reindex looks for folders (sm-wm7).
pub(crate) fn recover_at_startup() {
    let skills_dir = central_repo::skills_dir();
    // Every CLI command starts here: look first, so that a library with
    // nothing to recover is not locked for it.
    let Ok(root) = recovery_root(&skills_dir) else { return };
    if folders_in(&root).is_empty() {
        return;
    }
    let _lock = match RepoLock::acquire_blocking("recover an interrupted \"Use remote\"", repo_lock::FOREGROUND_WAIT) {
        Ok(lock) => lock,
        Err(e) => {
            note(format!("startup: left an interrupted \"Use remote\" for the next start: {e:#}"));
            return;
        }
    };
    recover_unlocked(&skills_dir);
}

/// The work of [`recover_at_startup`]; the caller holds the repo lock.
pub(crate) fn recover_unlocked(skills_dir: &Path) {
    let Ok(root) = recovery_root(skills_dir) else { return };
    for dir in folders_in(&root) {
        if let Some(message) = recover(skills_dir, dir) {
            note(message);
        }
    }
    let _ = std::fs::remove_dir(&root);
}

fn recover(skills_dir: &Path, dir: PathBuf) -> Option<String> {
    let record = std::fs::read(dir.join(RECORD))
        .map_err(anyhow::Error::from)
        .and_then(|bytes| Ok(serde_json::from_slice::<Record>(&bytes)?));
    let record = match record {
        Ok(record) => record,
        // A folder without a record never had anything moved into it.
        Err(_) if !dir.join(PARKED).exists() && !dir.join(PLACED).exists() => {
            remove_dir_all_if_there(&dir);
            return None;
        }
        Err(e) => {
            return Some(format!(
                "startup: an interrupted \"Use remote\" left files that no backup holds, kept at \
                 {} (its record is unreadable: {e:#})",
                dir.display()
            ));
        }
    };
    if record.kept || record.library != skills_dir {
        return None;
    }

    let head = open_repository(skills_dir)
        .and_then(|repo| Ok(repo.head()?.peel_to_commit()?.id().to_string()));
    let mut recovery = UseRemoteRecovery { dir, record };
    match head {
        Ok(head) if head == recovery.record.head_before => {
            let kept = recovery.undo();
            if kept.is_empty() {
                recovery.remove();
                return None;
            }
            recovery.keep();
            Some(format!(
                "startup: an interrupted \"Use remote\" of {} was undone, but {}",
                recovery.record.skill_id,
                kept.join("; ")
            ))
        }
        Ok(_) => recovery.finish().err().map(|e| format!("startup: {e:#}")),
        Err(e) => Some(format!(
            "startup: could not tell whether an interrupted \"Use remote\" finished ({e:#}); its \
             files are kept at {}",
            recovery.dir.display()
        )),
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

fn folders_in(root: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| entry.path())
        .collect()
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

/// The library paths of the files and links at or below `path` under `root`.
fn collect_files(root: &Path, path: &Path, files: &mut Vec<String>) -> Result<()> {
    let found = match std::fs::symlink_metadata(root.join(path)) {
        Ok(found) => found,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("failed to read {}", path.display())),
    };
    if !found.is_dir() {
        files.push(with_slashes(path));
        return Ok(());
    }
    let entries = std::fs::read_dir(root.join(path))
        .with_context(|| format!("failed to read {}", path.display()))?;
    for entry in entries {
        collect_files(root, &path.join(entry?.file_name()), files)?;
    }
    Ok(())
}

fn create_parent(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    Ok(())
}

fn is_empty_folder(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|found| found.is_dir())
        && std::fs::read_dir(path).is_ok_and(|mut entries| entries.next().is_none())
}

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
fn move_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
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
    {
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
