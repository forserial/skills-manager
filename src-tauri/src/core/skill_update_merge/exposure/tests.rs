use super::*;
use crate::core::baseline::{ignore_files_of, manifest_of};
use std::fs;
use std::sync::MutexGuard;
use tempfile::{tempdir, TempDir};

const SECRET: &str = "TOP_SECRET_PRIVATE_SENTINEL";

/// A library whose skill `demo` keeps `private.md` out of the backup, and a
/// place for the trees an update or reinstall would write.
struct Fixture {
    _lock: MutexGuard<'static, ()>,
    tmp: TempDir,
    library: PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        central_repo::set_test_base_dir_override(None);
    }
}

impl Fixture {
    fn new() -> Self {
        let lock = central_repo::test_base_dir_lock();
        let tmp = tempdir().unwrap();
        central_repo::set_test_base_dir_override(Some(tmp.path().join("base")));
        let library = central_repo::skills_dir().join("demo");
        write(&library, "SKILL.md", "---\nname: demo\n---\n");
        write(&library, GITIGNORE, "private.md\n");
        write(&library, "private.md", SECRET);
        Self {
            _lock: lock,
            tmp,
            library,
        }
    }

    /// A tree beside the library holding `SKILL.md` and `files`.
    fn tree(&self, name: &str, files: &[(&str, &str)]) -> PathBuf {
        let dir = self.tmp.path().join(name);
        write(&dir, "SKILL.md", "---\nname: demo\n---\n");
        for (path, body) in files {
            write(&dir, path, body);
        }
        dir
    }

    fn update(&self, upstream: &Path, candidate: &Path) -> Result<()> {
        ensure_update_keeps_local_only(&self.library, upstream, Written::Tree(candidate), None)
    }
}

fn write(dir: &Path, path: &str, body: &str) {
    let path = dir.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
}

/// The refusal, checked to hold no byte of the private file.
fn refusal(result: Result<()>) -> String {
    let message = result.expect_err("expected a refusal").to_string();
    assert!(!message.contains(SECRET), "{message}");
    message
}

#[test]
fn an_update_keeping_the_rules_and_the_file_goes_ahead() {
    let fx = Fixture::new();
    let upstream = fx.tree("upstream", &[("notes.md", "v2")]);
    let merged = fx.tree(
        "merged",
        &[
            ("notes.md", "v2"),
            (GITIGNORE, "private.md\n"),
            ("private.md", SECRET),
        ],
    );

    fx.update(&upstream, &merged).unwrap();
}

#[test]
fn upstream_tracking_a_file_at_a_local_only_path_stops_the_update() {
    let fx = Fixture::new();
    let upstream = fx.tree("upstream", &[("private.md", "upstream's own notes")]);

    let message = refusal(fx.update(&upstream, &upstream));
    assert!(
        message.contains("replace files that no backup holds: private.md"),
        "{message}"
    );
}

#[test]
fn a_collision_in_another_case_stops_the_update() {
    let fx = Fixture::new();
    let upstream = fx.tree("upstream", &[("Private.md", "upstream's own notes")]);

    let message = refusal(fx.update(&upstream, &upstream));
    assert!(message.contains("private.md"), "{message}");
}

/// Codex #9: upstream tracking the file takes it over even with the same
/// bytes. It would join the baseline as upstream's, and nothing would check
/// its rules again; here the update also drops them.
#[test]
fn an_upstream_file_with_the_same_bytes_at_a_local_only_path_stops_the_update() {
    let fx = Fixture::new();
    let upstream = fx.tree("upstream", &[("private.md", SECRET)]);

    let message = refusal(fx.update(&upstream, &upstream));
    assert!(
        message.contains("replace files that no backup holds: private.md"),
        "{message}"
    );
    let ruled = fx.tree(
        "ruled",
        &[(GITIGNORE, "private.md\n"), ("private.md", SECRET)],
    );
    refusal(fx.update(&ruled, &ruled));
    refusal(ensure_update_keeps_local_only(
        &fx.library,
        &ruled,
        Written::HeldCopies(&[]),
        None,
    ));
}

#[test]
fn a_negation_that_uncovers_a_kept_file_stops_the_update() {
    let fx = Fixture::new();
    write(&fx.library, GITIGNORE, "private.md\ndist/\n");
    let upstream = fx.tree("upstream", &[(GITIGNORE, "dist/\n!*.md\n")]);
    let merged = fx.tree(
        "merged",
        &[
            (GITIGNORE, "private.md\ndist/\n!*.md\n"),
            ("private.md", SECRET),
        ],
    );

    let message = refusal(fx.update(&upstream, &merged));
    assert!(
        message.contains(
            "would no longer keep files that no backup holds out of the backup: private.md"
        ),
        "{message}"
    );
}

#[test]
fn dropping_the_rule_of_a_kept_file_stops_the_update() {
    let fx = Fixture::new();
    let upstream = fx.tree("upstream", &[]);
    let merged = fx.tree("merged", &[("private.md", SECRET)]);

    let message = refusal(fx.update(&upstream, &merged));
    assert!(message.contains("private.md"), "{message}");
}

#[test]
fn a_file_the_update_leaves_out_is_not_exposed() {
    // The removal list asks about it; the rules cannot expose what is gone.
    let fx = Fixture::new();
    let upstream = fx.tree("upstream", &[]);

    fx.update(&upstream, &upstream).unwrap();
}

#[test]
fn a_held_merge_checks_its_copies_not_the_rules() {
    let fx = Fixture::new();
    let upstream = fx.tree("upstream", &[(GITIGNORE, "build/\n")]);
    let held = |paths: &[String]| {
        ensure_update_keeps_local_only(&fx.library, &upstream, Written::HeldCopies(paths), None)
    };

    held(&[GITIGNORE.to_string()]).unwrap();
    let message = refusal(held(&["private.md".to_string()]));
    assert!(
        message.contains("keep copies of files that no backup holds: private.md"),
        "{message}"
    );
}

#[test]
fn nested_rules_and_directory_patterns_count() {
    let fx = Fixture::new();
    write(&fx.library, "notes/.gitignore", "*.txt\n");
    write(&fx.library, "notes/todo.txt", SECRET);
    write(&fx.library, GITIGNORE, "secret/\n");
    write(&fx.library, "secret/key.pem", SECRET);
    fs::remove_file(fx.library.join("private.md")).unwrap();
    let upstream = fx.tree("upstream", &[("notes/todo.txt", "upstream")]);
    let merged = fx.tree(
        "merged",
        &[("notes/todo.txt", "upstream"), ("secret/key.pem", SECRET)],
    );

    let message = refusal(fx.update(&upstream, &merged));
    assert!(
        message.contains("replace files that no backup holds: notes/todo.txt"),
        "{message}"
    );
    assert!(
        message.contains("out of the backup: secret/key.pem"),
        "{message}"
    );
}

#[test]
fn library_rules_apply_to_the_skill_folder() {
    let fx = Fixture::new();
    write(&central_repo::skills_dir(), GITIGNORE, "*.local\n");
    write(&fx.library, "settings.local", SECRET);
    let upstream = fx.tree("upstream", &[("settings.local", "upstream")]);

    let message = refusal(fx.update(&upstream, &upstream));
    assert!(message.contains("settings.local"), "{message}");
}

#[test]
fn an_ignored_file_upstream_shipped_unchanged_is_upstreams_to_change() {
    let fx = Fixture::new();
    write(&fx.library, GITIGNORE, "dist/\n");
    write(&fx.library, "dist/app.js", "v1");
    fs::remove_file(fx.library.join("private.md")).unwrap();
    let baseline = manifest_of(&fx.library).unwrap();
    let upstream = fx.tree("upstream", &[(GITIGNORE, "dist/\n"), ("dist/app.js", "v2")]);

    ensure_update_keeps_local_only(
        &fx.library,
        &upstream,
        Written::Tree(&upstream),
        Some(&baseline),
    )
    .unwrap();
    refusal(fx.update(&upstream, &upstream));
}

#[test]
fn a_replacement_without_the_added_rules_stops() {
    let fx = Fixture::new();
    let incoming = fx.tree("incoming", &[]);

    let message = refusal(ensure_replacement_keeps_local_only(
        "Reinstall",
        &fx.library,
        &incoming,
        None,
        None,
        CheckFiles::Replaced,
    ));
    assert!(message.starts_with("Reinstall stopped"), "{message}");
    assert!(message.contains(".gitignore"), "{message}");
}

#[test]
fn a_replacement_may_drop_rules_of_upstreams_own_file() {
    let fx = Fixture::new();
    let recorded = ignore_files_of(&fx.library).unwrap();
    let incoming = fx.tree("incoming", &[]);

    ensure_replacement_keeps_local_only(
        "Re-import",
        &fx.library,
        &incoming,
        Some(&recorded),
        None,
        CheckFiles::Replaced,
    )
    .unwrap();
}

#[test]
fn a_replacement_that_removes_a_local_only_file_stops_unless_listed() {
    let fx = Fixture::new();
    let incoming = fx.tree("incoming", &[(GITIGNORE, "private.md\n")]);
    let replace = |check| {
        ensure_replacement_keeps_local_only("Reinstall", &fx.library, &incoming, None, None, check)
    };

    let message = refusal(replace(CheckFiles::ReplacedOrDeleted));
    assert!(message.contains("replace or remove files that no backup holds: private.md"));
    replace(CheckFiles::Replaced).unwrap();
}

#[test]
fn a_replacement_that_overwrites_a_local_only_file_stops() {
    let fx = Fixture::new();
    let incoming = fx.tree(
        "incoming",
        &[(GITIGNORE, "private.md\n"), ("private.md", "theirs")],
    );

    let message = refusal(ensure_replacement_keeps_local_only(
        "Re-point",
        &fx.library,
        &incoming,
        None,
        None,
        CheckFiles::Replaced,
    ));
    assert!(message.contains("private.md"), "{message}");
}

/// Codex #9: a replacement that keeps the same file must keep it ignored.
#[test]
fn a_replacement_keeping_a_local_only_file_keeps_its_rules() {
    let fx = Fixture::new();
    let recorded = ignore_files_of(&fx.library).unwrap();
    let replace = |incoming: &Path| {
        ensure_replacement_keeps_local_only(
            "Re-import",
            &fx.library,
            incoming,
            Some(&recorded),
            None,
            CheckFiles::Replaced,
        )
    };

    let unruled = fx.tree("unruled", &[("private.md", SECRET)]);
    let message = refusal(replace(&unruled));
    assert!(
        message.contains(
            "would no longer keep files that no backup holds out of the backup: private.md"
        ),
        "{message}"
    );
    let ruled = fx.tree(
        "ruled",
        &[(GITIGNORE, "private.md\n"), ("private.md", SECRET)],
    );
    replace(&ruled).unwrap();
}

#[test]
fn a_replacement_changing_only_line_endings_replaces_the_file() {
    let fx = Fixture::new();
    write(&fx.library, "private.md", "line\n");
    let incoming = fx.tree(
        "incoming",
        &[(GITIGNORE, "private.md\n"), ("private.md", "line\r\n")],
    );

    let message = refusal(ensure_replacement_keeps_local_only(
        "Re-import",
        &fx.library,
        &incoming,
        None,
        None,
        CheckFiles::Replaced,
    ));
    assert!(
        message.contains("replace files that no backup holds: private.md"),
        "{message}"
    );
}

/// Codex #12: an exception the new version adds, in the same file or in
/// one further down, overrides the owner's rule before its file exists.
#[test]
fn a_replacement_whose_exceptions_override_added_rules_stops() {
    let fx = Fixture::new();
    fs::remove_file(fx.library.join("private.md")).unwrap();
    let cases = [
        vec![(GITIGNORE, "private.md\n!private.md\n")],
        vec![(GITIGNORE, "private.md\n!*.md\n")],
        vec![
            (GITIGNORE, "private.md\n"),
            ("notes/.gitignore", "!private.md\n"),
        ],
    ];

    for (n, files) in cases.iter().enumerate() {
        let incoming = fx.tree(&format!("incoming-{n}"), files);
        let message = refusal(ensure_replacement_keeps_local_only(
            "Reinstall",
            &fx.library,
            &incoming,
            None,
            None,
            CheckFiles::ReplacedOrDeleted,
        ));
        assert!(
            message.contains("lack rules of .gitignore that keep files out of the backup"),
            "{files:?}: {message}"
        );
    }
}

/// Codex #12, AGY MINOR-6: upstream's own file further down that moves its
/// exception after its pattern overrides the owner's rule as a new one would.
#[test]
fn a_replacement_reordering_an_exception_below_added_rules_stops() {
    let fx = Fixture::new();
    fs::remove_file(fx.library.join("private.md")).unwrap();
    write(&fx.library, "notes/.gitignore", "!private.md\nprivate.md\n");
    let recorded: Vec<_> = ignore_files_of(&fx.library)
        .unwrap()
        .into_iter()
        .filter(|file| file.path == "notes/.gitignore")
        .collect();
    let incoming = fx.tree(
        "incoming",
        &[
            (GITIGNORE, "private.md\n"),
            ("notes/.gitignore", "private.md\n!private.md\n"),
        ],
    );

    let message = refusal(ensure_replacement_keeps_local_only(
        "Reinstall",
        &fx.library,
        &incoming,
        Some(&recorded),
        None,
        CheckFiles::ReplacedOrDeleted,
    ));
    assert!(
        message.contains("lack rules of .gitignore that keep files out of the backup"),
        "{message}"
    );
}

// ── the rules Git reads for the library (Codex #8, AGY MINOR-5) ──

/// Make the library a Git repository, as turning backups on does.
fn library_repository() -> Repository {
    Repository::init(central_repo::skills_dir()).unwrap()
}

fn local_only(dir: &Path) -> Vec<String> {
    local_only_files(dir, None).unwrap()
}

#[test]
fn the_library_repositorys_info_exclude_counts() {
    let fx = Fixture::new();
    fs::remove_file(fx.library.join(GITIGNORE)).unwrap();
    assert!(local_only(&fx.library).is_empty());

    let repo = library_repository();
    fs::write(repo.path().join("info").join("exclude"), "private.md\n").unwrap();
    assert_eq!(local_only(&fx.library), vec!["private.md"]);

    // An update that adds a nearer exception would uncover it.
    let upstream = fx.tree("upstream", &[(GITIGNORE, "!private.md\n")]);
    let merged = fx.tree(
        "merged",
        &[(GITIGNORE, "!private.md\n"), ("private.md", SECRET)],
    );
    let message = refusal(fx.update(&upstream, &merged));
    assert!(message.contains("private.md"), "{message}");
}

fn git(dir: &Path, args: &[&str]) {
    let out = git_command()
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.email=t@t", "-c", "user.name=t"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Codex #8: Git reads `info/exclude` from the common directory, so a
/// library that is a linked worktree takes it from its main repository.
#[test]
fn a_linked_worktrees_common_info_exclude_counts() {
    let fx = Fixture::new();
    fs::remove_file(fx.library.join(GITIGNORE)).unwrap();
    let skills_dir = central_repo::skills_dir();
    let main = fx.tmp.path().join("main");
    fs::create_dir_all(&main).unwrap();
    git(&main, &["init", "-q"]);
    git(&main, &["commit", "-q", "--allow-empty", "-m", "init"]);

    // `git worktree add` wants a new folder: set the library aside meanwhile.
    let aside = fx.tmp.path().join("aside");
    fs::rename(&skills_dir, &aside).unwrap();
    let worktree = skills_dir.to_string_lossy();
    git(&main, &["worktree", "add", "-q", "--detach", &worktree]);
    fs::rename(aside.join("demo"), &fx.library).unwrap();
    assert!(local_only(&fx.library).is_empty());

    let exclude = main.join(".git").join("info").join("exclude");
    fs::create_dir_all(exclude.parent().unwrap()).unwrap();
    fs::write(exclude, "private.md\n").unwrap();
    assert_eq!(local_only(&fx.library), vec!["private.md"]);
}

#[test]
fn the_library_repositorys_excludes_file_counts_relative_or_absolute() {
    let fx = Fixture::new();
    fs::remove_file(fx.library.join(GITIGNORE)).unwrap();
    let repo = library_repository();
    let absolute = fx.tmp.path().join("excludes");
    fs::write(&absolute, "private.md\n").unwrap();
    fs::write(
        central_repo::skills_dir().join("my-excludes"),
        "private.md\n",
    )
    .unwrap();

    for setting in [
        absolute.to_string_lossy().into_owned(),
        "my-excludes".to_string(),
    ] {
        repo.config()
            .unwrap()
            .set_str("core.excludesfile", &setting)
            .unwrap();
        assert_eq!(local_only(&fx.library), vec!["private.md"], "{setting}");
    }
}

#[test]
fn the_rules_of_folders_above_a_nested_skill_count() {
    let _fx = Fixture::new();
    let nested = central_repo::skills_dir().join("group").join("demo");
    write(&nested, "SKILL.md", "---\nname: demo\n---\n");
    write(&nested, "private.md", SECRET);
    assert!(local_only(&nested).is_empty());

    write(
        &central_repo::skills_dir(),
        "group/.gitignore",
        "private.md\n",
    );
    assert_eq!(local_only(&nested), vec!["private.md"]);
}

#[test]
fn the_library_repositorys_case_setting_counts() {
    let fx = Fixture::new();
    fs::rename(fx.library.join("private.md"), fx.library.join("Private.md")).unwrap();
    let repo = library_repository();

    for (ignores_case, expected) in [(false, vec![]), (true, vec!["Private.md"])] {
        repo.config()
            .unwrap()
            .set_bool("core.ignorecase", ignores_case)
            .unwrap();
        assert_eq!(
            local_only(&fx.library),
            expected,
            "ignorecase {ignores_case}"
        );
    }
}

#[test]
fn a_long_list_names_five_paths_and_counts_the_rest() {
    let paths: Vec<String> = (1..=7).map(|n| format!("f{n}")).collect();

    assert_eq!(name_paths(&paths), "f1, f2, f3, f4, f5 and 2 more");
}
