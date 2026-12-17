use super::*;
use std::fs;
use std::sync::MutexGuard;
use tempfile::{tempdir, TempDir};

/// The app's folder in a temp folder, for the test's lifetime.
struct AppFolder {
    _lock: MutexGuard<'static, ()>,
    tmp: TempDir,
}

impl AppFolder {
    fn new() -> Self {
        let lock = central_repo::test_base_dir_lock();
        let tmp = tempdir().unwrap();
        central_repo::set_test_base_dir_override(Some(tmp.path().to_path_buf()));
        Self { _lock: lock, tmp }
    }

    fn staging(&self) -> PathBuf {
        self.tmp.path().join(STAGING_DIR)
    }
}

impl Drop for AppFolder {
    fn drop(&mut self) {
        central_repo::set_test_base_dir_override(None);
    }
}

#[test]
fn a_merge_folder_is_new_and_empty_in_the_apps_folder() {
    let app = AppFolder::new();

    let first = new_folder().unwrap();
    let second = new_folder().unwrap();

    assert_ne!(first, second);
    for folder in [&first, &second] {
        assert_eq!(folder.parent(), Some(app.staging().as_path()));
        assert_eq!(fs::read_dir(folder).unwrap().count(), 0);
    }
}

#[test]
fn a_folder_an_interrupted_merge_left_behind_is_removed_after_a_day() {
    let app = AppFolder::new();
    let now = seconds_since_epoch(SystemTime::now());
    let day = LEFT_BEHIND_AFTER.as_secs();
    let left_behind = app.staging().join(format!("{}-left", now - day - 60));
    let running = app.staging().join(format!("{}-running", now - 60));
    let unknown = app.staging().join("not-a-merge");
    for dir in [&left_behind, &running, &unknown] {
        fs::create_dir_all(dir.join("merged")).unwrap();
        fs::write(dir.join("merged").join("private.md"), "private").unwrap();
    }

    new_folder().unwrap();

    assert!(!left_behind.exists());
    assert!(running.exists(), "a merge may still be using it");
    assert!(unknown.exists(), "not named by a merge");
}

#[cfg(unix)]
#[test]
fn merge_folders_are_for_this_user_only() {
    use std::os::unix::fs::PermissionsExt;
    let app = AppFolder::new();
    fs::create_dir_all(app.staging()).unwrap();
    fs::set_permissions(app.staging(), fs::Permissions::from_mode(0o755)).unwrap();

    let folder = new_folder().unwrap();

    for dir in [folder.as_path(), app.staging().as_path()] {
        let mode = fs::metadata(dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "{}", dir.display());
    }
}
