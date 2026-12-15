//! The old `~/.agent-skills` folder moves into the library the first time
//! that library is opened from the user's own home, whichever opens it
//! first: the app or an ordinary CLI command. A `--skills-root` checkout is
//! someone else's library and never takes it.

use super::*;

/// A home folder holding the old `~/.agent-skills` library with one skill,
/// and an app library that does not exist yet.
struct LegacyHome {
    _lock: MutexGuard<'static, ()>,
    tmp: TempDir,
}

impl Drop for LegacyHome {
    fn drop(&mut self) {
        central_repo::set_test_config_path_override(None);
        central_repo::set_test_home_dir_override(None);
        central_repo::set_test_base_dir_override(None);
    }
}

impl LegacyHome {
    fn legacy_skill(&self) -> PathBuf {
        self.tmp
            .path()
            .join("home/.agent-skills/skills/foo/SKILL.md")
    }

    fn library_skill(&self) -> PathBuf {
        self.tmp.path().join("library/skills/foo/SKILL.md")
    }
}

fn legacy_home() -> LegacyHome {
    let lock = central_repo::test_base_dir_lock();
    let tmp = tempdir().unwrap();
    central_repo::set_test_home_dir_override(Some(tmp.path().join("home")));
    central_repo::set_test_config_path_override(Some(tmp.path().join("config.json")));
    central_repo::set_test_base_dir_override(Some(tmp.path().join("library")));
    write(
        &tmp.path().join("home/.agent-skills"),
        "skills/foo/SKILL.md",
        "---\nname: foo\n---\n",
    );
    LegacyHome { _lock: lock, tmp }
}

/// The desktop's own start.
fn open_the_app() {
    central_repo::ensure_central_repo(true).unwrap();
}

#[test]
fn a_skills_root_checkout_leaves_the_legacy_folder_alone() {
    let home = legacy_home();

    let root = home.tmp.path().join("checkout");
    app_state::initialize_external_cli_store(&root).unwrap();

    assert!(home.legacy_skill().is_file());
    assert!(!root.join("foo").exists());
    assert!(!home.library_skill().exists());
}

#[test]
fn an_ordinary_cli_command_opened_first_takes_the_legacy_library() {
    let home = legacy_home();

    app_state::initialize_cli_store().unwrap();

    assert!(
        home.library_skill().is_file(),
        "the CLI opened an empty library and left the old one behind"
    );
    assert!(!home.legacy_skill().exists());

    open_the_app();
    assert!(home.library_skill().is_file());
}

#[test]
fn the_app_opened_first_takes_the_legacy_library() {
    let home = legacy_home();

    open_the_app();

    assert!(home.library_skill().is_file());
    assert!(!home.legacy_skill().exists());
}

#[test]
fn a_library_that_already_has_skills_keeps_them_and_the_legacy_folder_stays() {
    let home = legacy_home();
    write(
        &home.tmp.path().join("library"),
        "skills/foo/SKILL.md",
        "---\nname: foo\n---\nmine\n",
    );

    app_state::initialize_cli_store().unwrap();
    open_the_app();

    assert_eq!(
        fs::read_to_string(home.library_skill()).unwrap(),
        "---\nname: foo\n---\nmine\n"
    );
    assert!(home.legacy_skill().is_file());
}

/// Refuses to let `dir` be moved for as long as it lives: on Windows a
/// handle on it that shares reading and writing but not deleting, as another
/// program may hold; elsewhere a parent folder that cannot be written.
struct MoveRefused {
    #[cfg(windows)]
    _handle: fs::File,
    #[cfg(not(windows))]
    parent: PathBuf,
}

fn refuse_moving(dir: &Path) -> MoveRefused {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ_WRITE: u32 = 0x1 | 0x2;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        let handle = fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(dir)
            .unwrap();
        MoveRefused { _handle: handle }
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::PermissionsExt;
        let parent = dir.parent().unwrap().to_path_buf();
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o555)).unwrap();
        MoveRefused { parent }
    }
}

#[cfg(not(windows))]
impl Drop for MoveRefused {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&self.parent, fs::Permissions::from_mode(0o755));
    }
}

#[test]
fn a_legacy_library_whose_first_move_was_refused_is_taken_on_the_next_start() {
    let home = legacy_home();
    let refused = refuse_moving(&home.tmp.path().join("home/.agent-skills/skills"));

    app_state::initialize_cli_store().unwrap();
    assert!(home.legacy_skill().is_file());
    drop(refused);
    open_the_app();

    assert!(
        home.library_skill().is_file(),
        "the next start left the old library behind"
    );
    assert!(!home.legacy_skill().exists());
    // Taken in full: no later start looks for it again.
    assert!(!home
        .tmp
        .path()
        .join("library/.legacy-adoption-pending")
        .exists());
}

fn old_library(home: &LegacyHome) -> PathBuf {
    home.tmp.path().join("home/.agent-skills")
}

/// The old library's database: a setting, and the skill in its `skills/foo`
/// recorded at that path.
fn legacy_database(home: &LegacyHome) {
    let old = old_library(home);
    let store = SkillStore::new(&old.join(central_repo::DB_FILE_NAME)).unwrap();
    store.set_setting("legacy_setting", "kept").unwrap();
    let mut foo = git_skill("foo", "https://example.invalid/skills.git");
    foo.central_path = old.join("skills/foo").display().to_string();
    store.insert_skill(&foo).unwrap();
}

#[test]
fn a_legacy_database_held_open_is_never_replaced_by_a_blank_one() {
    let home = legacy_home();
    legacy_database(&home);
    let old_db = old_library(&home).join(central_repo::DB_FILE_NAME);
    let library_db = home
        .tmp
        .path()
        .join("library")
        .join(central_repo::DB_FILE_NAME);
    let refused = refuse_moving(&old_db);

    assert!(
        app_state::initialize_cli_store().is_err(),
        "the CLI opened the library without the old library's database"
    );
    assert!(!library_db.exists());
    drop(refused);
    let store = app_state::initialize_cli_store().unwrap();

    assert_eq!(
        store.get_setting("legacy_setting").unwrap().as_deref(),
        Some("kept")
    );
    assert!(!old_db.exists());
}

#[test]
fn the_skills_an_adopted_database_records_are_found_in_the_library() {
    let home = legacy_home();
    legacy_database(&home);

    let store = app_state::initialize_cli_store().unwrap();

    let foo = PathBuf::from(stored(&store, "foo").central_path);
    assert_eq!(foo, home.tmp.path().join("library/skills/foo"));
    assert!(foo.join("SKILL.md").is_file());
    // All of it is in and repointed: no later start rewrites anything again.
    assert!(!home
        .tmp
        .path()
        .join("library/.legacy-repoint-from")
        .exists());
}

#[test]
fn anything_already_in_the_library_keeps_both_and_the_adoption_unfinished() {
    let home = legacy_home();
    legacy_database(&home);
    let library = home.tmp.path().join("library");
    fs::create_dir_all(&library).unwrap();
    let library_db = library.join(central_repo::DB_FILE_NAME);
    SkillStore::new(&library_db)
        .unwrap()
        .set_setting("library_setting", "kept")
        .unwrap();
    write(&old_library(&home), "notes.txt", "old");
    write(&library, "notes.txt", "new");
    fs::write(library.join(".legacy-adoption-pending"), b"").unwrap();

    open_the_app();

    assert_eq!(
        fs::read_to_string(old_library(&home).join("notes.txt")).unwrap(),
        "old"
    );
    assert_eq!(
        fs::read_to_string(library.join("notes.txt")).unwrap(),
        "new"
    );
    let old_db = SkillStore::new(&old_library(&home).join(central_repo::DB_FILE_NAME)).unwrap();
    assert_eq!(
        old_db.get_setting("legacy_setting").unwrap().as_deref(),
        Some("kept")
    );
    let library_db = SkillStore::new(&library_db).unwrap();
    assert_eq!(
        library_db
            .get_setting("library_setting")
            .unwrap()
            .as_deref(),
        Some("kept")
    );
    assert!(home.library_skill().is_file(), "the rest stayed behind");
    assert!(library.join(".legacy-adoption-pending").exists());
}

/// A link at `link` to the folder `target`: a junction on Windows, where a
/// symbolic link needs a privilege.
fn link_folder(target: &Path, link: &Path) {
    #[cfg(windows)]
    junction::create(target, link).unwrap();
    #[cfg(not(windows))]
    std::os::unix::fs::symlink(target, link).unwrap();
}

#[test]
fn a_resumed_adoption_never_merges_through_a_link_in_the_library() {
    let home = legacy_home();
    let library = home.tmp.path().join("library");
    let outside = home.tmp.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::create_dir_all(&library).unwrap();
    link_folder(&outside, &library.join("skills"));
    fs::write(library.join(".legacy-adoption-pending"), b"").unwrap();

    open_the_app();

    assert!(
        !outside.join("foo").exists(),
        "the old skill moved through the link out of the library"
    );
    assert!(home.legacy_skill().is_file());
    assert!(library.join(".legacy-adoption-pending").exists());
}
