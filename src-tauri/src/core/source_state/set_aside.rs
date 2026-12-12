//! What leaving a source discards, set aside until the change is saved
//! (sm-2eo.4).
//!
//! Keeping a skill as local discards its held merge, baseline and pin;
//! recording its source gone discards its held merge. Deleting them before
//! the database write would leave a skill whose write then failed without
//! the person's saved conflict choices or pin. So each is set aside, put back
//! if the change fails, and deleted only once it is saved.
//!
//! A directory (a held merge, device-local and possibly large) is renamed
//! beside itself. A small file (a fork file, which lives in the synced
//! metadata folder where a renamed copy could be backed up) is held in
//! memory instead.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Paths set aside for one change. Dropped without [`SetAside::discard`],
/// it puts everything back, so an early return undoes the set-aside.
#[derive(Default)]
pub(crate) struct SetAside {
    /// Directories renamed beside themselves: (original, aside).
    directories: Vec<(PathBuf, PathBuf)>,
    /// Files removed, with their content: (original, bytes).
    files: Vec<(PathBuf, Vec<u8>)>,
}

impl SetAside {
    /// Whether nothing was there to set aside.
    pub(crate) fn is_empty(&self) -> bool {
        self.directories.is_empty() && self.files.is_empty()
    }

    /// Set `dir` aside, if it exists.
    pub(crate) fn directory(&mut self, dir: &Path) -> io::Result<()> {
        let Some(name) = dir.file_name() else {
            return Err(io::Error::other(format!("{} has no name", dir.display())));
        };
        let aside = dir.with_file_name(format!(
            "{}.set-aside-{}",
            name.to_string_lossy(),
            uuid::Uuid::new_v4()
        ));
        match fs::rename(dir, &aside) {
            Ok(()) => {
                self.directories.push((dir.to_path_buf(), aside));
                Ok(())
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        }
    }

    /// Remove the small file `path`, keeping its content, if it exists.
    pub(crate) fn file(&mut self, path: &Path) -> io::Result<()> {
        let content = match fs::read(path) {
            Ok(content) => content,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err),
        };
        fs::remove_file(path)?;
        self.files.push((path.to_path_buf(), content));
        Ok(())
    }

    /// The change is saved: delete what was set aside. Best effort, since
    /// what is left over is out of the way and harmless.
    pub(crate) fn discard(mut self) {
        for (_, aside) in self.directories.drain(..) {
            if let Err(err) = fs::remove_dir_all(&aside) {
                log::warn!("could not remove {}: {err}", aside.display());
            }
        }
        self.files.clear();
    }

    /// Put everything back, last first.
    fn restore(&mut self) {
        while let Some((path, content)) = self.files.pop() {
            if let Err(err) = write_back(&path, &content) {
                log::error!("could not put back {}: {err}", path.display());
            }
        }
        while let Some((dir, aside)) = self.directories.pop() {
            if let Err(err) = fs::rename(&aside, &dir) {
                log::error!(
                    "could not put back {} (it is kept at {}): {err}",
                    dir.display(),
                    aside.display()
                );
            }
        }
    }
}

impl Drop for SetAside {
    fn drop(&mut self) {
        self.restore();
    }
}

/// Write `content` to `path` whole or not at all.
fn write_back(path: &Path, content: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension(format!("restore.{}", uuid::Uuid::new_v4()));
    fs::write(&tmp, content)?;
    fs::rename(&tmp, path).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dropped_set_aside_puts_everything_back() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("held");
        fs::create_dir_all(dir.join("versions")).unwrap();
        fs::write(dir.join("merge.json"), b"{}").unwrap();
        let file = tmp.path().join("fork-pin.a.json");
        fs::write(&file, b"pin").unwrap();

        let mut aside = SetAside::default();
        aside.directory(&dir).unwrap();
        aside.file(&file).unwrap();
        aside.directory(&tmp.path().join("absent")).unwrap();
        aside.file(&tmp.path().join("absent.json")).unwrap();
        assert!(!dir.exists() && !file.exists());
        drop(aside);

        assert_eq!(fs::read(dir.join("merge.json")).unwrap(), b"{}");
        assert!(dir.join("versions").is_dir());
        assert_eq!(fs::read(&file).unwrap(), b"pin");
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 2, "nothing left beside them");
    }

    #[test]
    fn a_discarded_set_aside_leaves_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("held");
        fs::create_dir_all(&dir).unwrap();
        let file = tmp.path().join("fork-pin.a.json");
        fs::write(&file, b"pin").unwrap();

        let mut aside = SetAside::default();
        assert!(aside.is_empty());
        aside.directory(&dir).unwrap();
        aside.file(&file).unwrap();
        assert!(!aside.is_empty());
        aside.discard();

        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 0);
    }
}
