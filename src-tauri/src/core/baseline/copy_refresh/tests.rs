use super::*;
use std::sync::MutexGuard;
use tempfile::{tempdir, TempDir};

/// The app's folder in a temp folder, for the test's lifetime.
struct AppFolder {
    _lock: MutexGuard<'static, ()>,
    _tmp: TempDir,
}

impl AppFolder {
    fn new() -> Self {
        let lock = central_repo::test_base_dir_lock();
        let tmp = tempdir().unwrap();
        central_repo::set_test_base_dir_override(Some(tmp.path().to_path_buf()));
        Self {
            _lock: lock,
            _tmp: tmp,
        }
    }
}

impl Drop for AppFolder {
    fn drop(&mut self) {
        central_repo::set_test_base_dir_override(None);
    }
}

fn rules(sha256: &str) -> IgnoreManifest {
    vec![BaselineFile {
        path: ".gitignore".to_string(),
        sha256: sha256.to_string(),
    }]
}

#[test]
fn replaced_rules_are_kept_until_every_copy_has_the_new_ones() {
    let _app = AppFolder::new();
    assert!(replaced_ignore_files("skill").unwrap().is_empty());

    remember_replaced_ignore_files("skill", &rules("a"), &rules("b")).unwrap();
    // A second update before the copies caught up: both are behind.
    remember_replaced_ignore_files("skill", &rules("b"), &rules("c")).unwrap();
    remember_replaced_ignore_files("skill", &rules("b"), &rules("c")).unwrap();
    assert_eq!(
        replaced_ignore_files("skill").unwrap(),
        vec![rules("a"), rules("b")]
    );
    assert!(replaced_ignore_files("other").unwrap().is_empty());

    // Back to rules an earlier update replaced: those are current again.
    remember_replaced_ignore_files("skill", &rules("c"), &rules("a")).unwrap();
    assert_eq!(
        replaced_ignore_files("skill").unwrap(),
        vec![rules("b"), rules("c")]
    );

    forget_replaced_ignore_files("skill").unwrap();
    forget_replaced_ignore_files("skill").unwrap();
    assert!(replaced_ignore_files("skill").unwrap().is_empty());
}

#[test]
fn a_skill_id_never_leaves_the_cache_folder() {
    let _app = AppFolder::new();
    for id in ["", "../escape", "a/b", "a.b"] {
        assert!(remember_replaced_ignore_files(id, &rules("a"), &rules("b")).is_err());
        assert!(replaced_ignore_files(id).is_err());
    }
}
