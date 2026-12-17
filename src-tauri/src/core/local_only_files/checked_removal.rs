//! Codex #2: deleting a folder that a check found to hold nothing new, without
//! deleting a file written into it since.
//!
//! [`look`] reads every file before the check, and [`Seen::delete`] deletes
//! each one only while it still holds what was read. On Windows the file is
//! held open meanwhile with no one else allowed to write to it, a file that
//! another program holds open for writing stops the deletion, and the file
//! goes through that handle: the one checked, whatever its name points at by
//! then. On Unix nothing keeps out a handle opened before: the file's
//! identity, size, time and bytes are compared just before it goes. A folder
//! goes only once empty, so a file that arrived since stops the deletion too.

use std::fs::{File, Metadata};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};

/// A folder as [`look`] found it.
pub(super) struct Seen {
    files: Vec<(PathBuf, Content)>,
    /// Innermost first.
    folders: Vec<PathBuf>,
}

/// What a file or a link held when it was read.
enum Content {
    File { stamp: Stamp, digest: Vec<u8> },
    Link(PathBuf),
}

/// What the file system says of a file. A write changes it.
#[derive(PartialEq)]
struct Stamp {
    len: u64,
    modified: Option<SystemTime>,
    /// Device, inode and link count.
    #[cfg(unix)]
    identity: (u64, u64, u64),
}

impl Stamp {
    fn of(metadata: &Metadata) -> Self {
        Self {
            len: metadata.len(),
            modified: metadata.modified().ok(),
            #[cfg(unix)]
            identity: {
                use std::os::unix::fs::MetadataExt;
                (metadata.dev(), metadata.ino(), metadata.nlink())
            },
        }
    }
}

/// Reads every file and link at or below `folder`. Nothing there is fine.
pub(super) fn look(folder: &Path) -> Result<Seen> {
    let mut seen = Seen { files: Vec::new(), folders: Vec::new() };
    seen.add(folder)?;
    // Each folder was added before the folders in it.
    seen.folders.reverse();
    Ok(seen)
}

impl Seen {
    fn add(&mut self, path: &Path) -> Result<()> {
        let found = match std::fs::symlink_metadata(path) {
            Ok(found) => found,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e).with_context(|| format!("failed to read {}", path.display())),
        };
        if found.is_symlink() {
            let target = std::fs::read_link(path).with_context(|| format!("failed to read {}", path.display()))?;
            self.files.push((path.to_path_buf(), Content::Link(target)));
        } else if found.is_dir() {
            self.folders.push(path.to_path_buf());
            let entries = std::fs::read_dir(path).with_context(|| format!("failed to read {}", path.display()))?;
            for entry in entries {
                self.add(&entry?.path())?;
            }
        } else if found.is_file() {
            let read = File::open(path).and_then(|mut file| {
                let stamp = Stamp::of(&file.metadata()?);
                Ok(Content::File { stamp, digest: digest_of(&mut file)? })
            });
            self.files.push((path.to_path_buf(), read.with_context(|| format!("failed to read {}", path.display()))?));
        } else {
            // A pipe, a socket or a device: opening a pipe waits for a writer
            // that may never come (Codex Reg #2). The folder is kept instead.
            bail!("{} is not a file, a folder or a link", path.display());
        }
        Ok(())
    }

    /// Deletes what [`look`] found: each file only while it holds what was
    /// read, each folder only once empty. Stops at the first that changed,
    /// cannot be read, is held open for writing or holds something new, and
    /// says which.
    pub(super) fn delete(&self) -> Result<(), String> {
        for (path, content) in &self.files {
            delete_unchanged(path, content).map_err(|why| format!("{} {why}", path.display()))?;
        }
        for folder in &self.folders {
            match std::fs::remove_dir(folder) {
                Err(e) if e.kind() != ErrorKind::NotFound => {
                    return Err(format!("{} holds what arrived since ({e})", folder.display()));
                }
                _ => {}
            }
        }
        Ok(())
    }
}

/// Deletes the file or link at `path` if it still holds `content`, and says
/// why not otherwise. One already gone is fine: if it moved within the folder,
/// the folder is not empty.
fn delete_unchanged(path: &Path, content: &Content) -> Result<(), String> {
    match content {
        Content::Link(target) => delete_unchanged_link(path, target),
        Content::File { stamp, digest } => delete_unchanged_file(path, stamp, digest),
    }
}

fn delete_unchanged_link(path: &Path, target: &Path) -> Result<(), String> {
    if std::fs::read_link(path).ok().as_deref() != Some(target) {
        return Err("changed".into());
    }
    // A Windows link to a folder is a folder to delete.
    std::fs::remove_file(path)
        .or_else(|_| std::fs::remove_dir(path))
        .map_err(|e| format!("could not be deleted ({e})"))
}

fn delete_unchanged_file(path: &Path, stamp: &Stamp, digest: &[u8]) -> Result<(), String> {
    // Never opened unless still a file: a pipe put in its place would hold
    // the open up (Codex Reg #2).
    match std::fs::symlink_metadata(path) {
        Ok(found) if found.is_file() => {}
        Ok(_) => return Err("changed".into()),
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("could not be read ({e})")),
    }
    let mut file = match open_for_deleting(path) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("could not be opened ({e})")),
    };
    // Through the handle and by the name: a name that points at another file
    // now does not match.
    let unchanged = (|| -> std::io::Result<bool> {
        Ok(Stamp::of(&file.metadata()?) == *stamp
            && Stamp::of(&std::fs::symlink_metadata(path)?) == *stamp
            && digest_of(&mut file)? == digest)
    })();
    match unchanged {
        Ok(true) => delete_open(file, path).map_err(|e| format!("could not be deleted ({e})")),
        Ok(false) => Err("changed".into()),
        Err(e) => Err(format!("could not be read ({e})")),
    }
}

/// Opens `path` to read it, and on Windows to delete it, before it is
/// deleted. On Windows no one else may write to it while it is open, and a
/// program that holds it open for writing already makes this fail: neither
/// is asked to share writing.
#[cfg(windows)]
fn open_for_deleting(path: &Path) -> std::io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{DELETE, FILE_GENERIC_READ, FILE_SHARE_DELETE, FILE_SHARE_READ};
    File::options()
        .read(true)
        .access_mode(FILE_GENERIC_READ | DELETE)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
        .open(path)
}

#[cfg(not(windows))]
fn open_for_deleting(path: &Path) -> std::io::Result<File> {
    File::open(path)
}

/// Deletes the file open as `file`. Its name goes at once where the file
/// system allows it, as `std::fs::remove_dir_all` does; elsewhere when the
/// last handle to it closes.
#[cfg(windows)]
fn delete_open(file: File, _path: &Path) -> std::io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_DISPOSITION_FLAG_DELETE, FILE_DISPOSITION_FLAG_POSIX_SEMANTICS, FILE_DISPOSITION_INFO,
        FILE_DISPOSITION_INFO_EX, FileDispositionInfo, FileDispositionInfoEx, SetFileInformationByHandle,
    };

    let set = |class, info: *const std::ffi::c_void, size: usize| {
        // SAFETY: the handle is open for DELETE and outlives the call, and
        // `info` points at the `size` bytes of the structure `class` names.
        unsafe { SetFileInformationByHandle(file.as_raw_handle(), class, info, size as u32) != 0 }
    };
    let now = FILE_DISPOSITION_INFO_EX { Flags: FILE_DISPOSITION_FLAG_DELETE | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS };
    let on_close = FILE_DISPOSITION_INFO { DeleteFile: true };
    let marked = set(FileDispositionInfoEx, (&raw const now).cast(), size_of_val(&now))
        || set(FileDispositionInfo, (&raw const on_close).cast(), size_of_val(&on_close));
    if !marked {
        return Err(std::io::Error::last_os_error());
    }
    drop(file);
    Ok(())
}

#[cfg(not(windows))]
fn delete_open(file: File, path: &Path) -> std::io::Result<()> {
    std::fs::remove_file(path)?;
    // Only now may another write to it: it is gone.
    drop(file);
    Ok(())
}

fn digest_of(file: &mut File) -> std::io::Result<Vec<u8>> {
    let mut hasher = Sha256::new();
    std::io::copy(file, &mut hasher)?;
    Ok(hasher.finalize().to_vec())
}
