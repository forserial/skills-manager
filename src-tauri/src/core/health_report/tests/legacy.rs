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
    // The old skills stay with the database that records them.
    assert!(home.legacy_skill().is_file());
    assert!(!home.library_skill().exists());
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

// ── the old database moves as one, and its skills stay with it (sm-2eo.7 R5) ──

/// The old library's database files, by name, beside `dir`.
fn database_file(dir: &Path, suffix: &str) -> PathBuf {
    dir.join(format!("{}{suffix}", central_repo::DB_FILE_NAME))
}

/// The old library's database with `legacy_setting` committed in its WAL,
/// not yet in the database file: what SQLite leaves while a program has it
/// open. Returns copies of the database file and of the WAL, taken while
/// the commit was only in the WAL, and leaves no database in the old
/// library.
fn database_with_a_commit_in_its_wal(home: &LegacyHome) -> (Vec<u8>, Vec<u8>) {
    let old = old_library(home);
    let db = database_file(&old, "");
    drop(SkillStore::new(&db).unwrap());
    // A second connection kept reading: the store's own closing is not the
    // last, so it neither checkpoints nor removes the WAL.
    let holder = rusqlite::Connection::open(&db).unwrap();
    holder
        .query_row("SELECT count(*) FROM sqlite_master", [], |_| Ok(()))
        .unwrap();
    let store = SkillStore::new(&db).unwrap();
    store.set_setting("legacy_setting", "kept").unwrap();
    drop(store);
    let copies = (
        fs::read(&db).unwrap(),
        fs::read(database_file(&old, "-wal")).unwrap(),
    );
    assert!(!copies.1.is_empty(), "the commit is not in a WAL");
    drop(holder);
    for suffix in ["", "-wal", "-shm"] {
        let _ = fs::remove_file(database_file(&old, suffix));
    }
    copies
}

/// The adoption's record, as a start that moved the database files up to
/// some point wrote it before stopping.
fn adoption_stopped_in_the_database_handoff(home: &LegacyHome) {
    let library = home.tmp.path().join("library");
    let old = old_library(home);
    fs::write(
        library.join(".legacy-adoption-pending"),
        serde_json::to_string(&json!({
            "legacy_root": old.display().to_string(),
            "db_handoff_started": true,
            "db_handoff_complete": false,
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(
        library.join(".legacy-repoint-from"),
        old.display().to_string(),
    )
    .unwrap();
}

#[test]
fn an_adoption_stopped_between_the_database_files_finishes_before_the_database_opens() {
    let home = legacy_home();
    let (db, wal) = database_with_a_commit_in_its_wal(&home);
    let library = home.tmp.path().join("library");
    let old = old_library(&home);
    // Stopped after the database file moved, before its WAL did.
    fs::create_dir_all(&library).unwrap();
    fs::write(database_file(&library, ""), db).unwrap();
    fs::write(database_file(&old, "-wal"), wal).unwrap();
    adoption_stopped_in_the_database_handoff(&home);

    let store = app_state::initialize_cli_store().unwrap();

    assert_eq!(
        store.get_setting("legacy_setting").unwrap().as_deref(),
        Some("kept"),
        "the database opened without the commit in its WAL"
    );
    assert!(!database_file(&old, "-wal").exists());
    assert!(home.library_skill().is_file());
    assert!(!library.join(".legacy-adoption-pending").exists());
}

/// A WAL that cannot be moved yet refuses the opening, and nothing opens
/// the database that moved before it: the next start moves the WAL and
/// opens them together.
#[cfg(windows)]
#[test]
fn a_wal_held_open_refuses_the_opening_until_it_moves_too() {
    let home = legacy_home();
    let (db, wal) = database_with_a_commit_in_its_wal(&home);
    let library = home.tmp.path().join("library");
    let old = old_library(&home);
    fs::write(database_file(&old, ""), db).unwrap();
    fs::write(database_file(&old, "-wal"), wal).unwrap();
    let refused = refuse_moving(&database_file(&old, "-wal"));

    assert!(app_state::initialize_cli_store().is_err());
    assert!(
        !database_file(&library, "-wal").exists(),
        "the database was opened without its WAL"
    );
    drop(refused);
    let store = app_state::initialize_cli_store().unwrap();

    assert_eq!(
        store.get_setting("legacy_setting").unwrap().as_deref(),
        Some("kept")
    );
    assert!(!database_file(&old, "-wal").exists());
    assert!(!database_file(&old, "").exists());
}

#[test]
fn the_old_skills_stay_with_their_database_when_the_library_has_one() {
    let home = legacy_home();
    legacy_database(&home);
    let library = home.tmp.path().join("library");
    fs::create_dir_all(&library).unwrap();
    SkillStore::new(&database_file(&library, ""))
        .unwrap()
        .set_setting("library_setting", "kept")
        .unwrap();

    let store = app_state::initialize_cli_store().unwrap();

    assert_eq!(
        store.get_setting("library_setting").unwrap().as_deref(),
        Some("kept")
    );
    assert!(
        home.legacy_skill().is_file(),
        "the old skill left the database that records it"
    );
    assert!(!home.library_skill().exists());
    let old_db = SkillStore::new(&database_file(&old_library(&home), "")).unwrap();
    let foo = PathBuf::from(stored(&old_db, "foo").central_path);
    assert!(
        foo.join("SKILL.md").is_file(),
        "the old record lost its skill"
    );
    assert!(library.join(".legacy-adoption-pending").exists());
}

#[test]
fn an_old_skill_left_behind_is_never_pointed_at_another_skill_in_its_place() {
    let home = legacy_home();
    legacy_database(&home);
    let library = home.tmp.path().join("library");
    write(
        &library,
        "skills/foo/SKILL.md",
        "---\nname: other-owner\n---\n",
    );
    fs::write(library.join(".legacy-adoption-pending"), b"").unwrap();

    let store = app_state::initialize_cli_store().unwrap();

    let foo = PathBuf::from(stored(&store, "foo").central_path);
    let skill_md = fs::read_to_string(foo.join("SKILL.md")).unwrap();
    assert!(skill_md.contains("name: foo"), "{foo:?}: {skill_md}");
    assert!(home.legacy_skill().is_file());
    assert!(library.join(".legacy-repoint-from").exists());
}

#[test]
fn an_old_library_that_is_a_link_is_left_alone() {
    let home = legacy_home();
    legacy_database(&home);
    let old = old_library(&home);
    let elsewhere = home.tmp.path().join("elsewhere");
    fs::rename(&old, &elsewhere).unwrap();
    link_folder(&elsewhere, &old);

    let store = app_state::initialize_cli_store().unwrap();

    assert!(elsewhere.join("skills/foo/SKILL.md").is_file());
    assert!(database_file(&elsewhere, "").is_file());
    assert!(!home.library_skill().exists());
    assert_eq!(store.get_setting("legacy_setting").unwrap(), None);
}

#[test]
fn a_legacy_row_that_cannot_be_read_keeps_the_repoint_until_it_can() {
    let home = legacy_home();
    legacy_database(&home);
    let unreadable = |db: &Path, description: &str| {
        rusqlite::Connection::open(db)
            .unwrap()
            .execute(
                &format!("UPDATE skills SET description = {description} WHERE id = 'foo'"),
                [],
            )
            .unwrap();
    };
    unreadable(&database_file(&old_library(&home), ""), "X'00'");
    let library = home.tmp.path().join("library");

    drop(app_state::initialize_cli_store().unwrap());
    assert!(
        library.join(".legacy-repoint-from").exists(),
        "a row that could not be read was taken as repointed"
    );
    unreadable(&database_file(&library, ""), "NULL");
    let store = app_state::initialize_cli_store().unwrap();

    let foo = PathBuf::from(stored(&store, "foo").central_path);
    assert_eq!(foo, home.tmp.path().join("library/skills/foo"));
    assert!(!library.join(".legacy-repoint-from").exists());
}

#[test]
fn a_skill_folder_named_like_the_database_is_taken_in() {
    let home = legacy_home();
    let named = format!("skills/{}/SKILL.md", central_repo::DB_FILE_NAME);
    write(
        &old_library(&home),
        &named,
        "---\nname: database-named\n---\n",
    );
    let library = home.tmp.path().join("library");
    fs::create_dir_all(library.join("skills")).unwrap();
    fs::write(library.join(".legacy-adoption-pending"), b"").unwrap();

    open_the_app();

    assert!(library.join(&named).is_file(), "the skill was passed over");
    assert!(!old_library(&home).join(&named).exists());
    assert!(!library.join(".legacy-adoption-pending").exists());
}
