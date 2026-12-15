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

/// The adoption's record, as this version keeps it, of a handoff of the old
/// database stopped part way: each of the database's files and its key, in
/// the library or still in the old library, was to move, and what it holds
/// now is what it held when the handoff began. Those in the library moved.
fn handoff_under_way(home: &LegacyHome) -> Value {
    let library = home.tmp.path().join("library");
    let old = old_library(home);
    let database_files =
        ["", "-wal", "-shm"].map(|suffix| format!("{}{suffix}", central_repo::DB_FILE_NAME));
    let key = [central_repo::SECRET_KEY_FILE_NAME];
    let handoff_files = database_files.iter().map(String::as_str).chain(key);
    let (mut expected, mut moved, mut digests) = (Vec::new(), Vec::new(), serde_json::Map::new());
    for name in handoff_files {
        let Some(dir) = [&library, &old].into_iter().find(|dir| dir.join(name).exists()) else {
            continue;
        };
        expected.push(name.to_string());
        if *dir == library {
            moved.push(name.to_string());
        }
        let digest = central_repo::entry_digest(&dir.join(name)).unwrap();
        digests.insert(name.to_string(), json!(digest));
    }
    json!({
        "receipt_version": 3,
        "legacy_root": old.display().to_string(),
        "db_handoff_started": true,
        "expected_db_files": expected,
        "moved_db_files": moved,
        "expected_db_digests": digests,
    })
}

/// The record of what moved in from the old library, as this version keeps
/// it before anything but the database moved.
fn repoint_from(old: &Path) -> String {
    json!({ "receipt_version": 4, "legacy_root": old.display().to_string() }).to_string()
}

/// The adoption's records, as a start that moved the database files up to
/// some point kept them before stopping.
fn adoption_stopped_in_the_database_handoff(home: &LegacyHome) {
    let library = home.tmp.path().join("library");
    let record = handoff_under_way(home);
    fs::write(library.join(".legacy-adoption-pending"), record.to_string()).unwrap();
    fs::write(library.join(".legacy-repoint-from"), repoint_from(&old_library(home))).unwrap();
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

// ── nothing opens a database still moving in, nor rewrites what has not (sm-2eo.7 R6) ──

/// The library's database file holds what `database_with_a_commit_in_its_wal`
/// copied, and its WAL is still in the old library: an adoption stopped
/// between the two.
fn database_split_from_its_wal(home: &LegacyHome) -> PathBuf {
    let (db, wal) = database_with_a_commit_in_its_wal(home);
    let library = home.tmp.path().join("library");
    fs::create_dir_all(&library).unwrap();
    fs::write(database_file(&library, ""), db).unwrap();
    fs::write(database_file(&old_library(home), "-wal"), wal).unwrap();
    library
}

/// The adoption record an earlier version left: empty, written before its
/// first move.
fn adoption_begun_by_an_older_version(library: &Path) {
    fs::write(library.join(".legacy-adoption-pending"), b"").unwrap();
}

/// An empty record says nothing of what each file held before it moved: the
/// database here cannot be told from another's, and opens only once the
/// owner has put it back beside its WAL, from where it moves in whole
/// (sm-2eo.7 R14).
#[test]
fn a_record_an_older_version_left_empty_refuses_a_database_already_here() {
    let home = legacy_home();
    let library = database_split_from_its_wal(&home);
    adoption_begun_by_an_older_version(&library);

    assert!(
        app_state::initialize_cli_store().is_err(),
        "a database an empty record cannot account for was opened"
    );
    assert!(!database_file(&library, "-wal").exists());
    assert_eq!(fs::read(library.join(".legacy-adoption-pending")).unwrap(), b"");
    let old = old_library(&home);
    fs::rename(database_file(&library, ""), database_file(&old, "")).unwrap();
    let store = app_state::initialize_cli_store().unwrap();

    assert_eq!(
        store.get_setting("legacy_setting").unwrap().as_deref(),
        Some("kept"),
        "the database opened without the commit in its WAL"
    );
    assert!(!database_file(&old, "-wal").exists());
}

/// The old library away, the opening is refused, and nothing opens the
/// database that moved: it opens once the old library is back.
fn assert_refused_while_the_old_library_is_away(home: &LegacyHome, library: &Path) {
    let old = old_library(home);
    let away = home.tmp.path().join("away");
    fs::rename(&old, &away).unwrap();

    assert!(
        app_state::initialize_cli_store().is_err(),
        "the library opened while its database's WAL was away"
    );
    assert!(
        !database_file(library, "-wal").exists(),
        "the database was opened without its WAL"
    );
    fs::rename(&away, &old).unwrap();
    let store = app_state::initialize_cli_store().unwrap();
    assert_eq!(
        store.get_setting("legacy_setting").unwrap().as_deref(),
        Some("kept")
    );
}

#[test]
fn a_record_left_empty_refuses_the_opening_while_the_old_library_is_away() {
    let home = legacy_home();
    let library = database_split_from_its_wal(&home);
    adoption_begun_by_an_older_version(&library);
    fs::rename(old_library(&home), home.tmp.path().join("away")).unwrap();

    assert!(
        app_state::initialize_cli_store().is_err(),
        "the library opened while its database's WAL was away"
    );
    assert!(!database_file(&library, "-wal").exists());
    assert!(library.join(".legacy-adoption-pending").exists());
}

#[test]
fn a_handoff_under_way_refuses_the_opening_while_the_old_library_is_away() {
    let home = legacy_home();
    let library = database_split_from_its_wal(&home);
    adoption_stopped_in_the_database_handoff(&home);

    assert_refused_while_the_old_library_is_away(&home, &library);
}

#[test]
fn an_adoption_record_that_cannot_be_read_refuses_the_opening() {
    let home = legacy_home();
    legacy_database(&home);
    let library = home.tmp.path().join("library");
    fs::create_dir_all(library.join("skills")).unwrap();
    fs::write(
        library.join(".legacy-adoption-pending"),
        br#"{"db_handoff_started": tr"#,
    )
    .unwrap();

    assert!(
        app_state::initialize_cli_store().is_err(),
        "a record that cannot be read was taken for an adoption not begun"
    );
    assert!(!database_file(&library, "").exists());
}

/// The old database's key held where it is, the opening is refused, and no
/// key is made in its place: once it moves, the settings it encrypted read.
#[cfg(windows)]
#[test]
fn a_legacy_database_keeps_the_key_its_settings_were_written_with() {
    let home = legacy_home();
    legacy_database(&home);
    let old = old_library(&home);
    SkillStore::new(&database_file(&old, ""))
        .unwrap()
        .set_setting("proxy_url", "http://proxy.invalid:3128")
        .unwrap();
    let refused = refuse_moving(&old.join(".secret.key"));

    assert!(
        app_state::initialize_cli_store().is_err(),
        "the library opened without its database's key"
    );
    assert!(
        !home.tmp.path().join("library/.secret.key").exists(),
        "a key was made in place of the database's own"
    );
    drop(refused);
    let store = app_state::initialize_cli_store().unwrap();

    assert_eq!(
        store.get_setting("proxy_url").unwrap().as_deref(),
        Some("http://proxy.invalid:3128")
    );
    assert!(!old.join(".secret.key").exists());
}

/// The old library's sync snapshot, as its own app wrote it.
fn legacy_sync_snapshot(home: &LegacyHome) {
    let old = old_library(home);
    central_repo::set_test_base_dir_override(Some(old.clone()));
    let store = SkillStore::new(&database_file(&old, "")).unwrap();
    crate::core::sync_metadata::write_all_from_db(&store).unwrap();
    drop(store);
    central_repo::set_test_base_dir_override(Some(home.tmp.path().join("library")));
}

#[test]
fn the_startup_reindex_never_gives_an_old_skill_another_skills_folder() {
    let home = legacy_home();
    legacy_database(&home);
    legacy_sync_snapshot(&home);
    let library = home.tmp.path().join("library");
    write(
        &library,
        "skills/foo/SKILL.md",
        "---\nname: other-owner\n---\n",
    );
    adoption_begun_by_an_older_version(&library);

    let store = app_state::initialize_cli_store().unwrap();

    let foo = PathBuf::from(stored(&store, "foo").central_path);
    let skill_md = fs::read_to_string(foo.join("SKILL.md")).unwrap();
    assert!(skill_md.contains("name: foo"), "{foo:?}: {skill_md}");
    assert!(home.legacy_skill().is_file());
}

#[cfg(windows)]
#[test]
fn the_startup_reindex_keeps_a_row_whose_folder_could_not_move_yet() {
    let home = legacy_home();
    legacy_database(&home);
    legacy_sync_snapshot(&home);
    let library = home.tmp.path().join("library");
    fs::create_dir_all(library.join("skills")).unwrap();
    adoption_begun_by_an_older_version(&library);
    let old_foo = old_library(&home).join("skills/foo");
    let refused = refuse_moving(&old_foo);

    let store = app_state::initialize_cli_store().unwrap();

    let foo = store
        .get_skill_by_id("foo")
        .unwrap()
        .expect("the row of a skill still to move in was deleted");
    assert_eq!(PathBuf::from(foo.central_path), old_foo);
    drop(store);
    drop(refused);
    let store = app_state::initialize_cli_store().unwrap();
    assert_eq!(
        PathBuf::from(stored(&store, "foo").central_path),
        library.join("skills/foo")
    );
}

#[test]
fn clearing_a_collision_never_gives_the_old_skill_the_other_folder() {
    let home = legacy_home();
    legacy_database(&home);
    let library = home.tmp.path().join("library");
    write(
        &library,
        "skills/foo/SKILL.md",
        "---\nname: other-owner\n---\n",
    );
    adoption_begun_by_an_older_version(&library);
    drop(app_state::initialize_cli_store().unwrap());
    // The owner keeps both copies, renaming the old one.
    let old_skills = old_library(&home).join("skills");
    fs::rename(old_skills.join("foo"), old_skills.join("foo-retained")).unwrap();

    let store = app_state::initialize_cli_store().unwrap();

    assert!(library.join("skills/foo-retained/SKILL.md").is_file());
    let foo = PathBuf::from(stored(&store, "foo").central_path);
    assert_ne!(
        foo,
        library.join("skills/foo"),
        "the old skill's row took the other skill's folder"
    );
    assert_eq!(foo, old_skills.join("foo"));
    assert!(library.join(".legacy-repoint-from").exists());
}

#[test]
fn health_tells_the_owner_of_an_old_skill_still_to_move_in() {
    let home = legacy_home();
    legacy_database(&home);
    let library = home.tmp.path().join("library");
    write(
        &library,
        "skills/foo/SKILL.md",
        "---\nname: other-owner\n---\n",
    );
    adoption_begun_by_an_older_version(&library);
    drop(app_state::initialize_cli_store().unwrap());
    let old_skills = old_library(&home).join("skills");
    fs::rename(old_skills.join("foo"), old_skills.join("foo-retained")).unwrap();
    let store = app_state::initialize_cli_store().unwrap();
    assert!(!library.join(".legacy-adoption-pending").exists());

    let (report, json, exit_code) = health(&store, false);

    let legacy = report
        .legacy_adoption
        .expect("an old skill still to move in was not reported");
    assert_eq!(PathBuf::from(&legacy.legacy_root), old_library(&home));
    assert_eq!(legacy.skills_left, vec!["foo".to_string()]);
    assert!(report.needs_owner);
    assert_eq!(exit_code, 3);
    assert_eq!(json["legacy_adoption"]["skills_left"][0], "foo");
    let plain = health_cli::render_plain(&health_report::build(&store).unwrap());
    assert!(plain.contains("old library"), "{plain}");
}

#[test]
fn health_says_nothing_of_an_old_library_all_taken_in() {
    let home = legacy_home();
    legacy_database(&home);

    let store = app_state::initialize_cli_store().unwrap();

    let (report, json, _) = health(&store, false);
    assert!(report.legacy_adoption.is_none());
    assert!(json["legacy_adoption"].is_null());
}

// ── the whole database family is accounted for before any of it moves (sm-2eo.7 R7) ──

/// The old library's database, with `owner_only` set and nothing in a WAL,
/// and in the library a WAL another database committed `legacy_setting` to.
#[test]
fn a_wal_already_in_the_library_never_joins_the_old_database() {
    let home = legacy_home();
    let (_, other_wal) = database_with_a_commit_in_its_wal(&home);
    let old = old_library(&home);
    SkillStore::new(&database_file(&old, ""))
        .unwrap()
        .set_setting("owner_only", "my own setting")
        .unwrap();
    let library = home.tmp.path().join("library");
    fs::create_dir_all(&library).unwrap();
    fs::write(database_file(&library, "-wal"), other_wal).unwrap();

    assert!(
        app_state::initialize_cli_store().is_err(),
        "the library opened its database with another database's WAL"
    );
    assert!(!database_file(&library, "").exists());
    assert!(database_file(&old, "").is_file());
}

#[test]
fn a_record_left_empty_stays_uncertain_after_a_refused_start() {
    let home = legacy_home();
    let library = database_split_from_its_wal(&home);
    adoption_begun_by_an_older_version(&library);
    let library_key = library.join(central_repo::SECRET_KEY_FILE_NAME);
    fs::write(&library_key, [7u8; 32]).unwrap();

    assert!(
        app_state::initialize_cli_store().is_err(),
        "the old library's key moved over the library's"
    );
    fs::remove_file(&library_key).unwrap();

    assert!(
        app_state::initialize_cli_store().is_err(),
        "a database an empty record cannot account for was opened"
    );
    assert_eq!(fs::read(library.join(".legacy-adoption-pending")).unwrap(), b"");
    let old = old_library(&home);
    fs::rename(database_file(&library, ""), database_file(&old, "")).unwrap();
    let store = app_state::initialize_cli_store().unwrap();
    assert_eq!(
        store.get_setting("legacy_setting").unwrap().as_deref(),
        Some("kept")
    );
}

/// An adoption stopped as the database moved, before this version: its
/// record says the move began, and not which files it was to move.
#[test]
fn an_empty_folder_where_the_old_library_was_is_not_taken_for_it() {
    let home = legacy_home();
    let library = database_split_from_its_wal(&home);
    adoption_stopped_in_the_database_handoff(&home);
    let old = old_library(&home);
    let away = home.tmp.path().join("away");
    fs::rename(&old, &away).unwrap();
    fs::create_dir_all(&old).unwrap();

    assert!(
        app_state::initialize_cli_store().is_err(),
        "the library opened while its database's WAL was away"
    );
    assert!(!database_file(&library, "-wal").exists());
    assert!(library.join(".legacy-adoption-pending").exists());
    fs::remove_dir(&old).unwrap();
    fs::rename(&away, &old).unwrap();
    let store = app_state::initialize_cli_store().unwrap();
    assert_eq!(
        store.get_setting("legacy_setting").unwrap().as_deref(),
        Some("kept")
    );
}

/// The adoption's record, as this version keeps it, of a handoff stopped
/// after the database file moved and before its WAL did, with `extra` laid
/// over it.
fn handoff_stopped_after_the_database_file(home: &LegacyHome, extra: Value) {
    let library = home.tmp.path().join("library");
    let mut record = handoff_under_way(home);
    record.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    fs::write(
        library.join(".legacy-adoption-pending"),
        serde_json::to_string(&record).unwrap(),
    )
    .unwrap();
}

#[test]
fn a_handoff_waits_for_each_file_it_was_to_move() {
    let home = legacy_home();
    let library = database_split_from_its_wal(&home);
    handoff_stopped_after_the_database_file(&home, json!({}));
    let old_wal = database_file(&old_library(&home), "-wal");
    let away = home.tmp.path().join("away.wal");
    fs::rename(&old_wal, &away).unwrap();

    assert!(
        app_state::initialize_cli_store().is_err(),
        "the library opened while its database's WAL was away"
    );
    assert!(!database_file(&library, "-wal").exists());
    fs::rename(&away, &old_wal).unwrap();
    let store = app_state::initialize_cli_store().unwrap();
    assert_eq!(
        store.get_setting("legacy_setting").unwrap().as_deref(),
        Some("kept")
    );
    assert!(!library.join(".legacy-adoption-pending").exists());
}

/// This version's record of the WAL on its way, with what it held, and the
/// WAL here and no longer in the old library.
#[test]
fn a_handoff_stopped_as_a_file_moved_takes_it_as_moved() {
    let home = legacy_home();
    let library = database_split_from_its_wal(&home);
    let wal = format!("{}-wal", central_repo::DB_FILE_NAME);
    let old_wal = database_file(&old_library(&home), "-wal");
    let digest = central_repo::entry_digest(&old_wal).unwrap();
    let in_flight = json!({ "name": wal, "digest": digest });
    handoff_stopped_after_the_database_file(&home, json!({ "in_flight_db_file": in_flight }));
    fs::rename(&old_wal, database_file(&library, "-wal")).unwrap();

    let store = app_state::initialize_cli_store().unwrap();

    assert_eq!(
        store.get_setting("legacy_setting").unwrap().as_deref(),
        Some("kept")
    );
}

/// A record of the WAL on its way by name alone, as an earlier version kept
/// it: this version cannot read it, takes nothing here for the WAL, and
/// leaves the record as it is (sm-2eo.7 R9, R14).
#[test]
fn an_earlier_versions_record_of_a_file_moving_never_takes_what_is_here_for_it() {
    let home = legacy_home();
    let library = database_split_from_its_wal(&home);
    let wal = format!("{}-wal", central_repo::DB_FILE_NAME);
    handoff_stopped_after_the_database_file(&home, json!({ "in_flight_db_file": wal }));
    let pending = library.join(".legacy-adoption-pending");
    let kept = fs::read(&pending).unwrap();
    fs::rename(
        database_file(&old_library(&home), "-wal"),
        database_file(&library, "-wal"),
    )
    .unwrap();

    assert!(app_state::initialize_cli_store().is_err());
    assert_eq!(fs::read(&pending).unwrap(), kept);
}

/// An older version moved the database files, then stopped before moving
/// the key, which it moved with the skills.
#[test]
fn a_key_left_behind_by_an_older_version_moves_in_before_the_database_opens() {
    let home = legacy_home();
    legacy_database(&home);
    let old = old_library(&home);
    SkillStore::new(&database_file(&old, ""))
        .unwrap()
        .set_setting("proxy_url", "http://proxy.invalid:3128")
        .unwrap();
    let library = home.tmp.path().join("library");
    fs::create_dir_all(&library).unwrap();
    fs::rename(database_file(&old, ""), database_file(&library, "")).unwrap();

    let store = app_state::initialize_cli_store().unwrap();

    assert_eq!(
        store.get_setting("proxy_url").unwrap().as_deref(),
        Some("http://proxy.invalid:3128")
    );
    assert!(!old.join(central_repo::SECRET_KEY_FILE_NAME).exists());
}

// ── only what was there when it moved counts as moved in (sm-2eo.7 R7) ──

#[test]
fn a_folder_that_moved_whole_never_vouches_for_a_skill_made_in_it_later() {
    let home = legacy_home();
    legacy_database(&home);
    let old_skills = old_library(&home).join("skills");
    // The old skill's copy kept under another name.
    fs::rename(old_skills.join("foo"), old_skills.join("foo-retained")).unwrap();
    let library = home.tmp.path().join("library");
    drop(app_state::initialize_cli_store().unwrap());
    assert!(library.join("skills/foo-retained/SKILL.md").is_file());
    write(
        &library,
        "skills/foo/SKILL.md",
        "---\nname: other-owner\n---\n",
    );

    let store = app_state::initialize_cli_store().unwrap();

    assert_eq!(
        PathBuf::from(stored(&store, "foo").central_path),
        old_skills.join("foo"),
        "the old skill's row took a folder made after its library moved"
    );
    assert!(library.join(".legacy-repoint-from").exists());
}

/// Moves the old library's database and key into the library, as a start
/// that handed them off did.
fn database_moved_in(home: &LegacyHome) -> PathBuf {
    let library = home.tmp.path().join("library");
    let old = old_library(home);
    fs::create_dir_all(&library).unwrap();
    for name in [central_repo::DB_FILE_NAME, central_repo::SECRET_KEY_FILE_NAME] {
        fs::rename(old.join(name), library.join(name)).unwrap();
    }
    library
}

/// Records an earlier version kept of a folder on its way in, with no
/// version of their own and nothing of what the folder held: this version
/// cannot tell from them what moved, and the library is not opened with
/// them (sm-2eo.7 R14).
#[test]
fn an_earlier_versions_record_of_a_folder_moving_refuses_the_opening() {
    let home = legacy_home();
    legacy_database(&home);
    let library = database_moved_in(&home);
    let old = old_library(&home);
    let handed_off = [central_repo::DB_FILE_NAME, central_repo::SECRET_KEY_FILE_NAME];
    let pending = library.join(".legacy-adoption-pending");
    fs::write(
        &pending,
        serde_json::to_string(&json!({
            "legacy_root": old.display().to_string(),
            "db_handoff_started": true,
            "db_handoff_complete": true,
            "key_handoff_complete": true,
            "expected_db_files": handed_off,
            "moved_db_files": handed_off,
            "in_flight_move": { "rel": "skills", "paths": ["skills/", "skills/foo"] },
        }))
        .unwrap(),
    )
    .unwrap();
    let kept = fs::read(&pending).unwrap();
    fs::write(
        library.join(".legacy-repoint-from"),
        serde_json::to_string(&json!({ "legacy_root": old.display().to_string() })).unwrap(),
    )
    .unwrap();
    // Stopped after the move, before the record of it was kept.
    fs::rename(old.join("skills"), library.join("skills")).unwrap();

    assert!(app_state::initialize_cli_store().is_err());

    assert_eq!(fs::read(&pending).unwrap(), kept);
    assert!(library.join(".legacy-repoint-from").exists());
}

/// All of the old library moved in by an earlier version, which kept the
/// old library's path alone, as plain text, before the paths naming it were
/// rewritten: this version cannot read that record, and rebinds nothing on
/// it (sm-2eo.7 R14).
#[test]
fn an_earlier_versions_bare_record_of_a_finished_move_rebinds_nothing() {
    let home = legacy_home();
    legacy_database(&home);
    let library = database_moved_in(&home);
    let old = old_library(&home);
    fs::rename(old.join("skills"), library.join("skills")).unwrap();
    let repoint = library.join(".legacy-repoint-from");
    fs::write(&repoint, old.display().to_string()).unwrap();

    let store = app_state::initialize_cli_store().unwrap();

    assert_eq!(
        PathBuf::from(stored(&store, "foo").central_path),
        old.join("skills/foo")
    );
    assert_eq!(fs::read_to_string(&repoint).unwrap(), old.display().to_string());
}

/// The bare record of an earlier version's finished move, and since then a
/// skill made where an old skill's folder would be: neither old skill is
/// rebound, the newcomer's folder least of all.
#[test]
fn a_move_an_earlier_version_finished_never_vouches_for_a_skill_made_since() {
    let home = legacy_home();
    legacy_database(&home);
    let old = old_library(&home);
    let mut bar = git_skill("bar", "https://example.invalid/bar.git");
    bar.central_path = old.join("skills/bar").display().to_string();
    SkillStore::new(&database_file(&old, ""))
        .unwrap()
        .insert_skill(&bar)
        .unwrap();
    let library = database_moved_in(&home);
    fs::rename(old.join("skills"), library.join("skills")).unwrap();
    fs::write(library.join(".legacy-repoint-from"), old.display().to_string()).unwrap();
    drop(app_state::initialize_cli_store().unwrap());
    write(
        &library,
        "skills/bar/SKILL.md",
        "---\nname: other-owner\n---\n",
    );

    let store = app_state::initialize_cli_store().unwrap();

    assert_eq!(
        PathBuf::from(stored(&store, "foo").central_path),
        old.join("skills/foo")
    );
    assert_eq!(
        PathBuf::from(stored(&store, "bar").central_path),
        old.join("skills/bar"),
        "the old skill's row took a folder made after its library moved"
    );
    assert!(library.join(".legacy-repoint-from").exists());
}

// ── a reindex put off keeps what it has not read (sm-2eo.7 R7) ──

/// A sync record for a skill this library has not read yet, written as the
/// app writes one: by another device's database.
fn incoming_sync_record(home: &LegacyHome) -> PathBuf {
    let library = home.tmp.path().join("library");
    write(&library, "skills/other/SKILL.md", "---\nname: other\n---\n");
    let elsewhere = home.tmp.path().join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    let device = SkillStore::new(&elsewhere.join(central_repo::DB_FILE_NAME)).unwrap();
    let mut other = git_skill("other", "https://example.invalid/other.git");
    other.central_path = library.join("skills/other").display().to_string();
    device.insert_skill(&other).unwrap();
    crate::core::sync_metadata::write_all_from_db(&device).unwrap();
    library.join("skills/.skills-manager/skills/other.json")
}

#[test]
fn a_reindex_put_off_keeps_the_sync_records_it_has_not_read() {
    let home = legacy_home();
    legacy_database(&home);
    SkillStore::new(&database_file(&old_library(&home), ""))
        .unwrap()
        .update_skill_enabled("foo", false)
        .unwrap();
    let library = home.tmp.path().join("library");
    write(
        &library,
        "skills/foo/SKILL.md",
        "---\nname: other-owner\n---\n",
    );
    // Another device writes its record without this library's adoption record.
    let record = incoming_sync_record(&home);
    adoption_begun_by_an_older_version(&library);

    let store = app_state::initialize_cli_store().unwrap();
    assert!(record.is_file(), "the start deleted a sync record it had not read");
    crate::core::sync_metadata::write_all_from_db(&store).unwrap();
    assert!(record.is_file(), "a metadata write deleted a sync record not read yet");
    drop(store);
    // The owner keeps the other skill under another name.
    fs::rename(library.join("skills/foo"), library.join("skills/foo-other")).unwrap();
    let store = app_state::initialize_cli_store().unwrap();

    assert!(
        store.get_skill_by_id("other").unwrap().is_some(),
        "the sync record was not read once the old library was in"
    );
    assert_eq!(
        PathBuf::from(stored(&store, "foo").central_path),
        library.join("skills/foo"),
    );
}

/// A row whose folder is spelled with another case than the library's, as
/// Windows allows, is the library's own: the sync reads its record.
#[cfg(windows)]
#[test]
fn a_skill_spelled_with_another_case_still_takes_part_in_the_sync() {
    let lib = library();
    let skills = central_repo::skills_dir();
    write(&skills, "case/SKILL.md", "---\nname: case\n---\n");
    let mut case = git_skill("case", TEAM_URL);
    lib.store.insert_skill(&case).unwrap();
    crate::core::sync_metadata::write_all_from_db(&lib.store).unwrap();
    let record_path = crate::core::sync_metadata::metadata_dir().join("skills/case.json");
    let mut record: Value = serde_json::from_slice(&fs::read(&record_path).unwrap()).unwrap();
    record["tags"] = json!(["synced"]);
    fs::write(&record_path, serde_json::to_vec(&record).unwrap()).unwrap();
    case.central_path = skills.parent().unwrap().join("Skills/case").display().to_string();
    lib.store.upsert_skill(&case).unwrap();

    crate::core::sync_metadata::reindex_from_metadata(&lib.store).unwrap();

    assert_eq!(
        lib.store.get_tags_map().unwrap().get("case"),
        Some(&vec!["synced".to_string()])
    );
}

// ── a resumed handoff checks the whole family again, and moves the database first (sm-2eo.7 R8) ──

/// A WAL another database committed `legacy_setting` to, placed in the
/// library after a first start began the handoff and could not move the
/// old database yet, never joins the old database.
#[cfg(windows)]
#[test]
fn a_wal_that_arrives_between_two_starts_never_joins_the_old_database() {
    let home = legacy_home();
    let (_, other_wal) = database_with_a_commit_in_its_wal(&home);
    let old = old_library(&home);
    SkillStore::new(&database_file(&old, ""))
        .unwrap()
        .set_setting("owner_only", "my own setting")
        .unwrap();
    let library = home.tmp.path().join("library");
    let refused = refuse_moving(&database_file(&old, ""));
    assert!(app_state::initialize_cli_store().is_err());
    fs::write(database_file(&library, "-wal"), other_wal).unwrap();
    drop(refused);

    assert!(
        app_state::initialize_cli_store().is_err(),
        "the library opened its database with a WAL that arrived after the handoff began"
    );
    assert!(!database_file(&library, "").exists());
    assert!(database_file(&old, "").is_file());
}

/// The old database held where it is: none of its files moves before it,
/// so its key stays beside it and its settings still read there.
#[cfg(windows)]
#[test]
fn a_database_that_cannot_move_keeps_its_key_beside_it() {
    let home = legacy_home();
    legacy_database(&home);
    let old = old_library(&home);
    SkillStore::new(&database_file(&old, ""))
        .unwrap()
        .set_setting("proxy_url", "http://proxy.invalid:3128")
        .unwrap();
    let refused = refuse_moving(&database_file(&old, ""));

    assert!(app_state::initialize_cli_store().is_err());
    drop(refused);

    assert!(
        old.join(central_repo::SECRET_KEY_FILE_NAME).is_file(),
        "the key moved before the database it belongs to"
    );
    let original = SkillStore::new(&database_file(&old, "")).unwrap();
    assert_eq!(
        original.get_setting("proxy_url").unwrap().as_deref(),
        Some("http://proxy.invalid:3128")
    );
}

/// The record an earlier version wrote of an empty one it found: nothing
/// said begun, though the database file had already moved. This version
/// cannot read it, and opens nothing (sm-2eo.7 R14).
#[test]
fn an_older_record_saying_nothing_began_never_opens_the_database_without_its_wal() {
    let home = legacy_home();
    let library = database_split_from_its_wal(&home);
    let pending = library.join(".legacy-adoption-pending");
    fs::write(
        &pending,
        serde_json::to_string(&json!({
            "legacy_root": old_library(&home).display().to_string(),
            "db_handoff_started": false,
            "db_handoff_complete": false,
            "key_handoff_complete": false,
            "adopted_paths": [],
        }))
        .unwrap(),
    )
    .unwrap();
    let kept = fs::read(&pending).unwrap();

    assert!(
        app_state::initialize_cli_store().is_err(),
        "the database opened on a record this version cannot read"
    );
    assert!(database_file(&old_library(&home), "-wal").is_file());
    assert!(!database_file(&library, "-wal").exists());
    assert_eq!(fs::read(&pending).unwrap(), kept);
}

/// A record from before the files to move were kept, and in the old
/// library's place a folder holding none of its database: not the old
/// library, however much else it holds.
#[test]
fn a_folder_without_the_database_is_not_taken_for_the_old_library() {
    let home = legacy_home();
    let library = database_split_from_its_wal(&home);
    adoption_stopped_in_the_database_handoff(&home);
    let old = old_library(&home);
    let away = home.tmp.path().join("away");
    fs::rename(&old, &away).unwrap();
    write(&old, "note.txt", "not the old library");

    assert!(
        app_state::initialize_cli_store().is_err(),
        "a folder holding none of the old database was taken for the old library"
    );
    assert!(!database_file(&library, "-wal").exists());
    assert!(library.join(".legacy-adoption-pending").exists());
    fs::remove_dir_all(&old).unwrap();
    fs::rename(&away, &old).unwrap();
    let store = app_state::initialize_cli_store().unwrap();
    assert_eq!(
        store.get_setting("legacy_setting").unwrap().as_deref(),
        Some("kept")
    );
}

// ── only what proves it moved counts as moved in (sm-2eo.7 R8) ──

/// The adoption's record as this version keeps it, with the database and
/// key in and `in_flight_move` kept before that entry's move, and a repoint
/// record of nothing moved yet.
fn adoption_moving(home: &LegacyHome, in_flight_move: Value) {
    let library = home.tmp.path().join("library");
    let old = old_library(home).display().to_string();
    let handed_off = [central_repo::DB_FILE_NAME, central_repo::SECRET_KEY_FILE_NAME];
    let pending = json!({
        "receipt_version": 3,
        "legacy_root": old,
        "db_handoff_started": true,
        "db_handoff_complete": true,
        "key_handoff_complete": true,
        "expected_db_files": handed_off,
        "moved_db_files": handed_off,
        "in_flight_move": in_flight_move,
    });
    fs::write(library.join(".legacy-adoption-pending"), pending.to_string()).unwrap();
    fs::write(library.join(".legacy-repoint-from"), repoint_from(&old_library(home))).unwrap();
}

/// Stopped before the move began, with the old library away and another
/// skill where the moving one would go: the move waits for the old library.
#[test]
fn a_move_stopped_before_it_began_waits_for_the_old_library_to_return() {
    let home = legacy_home();
    legacy_database(&home);
    let library = database_moved_in(&home);
    let old = old_library(&home);
    let paths = json!(["skills/foo/", "skills/foo/SKILL.md"]);
    adoption_moving(&home, json!({ "rel": "skills/foo", "paths": paths, "digest": "x" }));
    write(&library, "skills/foo/SKILL.md", "---\nname: other-owner\n---\n");
    let away = home.tmp.path().join("away");
    fs::rename(&old, &away).unwrap();

    let store = app_state::initialize_cli_store().unwrap();

    assert_eq!(
        PathBuf::from(stored(&store, "foo").central_path),
        old.join("skills/foo"),
        "a move that never began was taken as done while the old library was away"
    );
}

/// The entry that was moving is no longer in the old library, and in its
/// place here is another: what moved is what was there, and it is not.
#[test]
fn another_folder_where_a_moving_one_would_go_is_not_taken_for_it() {
    let home = legacy_home();
    legacy_database(&home);
    let library = database_moved_in(&home);
    let old = old_library(&home);
    let paths = json!(["skills/foo/", "skills/foo/SKILL.md"]);
    let digest = central_repo::entry_digest(&old.join("skills/foo")).unwrap();
    adoption_moving(&home, json!({ "rel": "skills/foo", "paths": paths, "digest": digest }));
    fs::remove_dir_all(old.join("skills/foo")).unwrap();
    write(&library, "skills/foo/SKILL.md", "---\nname: other-owner\n---\n");

    let store = app_state::initialize_cli_store().unwrap();

    assert_eq!(
        PathBuf::from(stored(&store, "foo").central_path),
        old.join("skills/foo"),
        "another skill's folder was taken for the one that was moving"
    );
}

#[test]
fn a_move_whose_folder_arrived_before_its_record_did_is_taken_as_moved() {
    let home = legacy_home();
    legacy_database(&home);
    let library = database_moved_in(&home);
    let old = old_library(&home);
    let paths = json!(["skills/", "skills/foo/", "skills/foo/SKILL.md"]);
    let digest = central_repo::entry_digest(&old.join("skills")).unwrap();
    adoption_moving(&home, json!({ "rel": "skills", "paths": paths, "digest": digest }));
    fs::rename(old.join("skills"), library.join("skills")).unwrap();

    let store = app_state::initialize_cli_store().unwrap();

    assert_eq!(
        PathBuf::from(stored(&store, "foo").central_path),
        library.join("skills/foo")
    );
    assert!(!library.join(".legacy-repoint-from").exists());
}

/// The skill kept under another name deep in the old library, and after the
/// move another made where it was: a folder listed when it moved vouches for
/// what it held then, at any depth.
#[test]
fn a_folder_deep_in_one_that_moved_never_vouches_for_a_skill_made_in_it_later() {
    let home = legacy_home();
    let old = old_library(&home);
    write(&old, "skills/team/group/foo/SKILL.md", "---\nname: foo\n---\n");
    let mut foo = git_skill("foo", "https://example.invalid/skills.git");
    foo.central_path = old.join("skills/team/group/foo").display().to_string();
    SkillStore::new(&database_file(&old, "")).unwrap().insert_skill(&foo).unwrap();
    let group = old.join("skills/team/group");
    fs::rename(group.join("foo"), group.join("retained")).unwrap();
    let library = home.tmp.path().join("library");
    drop(app_state::initialize_cli_store().unwrap());
    assert!(library.join("skills/team/group/retained/SKILL.md").is_file());
    write(&library, "skills/team/group/foo/SKILL.md", "---\nname: other-owner\n---\n");

    let store = app_state::initialize_cli_store().unwrap();

    assert_eq!(
        PathBuf::from(stored(&store, "foo").central_path),
        group.join("foo"),
        "the old skill's row took a folder made after its library moved"
    );
    assert!(library.join(".legacy-repoint-from").exists());
}

/// The old library's skills moved in by an earlier version, `foo` kept under
/// another name, and another `foo` made here: `name` is the newcomer's.
fn moved_by_an_earlier_version_beside_another(home: &LegacyHome, name: &str) -> PathBuf {
    legacy_database(home);
    let library = database_moved_in(home);
    let old_skills = old_library(home).join("skills");
    fs::rename(old_skills.join("foo"), old_skills.join("foo-retained")).unwrap();
    fs::rename(&old_skills, library.join("skills")).unwrap();
    let newcomer = format!("---\nname: {name}\n---\nanother skill\n");
    write(&library, "skills/foo/SKILL.md", &newcomer);
    library
}

#[test]
fn an_earlier_versions_record_of_a_parent_never_vouches_for_a_child_made_later() {
    let home = legacy_home();
    let library = moved_by_an_earlier_version_beside_another(&home, "other-owner");
    let old = old_library(&home);
    let record = json!({ "legacy_root": old.display().to_string(), "adopted_paths": ["skills"] });
    fs::write(library.join(".legacy-repoint-from"), record.to_string()).unwrap();

    let store = app_state::initialize_cli_store().unwrap();

    assert_eq!(
        PathBuf::from(stored(&store, "foo").central_path),
        old.join("skills/foo"),
        "an earlier version's record of a folder vouched for a skill made in it later"
    );
    assert!(library.join(".legacy-repoint-from").exists());
}

#[test]
fn an_earlier_versions_bare_record_takes_no_folder_another_skill_may_own() {
    let home = legacy_home();
    let library = moved_by_an_earlier_version_beside_another(&home, "foo");
    let old = old_library(&home);
    fs::write(library.join(".legacy-repoint-from"), old.display().to_string()).unwrap();

    let store = app_state::initialize_cli_store().unwrap();

    assert_eq!(
        PathBuf::from(stored(&store, "foo").central_path),
        old.join("skills/foo"),
        "the old skill's row took a folder another skill of its name may own"
    );
    assert!(library.join(".legacy-repoint-from").exists());
}

/// A record of the old library alone, nothing of what moved in kept, and two
/// folders here that say they are `foo`: the old row's content hash tells
/// which is its own.
#[test]
fn a_record_of_the_old_library_alone_takes_the_folder_its_content_proves() {
    let home = legacy_home();
    legacy_database(&home);
    let old = old_library(&home);
    let old_db = SkillStore::new(&database_file(&old, "")).unwrap();
    let mut foo = stored(&old_db, "foo");
    let hash = crate::core::content_hash::hash_directory(&old.join("skills/foo")).unwrap();
    foo.content_hash = Some(hash);
    old_db.upsert_skill(&foo).unwrap();
    drop(old_db);
    let library = database_moved_in(&home);
    fs::rename(old.join("skills"), library.join("skills")).unwrap();
    write(&library, "skills/foo-copy/SKILL.md", "---\nname: foo\n---\nanother copy\n");
    fs::write(library.join(".legacy-repoint-from"), repoint_from(&old)).unwrap();

    let store = app_state::initialize_cli_store().unwrap();

    assert_eq!(
        PathBuf::from(stored(&store, "foo").central_path),
        library.join("skills/foo")
    );
    assert!(!library.join(".legacy-repoint-from").exists());
}

/// An earlier version moved the database and the skills, kept the old
/// library's path alone, and stopped before the last entry moved: this
/// version cannot read its records, and moves nothing more on them
/// (sm-2eo.7 R14).
#[test]
fn an_earlier_versions_unfinished_move_refuses_the_opening() {
    let home = legacy_home();
    legacy_database(&home);
    let library = database_moved_in(&home);
    let old = old_library(&home);
    fs::rename(old.join("skills"), library.join("skills")).unwrap();
    write(&old, "notes.txt", "the last entry");
    let pending = json!({
        "legacy_root": old.display().to_string(),
        "db_handoff_started": true,
        "db_handoff_complete": true,
        "key_handoff_complete": true,
    });
    fs::write(library.join(".legacy-adoption-pending"), pending.to_string()).unwrap();
    fs::write(library.join(".legacy-repoint-from"), old.display().to_string()).unwrap();

    assert!(app_state::initialize_cli_store().is_err());

    assert!(old.join("notes.txt").is_file());
    assert!(!library.join("notes.txt").exists());
    let kept = fs::read_to_string(library.join(".legacy-adoption-pending")).unwrap();
    assert_eq!(serde_json::from_str::<Value>(&kept).unwrap(), pending);
}

// ── a skill taken in is in once it has its sync record (sm-2eo.7 R8) ──

/// A library whose sync metadata holds `schema.json` alone, and an old skill
/// already in it, `bar`, recorded by the old database.
#[test]
fn a_record_written_for_a_skill_taken_in_never_completes_a_partial_snapshot() {
    let home = legacy_home();
    legacy_database(&home);
    let old = old_library(&home);
    let library = home.tmp.path().join("library");
    write(&library, "skills/bar/SKILL.md", "---\nname: bar\n---\n");
    let mut bar = git_skill("bar", "https://example.invalid/bar.git");
    bar.central_path = library.join("skills/bar").display().to_string();
    SkillStore::new(&database_file(&old, "")).unwrap().insert_skill(&bar).unwrap();
    let schema = json!({ "schema_version": 1, "app_min_version": "2.0.0", "created_by": "x" });
    write(&library, "skills/.skills-manager/schema.json", &schema.to_string());
    adoption_begun_by_an_older_version(&library);

    let _ = app_state::initialize_cli_store();

    let store = SkillStore::new(&library.join(central_repo::DB_FILE_NAME)).unwrap();
    assert!(
        store.get_skill_by_id("bar").unwrap().is_some(),
        "a snapshot completed by one record deleted a skill it does not list"
    );
    assert!(!library.join("skills/.skills-manager/skills").exists());
}

#[test]
fn a_sync_record_that_could_not_be_written_is_written_at_the_next_start() {
    let home = legacy_home();
    legacy_database(&home);
    let library = home.tmp.path().join("library");
    incoming_sync_record(&home);
    adoption_begun_by_an_older_version(&library);
    // The repository lock cannot be taken, so no sync record can be written.
    let lock = library.join(".skills-manager.lock");
    fs::remove_file(&lock).unwrap();
    fs::create_dir(&lock).unwrap();
    let _ = app_state::initialize_cli_store();
    fs::remove_dir(&lock).unwrap();

    let store = app_state::initialize_cli_store().unwrap();

    assert!(
        store.get_skill_by_id("foo").unwrap().is_some(),
        "a skill whose sync record could not be written was deleted at the next start"
    );
    assert!(library.join("skills/.skills-manager/skills/foo.json").is_file());
}

/// Another device's sync record names the folder `foo` for another skill,
/// whose folder there the owner kept under another name: which is whose is
/// the owner's to settle.
#[test]
fn a_skill_whose_folder_another_sync_record_claims_waits_for_the_owner() {
    let home = legacy_home();
    legacy_database(&home);
    let library = home.tmp.path().join("library");
    let claim = incoming_sync_record(&home);
    adoption_begun_by_an_older_version(&library);
    let mut record: Value = serde_json::from_slice(&fs::read(&claim).unwrap()).unwrap();
    record["path"] = json!("foo");
    record["path_key"] = json!("foo");
    fs::write(&claim, serde_json::to_vec(&record).unwrap()).unwrap();

    let store = app_state::initialize_cli_store().unwrap();

    assert!(
        !library.join("skills/.skills-manager/skills/foo.json").exists(),
        "a second sync record claims the folder"
    );
    let (report, _, exit_code) = health(&store, false);
    let legacy = report
        .legacy_adoption
        .expect("a skill still to have its sync record was not reported");
    assert_eq!(legacy.skills_left, vec!["foo".to_string()]);
    assert_eq!(exit_code, 3);
}

/// The tags of the sync record at `record`.
fn tags_in(record: &Path) -> Value {
    serde_json::from_slice::<Value>(&fs::read(record).unwrap()).unwrap()["tags"].clone()
}

/// Two old skills, `foo` disabled, and `bar` whose folder another skill's
/// is in the way of; and another device's sync record of `foo` with a tag
/// this database has not read.
#[test]
fn a_reindex_put_off_keeps_the_unread_edits_of_a_skill_it_knows() {
    let home = legacy_home();
    legacy_database(&home);
    let old = old_library(&home);
    write(&old, "skills/bar/SKILL.md", "---\nname: bar\n---\n");
    let old_db = SkillStore::new(&database_file(&old, "")).unwrap();
    let mut bar = git_skill("bar", "https://example.invalid/bar.git");
    bar.central_path = old.join("skills/bar").display().to_string();
    old_db.insert_skill(&bar).unwrap();
    old_db.update_skill_enabled("foo", false).unwrap();
    drop(old_db);
    let library = home.tmp.path().join("library");
    write(&library, "skills/bar/SKILL.md", "---\nname: other-owner\n---\n");
    // Another device writes its record without this library's adoption record.
    let elsewhere = home.tmp.path().join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    let device = SkillStore::new(&elsewhere.join(central_repo::DB_FILE_NAME)).unwrap();
    let mut foo = git_skill("foo", "https://example.invalid/skills.git");
    foo.central_path = library.join("skills/foo").display().to_string();
    device.insert_skill(&foo).unwrap();
    device.set_tags_for_skill("foo", &["incoming-edit".to_string()]).unwrap();
    crate::core::sync_metadata::write_all_from_db(&device).unwrap();
    drop(device);
    let record = library.join("skills/.skills-manager/skills/foo.json");
    adoption_begun_by_an_older_version(&library);

    let store = app_state::initialize_cli_store().unwrap();
    assert_eq!(tags_in(&record), json!(["incoming-edit"]), "the start rewrote an unread edit");
    crate::core::sync_metadata::write_all_from_db(&store).unwrap();
    assert_eq!(tags_in(&record), json!(["incoming-edit"]), "a write replaced an unread edit");
    drop(store);
    fs::rename(library.join("skills/bar"), home.tmp.path().join("bar-kept")).unwrap();
    let store = app_state::initialize_cli_store().unwrap();

    assert_eq!(
        store.get_tags_map().unwrap().get("foo"),
        Some(&vec!["incoming-edit".to_string()]),
        "the edit was not read once the old library was in"
    );
}

/// The same row, spelled with another case than the library's, as Windows
/// allows: both writers of sync records write its record.
#[cfg(windows)]
#[test]
fn a_skill_spelled_with_another_case_has_its_sync_record_written() {
    let lib = library();
    let skills = central_repo::skills_dir();
    write(&skills, "case/SKILL.md", "---\nname: case\n---\n");
    let mut case = git_skill("case", TEAM_URL);
    case.central_path = skills.parent().unwrap().join("Skills/case").display().to_string();
    lib.store.insert_skill(&case).unwrap();
    let record = crate::core::sync_metadata::metadata_dir().join("skills/case.json");

    let written = crate::core::sync_metadata::write_all_from_db(&lib.store);
    let all_wrote = record.is_file();
    let _ = fs::remove_file(&record);
    let ids = ["case".to_string()];
    let missing = crate::core::sync_metadata::write_missing_skill_records(&lib.store, &ids);
    let missing_wrote = record.is_file();
    let reindexed = crate::core::sync_metadata::reindex_from_metadata(&lib.store);

    assert!(written.is_ok() && all_wrote, "{written:?}");
    assert!(missing.is_ok() && missing_wrote, "{missing:?}");
    assert!(reindexed.is_ok(), "{reindexed:?}");
    assert_eq!(tags_in(&record), json!([]));
    let record: Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
    assert_eq!(record["path"], json!("case"));
}

// ── the database moves in only as its own files (sm-2eo.7 R9) ──

/// An earlier version's record left empty, the database still in the old
/// library, and a WAL of another database already here: no file of the old
/// database had moved, so the WAL is not one of them.
#[test]
fn an_older_record_never_takes_a_wal_here_for_the_old_databases_before_it_moves() {
    let home = legacy_home();
    let (_, unrelated_wal) = database_with_a_commit_in_its_wal(&home);
    let old = old_library(&home);
    let owner = SkillStore::new(&database_file(&old, "")).unwrap();
    owner.set_setting("owner_only", "yes").unwrap();
    drop(owner);
    let library = home.tmp.path().join("library");
    fs::create_dir_all(&library).unwrap();
    fs::write(database_file(&library, "-wal"), unrelated_wal).unwrap();
    adoption_begun_by_an_older_version(&library);

    if let Ok(opened) = app_state::initialize_cli_store() {
        panic!(
            "accepted the foreign WAL: owner={:?}, foreign={:?}",
            opened.get_setting("owner_only").unwrap(),
            opened.get_setting("legacy_setting").unwrap()
        );
    }
}

/// A record from before the files to move were kept, and in the old
/// library's place a folder holding only another library's key: the key
/// alone does not tell it is the old library.
#[test]
fn a_folder_holding_only_another_key_is_not_taken_for_the_old_library() {
    let home = legacy_home();
    let library = database_split_from_its_wal(&home);
    adoption_stopped_in_the_database_handoff(&home);
    let old = old_library(&home);
    let away = home.tmp.path().join("away");
    fs::rename(&old, &away).unwrap();
    let elsewhere = home.tmp.path().join("other-store");
    fs::create_dir_all(&elsewhere).unwrap();
    drop(SkillStore::new(&database_file(&elsewhere, "")).unwrap());
    fs::create_dir_all(&old).unwrap();
    fs::copy(elsewhere.join(".secret.key"), old.join(".secret.key")).unwrap();

    if let Ok(opened) = app_state::initialize_cli_store() {
        panic!(
            "opened without the original WAL: committed={:?}, old_wal={}, pending={}",
            opened.get_setting("legacy_setting").unwrap(),
            database_file(&away, "-wal").exists(),
            library.join(".legacy-adoption-pending").exists()
        );
    }
}

/// This version's record of the WAL on its way, the WAL that was moving
/// kept elsewhere by the owner, and another database's WAL here under its
/// name: only the bytes that were moving are the old database's.
#[test]
fn a_file_of_the_database_moving_in_is_in_only_if_it_holds_what_it_held() {
    let home = legacy_home();
    let library = database_split_from_its_wal(&home);
    let old = old_library(&home);
    let foreign = home.tmp.path().join("second-database");
    fs::create_dir_all(&foreign).unwrap();
    let foreign_db = database_file(&foreign, "");
    drop(SkillStore::new(&foreign_db).unwrap());
    let reader = rusqlite::Connection::open(&foreign_db).unwrap();
    reader.query_row("SELECT count(*) FROM sqlite_master", [], |_| Ok(())).unwrap();
    let second = SkillStore::new(&foreign_db).unwrap();
    second.set_setting("other_database_only", "from-other-wal").unwrap();
    let wal = fs::read(database_file(&foreign, "-wal")).unwrap();
    assert!(!wal.is_empty());
    drop(second);
    drop(reader);
    let wal_name = format!("{}-wal", central_repo::DB_FILE_NAME);
    let digest = central_repo::entry_digest(&database_file(&old, "-wal")).unwrap();
    let in_flight = json!({ "name": wal_name, "digest": digest });
    handoff_stopped_after_the_database_file(&home, json!({ "in_flight_db_file": in_flight }));
    let retained = home.tmp.path().join("owner-retained.wal");
    fs::rename(database_file(&old, "-wal"), retained).unwrap();
    fs::write(database_file(&library, "-wal"), wal).unwrap();

    if let Ok(store) = app_state::initialize_cli_store() {
        panic!(
            "accepted different WAL for the in-flight filename: owner={:?}, foreign={:?}",
            store.get_setting("legacy_setting").unwrap(),
            store.get_setting("other_database_only").unwrap()
        );
    }
}

// ── a skill taken in keeps its row until its record is its own (sm-2eo.7 R9) ──

/// The synced records of another device missing at the first start, as a
/// sync half done leaves them, and back by the next: the skill taken in
/// meanwhile keeps its row.
#[test]
fn a_skill_taken_in_while_the_snapshot_is_partial_keeps_its_row_once_it_is_whole() {
    let home = legacy_home();
    legacy_database(&home);
    let library = home.tmp.path().join("library");
    let incoming = incoming_sync_record(&home);
    let records = incoming.parent().unwrap();
    let saved = home.tmp.path().join("incoming-records");
    fs::rename(records, &saved).unwrap();
    adoption_begun_by_an_older_version(&library);

    let first = app_state::initialize_cli_store();
    assert!(first.is_err());
    assert!(home.library_skill().is_file());
    assert!(!records.exists());
    fs::rename(&saved, records).unwrap();
    let store = app_state::initialize_cli_store().unwrap();
    assert!(store.get_skill_by_id("other").unwrap().is_some());
    assert!(
        store.get_skill_by_id("foo").unwrap().is_some(),
        "restoring the missing metadata folder deleted the adopted row, doc={}",
        home.library_skill().is_file()
    );
}

/// Another skill's sync record kept in the file named for the skill taken
/// in: the file's name says neither whose it is nor that the skill has one.
#[test]
fn a_record_named_for_a_skill_but_holding_another_never_settles_it() {
    let home = legacy_home();
    legacy_database(&home);
    let library = home.tmp.path().join("library");
    let incoming = incoming_sync_record(&home);
    fs::rename(&incoming, incoming.with_file_name("foo.json")).unwrap();
    adoption_begun_by_an_older_version(&library);

    let store = app_state::initialize_cli_store().unwrap();
    assert!(
        store.get_skill_by_id("foo").unwrap().is_some(),
        "foo.json belonged to other; document={}, other={}, receipt={}",
        home.library_skill().is_file(),
        store.get_skill_by_id("other").unwrap().is_some(),
        library.join(".legacy-repoint-from").exists()
    );
}

/// [`a_skill_whose_folder_another_sync_record_claims_waits_for_the_owner`],
/// with the skill disabled in the old database: the start that enables it
/// writes no record of it either.
#[test]
fn a_start_that_enables_old_skills_never_writes_a_record_another_claims() {
    let home = legacy_home();
    legacy_database(&home);
    let old = old_library(&home);
    let old_db = SkillStore::new(&database_file(&old, "")).unwrap();
    old_db.update_skill_enabled("foo", false).unwrap();
    drop(old_db);
    let library = home.tmp.path().join("library");
    let claim = incoming_sync_record(&home);
    let mut record: Value = serde_json::from_slice(&fs::read(&claim).unwrap()).unwrap();
    record["path"] = json!("foo");
    record["path_key"] = json!("foo");
    fs::write(&claim, record.to_string()).unwrap();
    adoption_begun_by_an_older_version(&library);

    drop(app_state::initialize_cli_store().unwrap());
    let duplicate = claim.with_file_name("foo.json").exists();
    let second = app_state::initialize_cli_store().err();
    assert!(!duplicate, "startup published a duplicate claim; next startup={second:#?}");
}

/// A skill waiting for the owner to settle whose its folder is, and a
/// backup pull, restore or clone reindexing meanwhile: the reindex waits
/// too.
#[test]
fn a_backup_reindex_waits_while_the_old_library_is_being_taken_in() {
    let home = legacy_home();
    legacy_database(&home);
    let library = home.tmp.path().join("library");
    let claim = incoming_sync_record(&home);
    let mut record: Value = serde_json::from_slice(&fs::read(&claim).unwrap()).unwrap();
    record["path"] = json!("foo");
    record["path_key"] = json!("foo");
    fs::write(claim, record.to_string()).unwrap();
    adoption_begun_by_an_older_version(&library);
    let store = app_state::initialize_cli_store().unwrap();
    assert!(store.get_skill_by_id("foo").unwrap().is_some());
    assert!(central_repo::skills_awaiting_sync_records().contains("foo"));

    let result = crate::core::sync_metadata::with_repo_lock("backup reconcile", || {
        crate::commands::git_backup::reconcile_skills_index_unlocked(&store)
    });
    let other = store.get_skill_by_id("other").unwrap().map(|row| row.central_path);
    assert!(
        store.get_skill_by_id("foo").unwrap().is_some(),
        "backup reconcile={result:?}, another row now points to {other:?}"
    );
}

/// The owner renames a preset while the reindex is put off: the new name is
/// the one the reindex reads once the old library is in.
#[test]
fn a_preset_renamed_while_the_reindex_is_put_off_keeps_its_new_name() {
    use crate::commands::presets::{create_preset_internal, update_preset_internal};
    let home = legacy_home();
    legacy_database(&home);
    let library = home.tmp.path().join("library");
    let _ = incoming_sync_record(&home);
    write(&library, "skills/foo/SKILL.md", "---\nname: other-owner\n---\n");
    adoption_begun_by_an_older_version(&library);
    let store = app_state::initialize_cli_store().unwrap();
    let preset = create_preset_internal(&store, "Original", None, None).unwrap();
    update_preset_internal(&store, &preset.id, "Revised", None, None).unwrap();
    let presets = store.get_all_scenarios().unwrap();
    assert!(presets.iter().any(|item| item.id == preset.id && item.name == "Revised"));
    drop(store);
    fs::rename(library.join("skills/foo"), home.tmp.path().join("owner-kept")).unwrap();

    let store = app_state::initialize_cli_store().unwrap();
    let saved = store.get_all_scenarios().unwrap().into_iter().find(|item| item.id == preset.id);
    assert_eq!(saved.unwrap().name, "Revised", "the acknowledged change was lost after reindex");
}

/// A library whose sync metadata holds `schema.json` alone, an old skill
/// disabled, and another whose folder is in the way: a write while the
/// reindex is put off neither completes the skills snapshot nor makes a
/// presets one.
#[test]
fn a_write_while_the_reindex_is_put_off_never_completes_a_partial_snapshot() {
    let home = legacy_home();
    legacy_database(&home);
    let old = old_library(&home);
    write(&old, "skills/bar/SKILL.md", "---\nname: bar\n---\n");
    let old_db = SkillStore::new(&database_file(&old, "")).unwrap();
    let mut bar = git_skill("bar", "https://example.invalid/bar.git");
    bar.central_path = old.join("skills/bar").display().to_string();
    old_db.insert_skill(&bar).unwrap();
    old_db.update_skill_enabled("foo", false).unwrap();
    drop(old_db);
    let library = home.tmp.path().join("library");
    write(&library, "skills/bar/SKILL.md", "---\nname: other-owner\n---\n");
    let schema = json!({ "schema_version": 1, "app_min_version": "2.0.0", "created_by": "x" });
    write(&library, "skills/.skills-manager/schema.json", &schema.to_string());
    adoption_begun_by_an_older_version(&library);
    let _ = app_state::initialize_cli_store();
    let store = SkillStore::new(&library.join(central_repo::DB_FILE_NAME)).unwrap();
    let metadata = library.join("skills/.skills-manager");

    let written = crate::core::sync_metadata::write_all_from_db(&store);
    assert!(!metadata.join("skills").exists(), "write={written:?} completed the snapshot");
    assert!(!metadata.join("scenarios").exists(), "write={written:?} made a presets snapshot");
    let tagged = crate::core::sync_metadata::ensure_skill_metadata(&store, "foo");
    assert!(!metadata.join("skills").exists(), "one record={tagged:?} completed the snapshot");
}

/// A skill waiting for the owner to settle whose its folder is, and another
/// device's toggle of it in a preset, not read yet: neither its record nor
/// its toggles, written for an edit, take what the database has not read.
#[test]
fn a_single_record_written_while_the_reindex_is_put_off_keeps_what_is_unread() {
    use crate::core::skill_store::ScenarioRecord;
    let home = legacy_home();
    legacy_database(&home);
    let library = home.tmp.path().join("library");
    let claim = incoming_sync_record(&home);
    let mut record: Value = serde_json::from_slice(&fs::read(&claim).unwrap()).unwrap();
    record["path"] = json!("foo");
    record["path_key"] = json!("foo");
    fs::write(&claim, record.to_string()).unwrap();
    adoption_begun_by_an_older_version(&library);
    let store = app_state::initialize_cli_store().unwrap();
    let preset = ScenarioRecord {
        id: "p".to_string(),
        name: "P".to_string(),
        description: None,
        icon: None,
        sort_order: 0,
        created_at: 1,
        updated_at: 1,
    };
    store.insert_scenario(&preset).unwrap();
    store.add_skill_to_scenario("p", "foo").unwrap();
    store.set_active_scenario("p").unwrap();
    let member = library.join("skills/.skills-manager/scenario-skills/p/foo.json");
    let unread = json!({
        "schema_version": 1, "scenario_id": "p", "skill_id": "foo", "sort_order": 0,
        "tools": { "cursor": true },
    });
    write(member.parent().unwrap(), "foo.json", &unread.to_string());

    let tagged = crate::core::sync_metadata::ensure_skill_metadata(&store, "foo");
    let ids = ["foo".to_string()];
    let tools = ["claude_code".to_string()];
    crate::core::scenario_service::set_active_preset_tool_toggles(&store, &ids, &tools, true)
        .unwrap();

    assert!(
        !claim.with_file_name("foo.json").exists(),
        "a record of a skill whose folder another record claims was written: {tagged:?}"
    );
    let toggles = serde_json::from_slice::<Value>(&fs::read(&member).unwrap()).unwrap();
    assert_eq!(toggles["tools"]["cursor"], json!(true), "an unread toggle was lost: {toggles}");
    assert_eq!(toggles["tools"]["claude_code"], json!(true), "the toggle made was not written");
}

// ── what moved is what is here, by its bytes (sm-2eo.7 R9) ──

/// Stopped after taking in the old library, before the first start that
/// opens the database: the owner kept the folder that moved under another
/// name and put another in its place.
#[test]
fn a_folder_that_moved_never_vouches_for_another_put_in_its_place() {
    let home = legacy_home();
    legacy_database(&home);
    open_the_app();
    let library = home.tmp.path().join("library");
    assert!(library.join(".legacy-repoint-from").is_file());
    fs::rename(library.join("skills/foo"), library.join("skills/retained")).unwrap();
    let unrelated = "---\nname: unrelated\n---\nanother owner's folder\n";
    write(&library, "skills/foo/SKILL.md", unrelated);

    let store = app_state::initialize_cli_store().unwrap();
    let path = PathBuf::from(stored(&store, "foo").central_path);
    assert_ne!(
        path,
        library.join("skills/foo"),
        "row took the new occupant: {:?}",
        fs::read_to_string(path.join("SKILL.md")).unwrap()
    );
}

/// The folder that moved cannot be read as the start settles its move, as
/// when another program holds a file of it: the next start settles it.
#[cfg(windows)]
#[test]
fn a_move_whose_folder_cannot_be_read_yet_is_settled_at_the_next_start() {
    use std::os::windows::fs::OpenOptionsExt;
    let home = legacy_home();
    legacy_database(&home);
    let library = database_moved_in(&home);
    let old = old_library(&home);
    let digest = central_repo::entry_digest(&old.join("skills")).unwrap();
    let paths = json!(["skills/", "skills/foo/", "skills/foo/SKILL.md"]);
    adoption_moving(&home, json!({ "rel": "skills", "paths": paths, "digest": digest }));
    fs::rename(old.join("skills"), library.join("skills")).unwrap();
    let document = library.join("skills/foo/SKILL.md");
    let held = fs::OpenOptions::new().read(true).share_mode(0).open(&document).unwrap();
    let _ = app_state::initialize_cli_store();
    drop(held);

    let store = app_state::initialize_cli_store().unwrap();
    assert_eq!(
        PathBuf::from(stored(&store, "foo").central_path),
        library.join("skills/foo"),
        "a single sharing violation consumed the intent for a genuine rename"
    );
}

/// A skill holding a file far deeper than any skill keeps one: the whole of
/// it moves in.
#[test]
fn a_skill_holding_folders_at_any_depth_moves_in_whole() {
    let home = legacy_home();
    legacy_database(&home);
    let nested = format!("skills/foo/{}data.txt", "d/".repeat(34));
    write(&old_library(&home), &nested, "owned support file");
    drop(app_state::initialize_cli_store().unwrap());
    let store = app_state::initialize_cli_store().unwrap();
    assert!(
        home.library_skill().is_file(),
        "two starts left the whole skill behind, row={}",
        stored(&store, "foo").central_path
    );
}

// ── an earlier version's record proves nothing; content proves (sm-2eo.7 R9, R14) ──

/// [`an_earlier_versions_bare_record_takes_no_folder_another_skill_may_own`],
/// with the folder the owner kept deep in another.
#[test]
fn an_earlier_versions_bare_record_looks_for_another_owner_at_any_depth() {
    let home = legacy_home();
    let library = moved_by_an_earlier_version_beside_another(&home, "foo");
    let old = old_library(&home);
    let deep = library.join("skills/a/b/c/d/e/f/retained");
    fs::create_dir_all(deep.parent().unwrap()).unwrap();
    fs::rename(library.join("skills/foo-retained"), deep).unwrap();
    fs::write(library.join(".legacy-repoint-from"), old.display().to_string()).unwrap();

    let store = app_state::initialize_cli_store().unwrap();
    assert_eq!(
        PathBuf::from(stored(&store, "foo").central_path),
        old.join("skills/foo"),
        "two unclaimed folders with the same frontmatter name"
    );
}

/// [`an_earlier_versions_bare_record_takes_no_folder_another_skill_may_own`],
/// with the folder the owner kept unreadable while the start looks.
#[cfg(windows)]
#[test]
fn a_folder_that_cannot_be_read_may_be_another_owner() {
    use std::os::windows::fs::OpenOptionsExt;
    let home = legacy_home();
    let library = moved_by_an_earlier_version_beside_another(&home, "foo");
    let old = old_library(&home);
    fs::write(library.join(".legacy-repoint-from"), old.display().to_string()).unwrap();
    let retained = library.join("skills/foo-retained/SKILL.md");
    let held = fs::OpenOptions::new().read(true).share_mode(0).open(&retained).unwrap();
    let opened = app_state::initialize_cli_store().unwrap();
    drop(held);
    assert_eq!(
        PathBuf::from(stored(&opened, "foo").central_path),
        old.join("skills/foo"),
        "the unreadable original was excluded as a competing owner"
    );
}

/// A skill whose content hash proves no folder here at the first start,
/// and the owner putting its own back before the next: that one proves it.
#[test]
fn a_folder_not_proven_yet_is_proven_once_its_content_is_back() {
    let home = legacy_home();
    legacy_database(&home);
    let old = old_library(&home);
    let old_db = SkillStore::new(&database_file(&old, "")).unwrap();
    let mut foo = stored(&old_db, "foo");
    let hash = crate::core::content_hash::hash_directory(&old.join("skills/foo")).unwrap();
    foo.content_hash = Some(hash);
    old_db.upsert_skill(&foo).unwrap();
    drop(old_db);
    let library = database_moved_in(&home);
    fs::rename(old.join("skills"), library.join("skills")).unwrap();
    fs::rename(library.join("skills/foo"), library.join("skills/retained")).unwrap();
    write(&library, "skills/foo/SKILL.md", "---\nname: unrelated\n---\n");
    fs::write(library.join(".legacy-repoint-from"), repoint_from(&old)).unwrap();
    let first = app_state::initialize_cli_store().unwrap();
    assert_eq!(PathBuf::from(stored(&first, "foo").central_path), old.join("skills/foo"));
    drop(first);
    fs::rename(library.join("skills/foo"), library.join("skills/owner-kept")).unwrap();
    fs::rename(library.join("skills/retained"), library.join("skills/foo")).unwrap();

    let store = app_state::initialize_cli_store().unwrap();
    assert_eq!(
        PathBuf::from(stored(&store, "foo").central_path),
        library.join("skills/foo"),
        "hash matches the original again; receipt={}",
        library.join(".legacy-repoint-from").exists()
    );
}

/// A local skill whose source folder was in the old library too, both
/// moved by an earlier version that kept the old library's path alone, as
/// plain text: neither path is rewritten on a record this version cannot
/// read (sm-2eo.7 R14).
#[test]
fn an_earlier_versions_bare_record_leaves_a_local_source_as_it_was() {
    let home = legacy_home();
    legacy_database(&home);
    let old = old_library(&home);
    write(&old, "local-source/SKILL.md", "---\nname: foo\n---\n");
    let original = SkillStore::new(&database_file(&old, "")).unwrap();
    let mut foo = stored(&original, "foo");
    foo.source_type = "local".to_string();
    foo.source_ref = Some(old.join("local-source").display().to_string());
    foo.source_ref_resolved = foo.source_ref.clone();
    original.upsert_skill(&foo).unwrap();
    drop(original);
    let library = database_moved_in(&home);
    for entry in ["skills", "local-source"] {
        fs::rename(old.join(entry), library.join(entry)).unwrap();
    }
    fs::write(library.join(".legacy-repoint-from"), old.display().to_string()).unwrap();

    let store = app_state::initialize_cli_store().unwrap();
    let adopted = stored(&store, "foo");
    assert_eq!(PathBuf::from(adopted.central_path), old.join("skills/foo"));
    assert_eq!(
        adopted.source_ref.as_deref(),
        Some(old.join("local-source").to_str().unwrap())
    );
    assert!(library.join(".legacy-repoint-from").exists());
}

// ── the old library, however it is spelled (sm-2eo.7 R9) ──

/// An old skill whose row spells the old library with another case, as
/// Windows allows.
#[cfg(windows)]
#[test]
fn an_old_skill_spelled_with_another_case_is_repointed() {
    let home = legacy_home();
    legacy_database(&home);
    let old = old_library(&home);
    let original = SkillStore::new(&database_file(&old, "")).unwrap();
    let mut foo = stored(&original, "foo");
    let alias = old.parent().unwrap().join(".AGENT-SKILLS/skills/foo");
    assert!(alias.join("SKILL.md").is_file());
    foo.central_path = alias.display().to_string();
    original.upsert_skill(&foo).unwrap();
    drop(original);

    let opened = app_state::initialize_cli_store().unwrap();
    let path = PathBuf::from(stored(&opened, "foo").central_path);
    assert!(
        path.join("SKILL.md").is_file(),
        "row={path:?}, moved_doc={}, pending={}",
        home.library_skill().is_file(),
        central_repo::legacy_adoption_unfinished()
    );
}

/// A skill whose row reaches the library through a link to it: both writers
/// of sync records and the reindex take it as the skill in the library.
#[cfg(windows)]
#[test]
fn a_skill_reached_through_a_link_to_the_library_takes_part_in_the_sync() {
    let lib = library();
    let skills = central_repo::skills_dir();
    write(&skills, "case/SKILL.md", "---\nname: case\n---\n");
    let alias = lib.tmp.path().join("library-alias");
    link_folder(skills.parent().unwrap(), &alias);
    let mut skill = git_skill("case", TEAM_URL);
    skill.central_path = alias.join("skills/case").display().to_string();
    lib.store.insert_skill(&skill).unwrap();
    crate::core::sync_metadata::write_all_from_db(&lib.store).unwrap();
    let file = skills.join(".skills-manager/skills/case.json");
    let record: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    assert_eq!(record["path"], json!("case"));
    crate::core::sync_metadata::reindex_from_metadata(&lib.store).unwrap();
    junction::delete(&alias).unwrap();
    assert_eq!(PathBuf::from(stored(&lib.store, "case").central_path), skills.join("case"));
}

// ── Round 10 reviewer assertions (sm-2eo.7 R10) ──

fn review10_other_wal(home: &LegacyHome) -> Vec<u8> {
    let root = home.tmp.path().join("other-library");
    fs::create_dir_all(&root).unwrap();
    let db = database_file(&root, "");
    drop(SkillStore::new(&db).unwrap());
    let reader = rusqlite::Connection::open(&db).unwrap();
    reader.query_row("SELECT count(*) FROM sqlite_master", [], |_| Ok(())).unwrap();
    let writer = SkillStore::new(&db).unwrap();
    writer.set_setting("second_store", "second").unwrap();
    fs::read(database_file(&root, "-wal")).unwrap()
}

#[test]
fn review10_source_side_intent_checks_the_wal_it_resumes() {
    let home = legacy_home();
    let _library = database_split_from_its_wal(&home);
    let source = database_file(&old_library(&home), "-wal");
    let digest = central_repo::entry_digest(&source).unwrap();
    let wal = format!("{}-wal", central_repo::DB_FILE_NAME);
    handoff_stopped_after_the_database_file(&home, json!({
        "in_flight_db_file": {"name": wal, "digest": digest}
    }));
    fs::rename(&source, home.tmp.path().join("original.wal")).unwrap();
    fs::write(&source, review10_other_wal(&home)).unwrap();

    if let Ok(store) = app_state::initialize_cli_store() {
        panic!("source-side retry opened owner={:?}, other={:?}",
            store.get_setting("legacy_setting").unwrap(), store.get_setting("second_store").unwrap());
    }
}

/// Windows only: elsewhere, a key that cannot move is a folder that cannot
/// be written, and the WAL beside it cannot move either. See
/// [`review11_portable_settled_wal_stays_identified_until_the_database_opens`].
/// The record keeps what each file held, as this version's plan does: a WAL
/// a record kept nothing of no longer moves at all (sm-2eo.7 R12-01, R14).
#[cfg(windows)]
#[test]
fn review10_settled_wal_stays_identified_until_the_database_opens() {
    let home = legacy_home();
    let library = database_split_from_its_wal(&home);
    let old = old_library(&home);
    let wal = format!("{}-wal", central_repo::DB_FILE_NAME);
    let held = refuse_moving(&old.join(".secret.key"));
    handoff_stopped_after_the_database_file(&home, json!({}));
    assert!(app_state::initialize_cli_store().is_err());
    let pending = library.join(".legacy-adoption-pending");
    let receipt: Value = serde_json::from_slice(&fs::read(&pending).unwrap()).unwrap();
    assert!(receipt["moved_db_files"].as_array().unwrap().contains(&json!(wal)));
    drop(held);
    fs::rename(library.join(&wal), home.tmp.path().join("original.wal")).unwrap();
    fs::write(library.join(wal), review10_other_wal(&home)).unwrap();

    if let Ok(store) = app_state::initialize_cli_store() {
        panic!("settled retry opened owner={:?}, other={:?}",
            store.get_setting("legacy_setting").unwrap(), store.get_setting("second_store").unwrap());
    }
}

#[test]
fn review10_empty_legacy_journal_keeps_a_missing_sources_wal() {
    let home = legacy_home();
    let library = database_split_from_its_wal(&home);
    adoption_begun_by_an_older_version(&library);
    let old = old_library(&home);
    let away = home.tmp.path().join("original-library");
    fs::rename(&old, &away).unwrap();
    let elsewhere = home.tmp.path().join("replacement");
    fs::create_dir_all(&elsewhere).unwrap();
    drop(SkillStore::new(&database_file(&elsewhere, "")).unwrap());
    fs::create_dir_all(&old).unwrap();
    fs::copy(elsewhere.join(".secret.key"), old.join(".secret.key")).unwrap();

    if let Ok(store) = app_state::initialize_cli_store() {
        panic!("empty marker opened owner={:?}, original wal={}, pending={}",
            store.get_setting("legacy_setting").unwrap(), database_file(&away,"-wal").is_file(),
            library.join(".legacy-adoption-pending").exists());
    }
}

#[test]
fn review10_an_older_listed_folder_requires_identity_after_upgrade() {
    let home = legacy_home();
    let library = moved_by_an_earlier_version_beside_another(&home, "other-owner");
    let old = old_library(&home);
    let record = json!({
        "receipt_version":2, "legacy_root": old.display().to_string(),
        "adopted_paths":["skills/", "skills/foo/", "skills/foo/SKILL.md"]
    });
    fs::write(library.join(".legacy-repoint-from"), record.to_string()).unwrap();
    let store = app_state::initialize_cli_store().unwrap();
    assert_eq!(PathBuf::from(stored(&store,"foo").central_path), old.join("skills/foo"));
}

/// The prior tip's record of a folder moving, with a directory digest of its
/// own making and the record version it kept: this version cannot read that
/// record, and takes nothing on it, the folder that moved least of all
/// (sm-2eo.7 R14).
#[test]
fn review10_prior_tip_directory_digest_no_longer_recovers_a_rename() {
    use sha2::{Digest, Sha256};
    let home = legacy_home();
    legacy_database(&home);
    let old = old_library(&home);
    let library = database_moved_in(&home);
    let document = fs::read(home.legacy_skill()).unwrap();
    let mut digest = Sha256::new();
    digest.update(b"dir\0foo\0dir\0SKILL.md\0file\0");
    digest.update((document.len() as u64).to_le_bytes());
    digest.update(document);
    digest.update(b"end\0end\0");
    adoption_moving(&home, json!({
        "rel":"skills", "paths":["skills/", "skills/foo/", "skills/foo/SKILL.md"],
        "digest":format!("{:x}", digest.finalize())
    }));
    let pending = library.join(".legacy-adoption-pending");
    let mut prior_tip = serde_json::from_slice::<Value>(&fs::read(&pending).unwrap()).unwrap();
    prior_tip["receipt_version"] = json!(2);
    fs::write(&pending, prior_tip.to_string()).unwrap();
    fs::rename(old.join("skills"), library.join("skills")).unwrap();

    assert!(app_state::initialize_cli_store().is_err(), "the prior tip's record was read");
    assert_eq!(fs::read_to_string(&pending).unwrap(), prior_tip.to_string());
}

#[cfg(windows)]
#[test]
fn review10_nested_link_requires_the_recorded_pointee() {
    let home = legacy_home();
    legacy_database(&home);
    let old = old_library(&home);
    let original = home.tmp.path().join("original");
    let different = home.tmp.path().join("different");
    fs::rename(old.join("skills/foo"), &original).unwrap();
    write(&different, "SKILL.md", "---\nname: other-owner\n---\n");
    link_folder(&original, &old.join("skills/foo"));
    open_the_app();
    let link = home.library_skill().parent().unwrap().to_owned();
    fs::rename(&link, home.tmp.path().join("retained-junction")).unwrap();
    link_folder(&different, &link);

    let store = app_state::initialize_cli_store().unwrap();
    let bound = PathBuf::from(stored(&store,"foo").central_path);
    junction::delete(&link).unwrap();
    assert_eq!(bound, old.join("skills/foo"));
}

#[cfg(windows)]
#[test]
fn review10_filename_case_cannot_overwrite_another_incoming_id() {
    let home = legacy_home();
    legacy_database(&home);
    let library = home.tmp.path().join("library");
    let incoming = incoming_sync_record(&home);
    let incoming_at = incoming.with_file_name("FOO.json");
    fs::rename(incoming, &incoming_at).unwrap();
    adoption_begun_by_an_older_version(&library);
    let store = app_state::initialize_cli_store().unwrap();
    let data: Value = serde_json::from_slice(&fs::read(incoming_at).unwrap()).unwrap();
    let unread_row = store.get_skill_by_id("other").unwrap().is_some();
    assert_eq!(data["skill_id"], json!("other"), "unread row exists={unread_row}");
}

fn review10_deferred_library() -> Library {
    let lib = library();
    add(&lib.store, git_skill("known", TEAM_URL));
    crate::core::sync_metadata::write_all_from_db(&lib.store).unwrap();
    crate::core::reindex_guard::record_reindex_deferred("waiting for adoption inventory");
    lib
}

#[test]
fn review10_editing_tags_preserves_an_unread_source_branch() {
    let lib = review10_deferred_library();
    let path = crate::core::sync_metadata::metadata_dir().join("skills/known.json");
    let mut record: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    record["source"]["branch"] = json!("synced-branch");
    fs::write(&path, record.to_string()).unwrap();
    crate::commands::skills::set_skill_tags_internal(&lib.store, "known", &["owner-tag".into()])
        .unwrap();
    let edited: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert_eq!(edited["tags"], json!(["owner-tag"]));
    assert_eq!(edited["source"]["branch"], json!("synced-branch"));
}

#[test]
fn review10_editing_an_alternate_filename_keeps_a_single_record() {
    let lib = review10_deferred_library();
    let path = crate::core::sync_metadata::metadata_dir().join("skills/known.json");
    fs::rename(&path, path.with_file_name("incoming.json")).unwrap();
    crate::commands::skills::set_skill_tags_internal(&lib.store, "known", &["owner-tag".into()])
        .unwrap();
    crate::core::sync_metadata::reindex_from_metadata(&lib.store).unwrap();
}

#[test]
fn review10_refused_import_keeps_the_incoming_record() {
    let lib = review10_deferred_library();
    let folder = central_repo::skills_dir().join("new");
    write(&folder, "SKILL.md", "---\nname: new\n---\n");
    let path = crate::core::sync_metadata::metadata_dir().join("skills/new.json");
    let known = path.with_file_name("known.json");
    fs::rename(&known, &path).unwrap();
    let before = fs::read(&path).unwrap();
    let row = git_skill("new", TEAM_URL);
    let refused = crate::core::sync_metadata::with_repo_lock("import", || {
        crate::core::skill_placement::register_new_skill_unlocked(&lib.store, &row, true)
    });
    assert!(refused.is_err());
    assert_eq!(fs::read(&path).ok(), Some(before), "rollback removed the protected record");
}

#[test]
fn review10_preset_edit_with_snapshot_in_transit_survives_reindex() {
    use crate::commands::presets::{create_preset_internal, update_preset_internal};
    let lib = review10_deferred_library();
    let original = create_preset_internal(&lib.store,"original",None,None).unwrap();
    let scenarios = crate::core::sync_metadata::metadata_dir().join("scenarios");
    let retained = lib.tmp.path().join("incoming-scenarios");
    fs::rename(&scenarios, &retained).unwrap();
    update_preset_internal(&lib.store,&original.id,"revised",None,None).unwrap();
    fs::rename(&retained,&scenarios).unwrap();
    crate::core::sync_metadata::reindex_from_metadata(&lib.store).unwrap();
    let presets = lib.store.get_all_scenarios().unwrap();
    let preset = presets.into_iter().find(|p| p.id == original.id).unwrap();
    assert_eq!(preset.name, "revised");
}

#[cfg(windows)]
#[test]
fn review10_row_and_deployed_link_use_same_content_proof() {
    use crate::core::skill_store::SkillTargetRecord;
    let home = legacy_home();
    legacy_database(&home);
    let old = old_library(&home);
    let store = SkillStore::new(&database_file(&old, "")).unwrap();
    let skill_dir = old.join("skills/foo");
    let mut foo = stored(&store, "foo");
    foo.content_hash = Some(crate::core::content_hash::hash_directory(&skill_dir).unwrap());
    store.upsert_skill(&foo).unwrap();
    let deployed = home.tmp.path().join("deployed");
    link_folder(&skill_dir, &deployed);
    store.insert_target(&SkillTargetRecord {
        id: "deployment".into(), skill_id: "foo".into(), tool: "cursor".into(),
        target_path: deployed.display().to_string(), mode: "symlink".into(), status: "ok".into(),
        synced_at: None, last_error: None, source_hash: foo.content_hash.clone()
    }).unwrap();
    drop(store);
    open_the_app();
    let library_skill = home.library_skill().parent().unwrap().to_owned();
    write(&library_skill, ".gitignore", "output\n");
    let store = app_state::initialize_cli_store().unwrap();
    assert_eq!(PathBuf::from(stored(&store, "foo").central_path), library_skill);
    let resolved = dunce::canonicalize(&deployed).ok();
    // Repointed, it may be a symbolic link rather than a junction.
    fs::remove_dir(&deployed).unwrap();
    assert_eq!(resolved, Some(dunce::canonicalize(&library_skill).unwrap()));
}

#[cfg(windows)]
#[test]
fn review10_an_existing_owner_through_an_alias_prevents_historical_name_proof() {
    let home = legacy_home();
    legacy_database(&home);
    let old = old_library(&home);
    let library = database_moved_in(&home);
    let skills = library.join("skills");
    fs::rename(old.join("skills"), &skills).unwrap();
    let alias = home.tmp.path().join("skills-alias");
    link_folder(&skills, &alias);
    let mut other = git_skill("other", TEAM_URL);
    other.central_path = alias.join("foo").display().to_string();
    let original = SkillStore::new(&database_file(&library, "")).unwrap();
    original.insert_skill(&other).unwrap();
    drop(original);
    fs::write(library.join(".legacy-repoint-from"), old.display().to_string()).unwrap();
    let store = app_state::initialize_cli_store().unwrap();
    let got = PathBuf::from(stored(&store, "foo").central_path);
    assert!(stored(&store, "other").central_path.ends_with("foo"));
    junction::delete(&alias).unwrap();
    assert_eq!(got, old.join("skills/foo"));
}

#[test]
fn review10_current_digest_mismatch_is_retryable_for_the_right_wal() {
    let home = legacy_home();
    let library = database_split_from_its_wal(&home);
    let source = database_file(&old_library(&home), "-wal");
    let correct = fs::read(&source).unwrap();
    let digest = central_repo::entry_digest(&source).unwrap();
    let wal = format!("{}-wal", central_repo::DB_FILE_NAME);
    let pending = json!({"name": wal, "digest":digest});
    handoff_stopped_after_the_database_file(&home, json!({"in_flight_db_file":pending}));
    let dest = library.join(&wal);
    fs::rename(&source, &dest).unwrap();
    fs::write(&dest, review10_other_wal(&home)).unwrap();
    assert!(app_state::initialize_cli_store().is_err());
    let saved: Value = serde_json::from_slice(&fs::read(library.join(".legacy-adoption-pending")).unwrap()).unwrap();
    assert_eq!(saved["in_flight_db_file"], pending);
    fs::write(&dest, correct).unwrap();
    let store = app_state::initialize_cli_store().unwrap();
    assert_eq!(store.get_setting("legacy_setting").unwrap().as_deref(), Some("kept"));
}

#[test]
fn review10_restore_reports_the_state_it_leaves() {
    let lib = review10_deferred_library();
    let skills = central_repo::skills_dir();
    git(&skills, &["init","-q","-b","main"]);
    git(&skills, &["config","user.name","Review fixture"]);
    git(&skills, &["config","user.email","review@example.invalid"]);
    write(&skills, "known/SKILL.md", "snapshot version\n");
    git(&skills, &["add","-A"]);
    git(&skills, &["commit","-qm","saved version"]);
    git(&skills, &["tag","sm-v-review"]);
    write(&skills, "known/SKILL.md", "current version\n");
    git(&skills, &["commit","-qam","current version"]);
    let before = git(&skills, &["rev-parse","HEAD"]);
    fs::write(central_repo::base_dir().join(".legacy-repoint-from"), "pending").unwrap();

    let restore = crate::core::reindex_guard::restore_and_reindex;
    let restored = restore(&lib.store, &skills, "sm-v-review");
    let refusal = restored
        .expect_err("expected the pending adoption to defer the index");
    assert!(refusal.to_string().contains("old library"), "{refusal:#}");
    let after = git(&skills, &["rev-parse","HEAD"]);
    assert_eq!(fs::read_to_string(skills.join("known/SKILL.md")).unwrap(), "current version\n",
        "restore returned only a refusal; before={before}, after={after}, error={refusal:#}");
}
#[cfg(windows)]
#[test]
fn review10_unchanged_deployed_link_repoints() {
    use crate::core::skill_store::SkillTargetRecord;
    let home = legacy_home();
    legacy_database(&home);
    let old = old_library(&home);
    let store = SkillStore::new(&database_file(&old, "")).unwrap();
    let skill_dir = old.join("skills/foo");
    let mut foo = stored(&store, "foo");
    foo.content_hash = Some(crate::core::content_hash::hash_directory(&skill_dir).unwrap());
    store.upsert_skill(&foo).unwrap();
    let deployed = home.tmp.path().join("deployed");
    link_folder(&skill_dir, &deployed);
    store.insert_target(&SkillTargetRecord {
        id: "deployment".into(), skill_id: "foo".into(), tool: "cursor".into(),
        target_path: deployed.display().to_string(), mode: "symlink".into(), status: "ok".into(),
        synced_at: None, last_error: None, source_hash: foo.content_hash.clone()
    }).unwrap();
    drop(store);
    open_the_app();
    let library_skill = home.library_skill().parent().unwrap().to_owned();
    let store = app_state::initialize_cli_store().unwrap();
    assert_eq!(PathBuf::from(stored(&store, "foo").central_path), library_skill);
    let resolved = dunce::canonicalize(&deployed).ok();
    assert_eq!(resolved, Some(dunce::canonicalize(&library_skill).unwrap()));
}


#[test]
fn review10_memberships_in_transit_keep_the_adopted_row_pending() {
    let home = legacy_home();
    legacy_database(&home);
    let library = home.tmp.path().join("library");
    let _ = incoming_sync_record(&home);
    let metadata = library.join("skills/.skills-manager");
    let saved = home.tmp.path().join("incoming");
    fs::create_dir_all(&saved).unwrap();
    for name in ["schema.json","skills","scenarios"] {
        fs::rename(metadata.join(name), saved.join(name)).unwrap();
    }
    write(&metadata,"scenario-skills/p/other.json",
        r#"{"schema_version":1,"scenario_id":"p","skill_id":"other","sort_order":0,"tools":{}}"#);
    adoption_begun_by_an_older_version(&library);
    let first = app_state::initialize_cli_store();
    drop(first);
    let pending = central_repo::skills_awaiting_sync_records().contains("foo");
    for name in ["schema.json","skills","scenarios"] {
        if metadata.join(name).exists() {
            let aside = home.tmp.path().join(format!("intervening-{name}"));
            fs::rename(metadata.join(name), aside).unwrap();
        }
        fs::rename(saved.join(name), metadata.join(name)).unwrap();
    }
    fs::remove_file(metadata.join("scenario-skills/p/other.json")).unwrap();
    let store = app_state::initialize_cli_store().unwrap();
    let adopted = store.get_skill_by_id("foo").unwrap();
    assert!(adopted.is_some(), "adopted row lost, first pending={pending}");
}

#[test]
fn review10_deferred_tag_edit_survives_an_incoming_record_for_the_pending_skill() {
    let home = legacy_home();
    legacy_database(&home);
    let library = home.tmp.path().join("library");
    let incoming = incoming_sync_record(&home);
    let other: Value = serde_json::from_slice(&fs::read(&incoming).unwrap()).unwrap();
    let mut collision = other.clone();
    collision["path"] = json!("foo");
    collision["path_key"] = json!("foo");
    fs::write(&incoming, collision.to_string()).unwrap();
    adoption_begun_by_an_older_version(&library);
    let store = app_state::initialize_cli_store().unwrap();
    assert!(central_repo::skills_awaiting_sync_records().contains("foo"));
    crate::commands::skills::set_skill_tags_internal(&store, "foo", &["owner-edit".into()])
        .unwrap();
    drop(store);
    fs::write(&incoming, other.to_string()).unwrap();
    collision["skill_id"] = json!("foo");
    fs::write(incoming.with_file_name("foo.json"), collision.to_string()).unwrap();
    let store = app_state::initialize_cli_store().unwrap();
    assert_eq!(store.get_tags_map().unwrap().remove("foo").unwrap_or_default(), vec!["owner-edit"]);
}

/// Proof by name alone is gone with the records that relied on it: an
/// earlier version's bare record rebinds nothing, whatever the folder's
/// marker is spelled (sm-2eo.7 R14).
#[test]
fn review10_historical_lowercase_marker_no_longer_qualifies_for_name_proof() {
    let home = legacy_home();
    legacy_database(&home);
    let old = old_library(&home);
    let library = database_moved_in(&home);
    fs::rename(old.join("skills"), library.join("skills")).unwrap();
    let foo = library.join("skills/foo");
    fs::rename(foo.join("SKILL.md"), foo.join("rename-stage")).unwrap();
    fs::rename(foo.join("rename-stage"), foo.join("skill.md")).unwrap();
    fs::write(library.join(".legacy-repoint-from"), old.display().to_string()).unwrap();
    let store = app_state::initialize_cli_store().unwrap();
    assert_eq!(PathBuf::from(stored(&store, "foo").central_path), old.join("skills/foo"));
    assert!(library.join(".legacy-repoint-from").exists());
}

#[test]
fn review10_keep_local_persists_before_clearing_source_evidence() {
    let lib = review10_deferred_library();
    assert!(baseline::load("known").unwrap().is_some());
    crate::commands::skills::keep_skill_as_local_internal(&lib.store, "known", false).unwrap();
    assert_eq!(stored(&lib.store, "known").source_type, "local");
    let has_baseline = baseline::load("known").unwrap().is_some();
    crate::core::sync_metadata::reindex_from_metadata(&lib.store).unwrap();
    let after = stored(&lib.store,"known");
    let source = &after.source_ref;
    assert_eq!(after.source_type, "local", "source={source:?}, baseline={has_baseline}");
}

#[test]
fn review10_a_replaced_source_does_not_inherit_an_interrupted_folders_identity() {
    let home = legacy_home();
    legacy_database(&home);
    let old = old_library(&home);
    let library = database_moved_in(&home);
    let digest = central_repo::entry_digest(&old.join("skills")).unwrap();
    adoption_moving(&home, json!({
        "rel":"skills", "paths":["skills/", "skills/foo/", "skills/foo/SKILL.md"],
        "digest":digest
    }));
    fs::rename(old.join("skills"), home.tmp.path().join("retained")).unwrap();
    write(&old, "skills/foo/SKILL.md","---\nname: new occupant\n---\n");
    let store = app_state::initialize_cli_store().unwrap();
    assert_ne!(PathBuf::from(stored(&store,"foo").central_path), library.join("skills/foo"));
}

/// Health's "Point at another source", taken while the reindex is put off,
/// as [`review10_keep_local_persists_before_clearing_source_evidence`]
/// (AGY R10-1): the next reindex keeps the source the owner chose.
#[test]
fn review10_agy_a_repoint_while_the_reindex_is_put_off_survives_it() {
    let _parent_home = legacy_home();
    run_probe("legacy::repoint_while_the_reindex_is_put_off_probe");
}

#[test]
#[ignore = "a probe run by review10_agy_a_repoint_while_the_reindex_is_put_off_survives_it"]
fn repoint_while_the_reindex_is_put_off_probe() {
    let Some(root) = std::env::var_os(PROBE_ENV).map(PathBuf::from) else {
        return;
    };
    let lib = review10_deferred_library();
    let up = root.join("up");
    fs::create_dir_all(&up).unwrap();
    git(&up, &["init", "-q", "-b", "main"]);
    commit(&up, "skills/known/SKILL.md", "---\nname: known\n---\nmoved here\n");
    let url = format!("{FAKE_HOST}up");

    crate::commands::skills::set_git_source_internal(
        &lib.store,
        "known",
        &url,
        Some("skills/known"),
        None,
        None,
        true,
        false,
    )
    .unwrap();
    crate::core::sync_metadata::reindex_from_metadata(&lib.store).unwrap();

    let after = stored(&lib.store, "known");
    let kept = after.source_ref.as_deref();
    assert_eq!(kept, Some(url.as_str()), "the reindex took the old source back");
}

// ── Round 11 reviewer assertions (sm-2eo.7 R11) ──

#[cfg(windows)]
#[test]
fn review11_resume_before_wal_intent() {
    let home = legacy_home();
    let old = old_library(&home);
    let (db, wal) = database_with_a_commit_in_its_wal(&home);
    fs::write(database_file(&old, ""), db).unwrap();
    fs::write(database_file(&old, "-wal"), &wal).unwrap();
    let held = refuse_moving(&database_file(&old, ""));
    assert!(app_state::initialize_cli_store().is_err());
    drop(held);
    fs::write(home.tmp.path().join("original.wal"), wal).unwrap();
    fs::write(database_file(&old, "-wal"), review10_other_wal(&home)).unwrap();
    if let Ok(store) = app_state::initialize_cli_store() {
        panic!("opened owner={:?} other={:?}", store.get_setting("legacy_setting"),
            store.get_setting("second_store"));
    }
}

#[test]
fn review11_previous_version_settled_wal() {
    let home = legacy_home();
    let library = database_split_from_its_wal(&home);
    let old = old_library(&home);
    let wal = format!("{}-wal", central_repo::DB_FILE_NAME);
    fs::rename(old.join(&wal), library.join(&wal)).unwrap();
    handoff_stopped_after_the_database_file(&home, json!({
        "moved_db_files": [central_repo::DB_FILE_NAME, wal]
    }));
    fs::rename(library.join(&wal), home.tmp.path().join("original.wal")).unwrap();
    fs::write(library.join(wal), review10_other_wal(&home)).unwrap();
    if let Ok(store) = app_state::initialize_cli_store() {
        panic!("opened owner={:?} other={:?}", store.get_setting("legacy_setting"),
            store.get_setting("second_store"));
    }
}

#[test]
fn review11_empty_marker_key_with_arrived_wal() {
    let home = legacy_home();
    let old = old_library(&home);
    legacy_database(&home);
    let db = database_file(&old, "");
    let store = SkillStore::new(&db).unwrap();
    store.set_setting("proxy_url", "http://proxy.invalid").unwrap();
    drop(store);
    let reader = rusqlite::Connection::open(&db).unwrap();
    reader.query_row("SELECT count(*) FROM sqlite_master", [], |_| Ok(())).unwrap();
    let writer = SkillStore::new(&db).unwrap();
    writer.set_setting("legacy_setting", "in-wal").unwrap();
    let main = fs::read(&db).unwrap();
    let wal = fs::read(database_file(&old, "-wal")).unwrap();
    drop(writer);
    drop(reader);
    let library = home.tmp.path().join("library");
    fs::create_dir_all(&library).unwrap();
    fs::write(database_file(&library, ""), main).unwrap();
    fs::write(database_file(&library, "-wal"), wal).unwrap();
    fs::rename(&old, home.tmp.path().join("original")).unwrap();
    fs::create_dir_all(&old).unwrap();
    let other = home.tmp.path().join("other");
    fs::create_dir_all(&other).unwrap();
    drop(SkillStore::new(&database_file(&other, "")).unwrap());
    fs::copy(other.join(".secret.key"), old.join(".secret.key")).unwrap();
    adoption_begun_by_an_older_version(&library);
    if let Ok(store) = app_state::initialize_cli_store() {
        let proxy = store.get_setting("proxy_url");
        panic!("opened setting={:?}, encrypted proxy readable={}",
            store.get_setting("legacy_setting"),
            proxy.is_ok_and(|v| v.as_deref() == Some("http://proxy.invalid")));
    }
}

#[test]
fn review11_intervening_skill_only_reindex_keeps_preset_edit() {
    use crate::commands::presets::{create_preset_internal, update_preset_internal};
    let lib = review10_deferred_library();
    let preset = create_preset_internal(&lib.store, "original", None, None).unwrap();
    let scenarios = crate::core::sync_metadata::metadata_dir().join("scenarios");
    let aside = lib.tmp.path().join("incoming");
    fs::rename(&scenarios, &aside).unwrap();
    update_preset_internal(&lib.store, &preset.id, "revised", None, None).unwrap();
    let _ = crate::core::sync_metadata::reindex_from_metadata(&lib.store);
    fs::rename(&aside, &scenarios).unwrap();
    crate::core::sync_metadata::reindex_from_metadata(&lib.store).unwrap();
    let presets = lib.store.get_all_scenarios().unwrap();
    let after = presets.into_iter().find(|p| p.id == preset.id).unwrap();
    assert_eq!(after.name, "revised");
}

#[test]
fn review11_adding_one_preset_member_preserves_unread_member() {
    use crate::commands::presets::{create_preset_internal, set_preset_skills_internal};
    let lib = review10_deferred_library();
    add(&lib.store, git_skill("other", TEAM_URL));
    let p = create_preset_internal(&lib.store, "shared", None, None).unwrap();
    let remote_member = crate::core::sync_metadata::metadata_dir()
        .join("scenario-skills")
        .join(&p.id)
        .join("other.json");
    fs::create_dir_all(remote_member.parent().unwrap()).unwrap();
    fs::write(&remote_member, json!({
        "schema_version":1, "scenario_id":p.id, "skill_id":"other", "sort_order":1,
        "tools":{"x":true}
    }).to_string()).unwrap();
    set_preset_skills_internal(&lib.store, &p.id, &["known".into()], true).unwrap();
    crate::core::sync_metadata::reindex_from_metadata(&lib.store).unwrap();
    let members = lib.store.get_skill_ids_for_scenario(&p.id).unwrap();
    assert!(members.contains(&"other".into()),
        "members={members:?}, file={}", remote_member.exists());
}

#[test]
fn review11_recover_keep_local_with_record_in_transit() {
    let lib = review10_deferred_library();
    let meta = crate::core::sync_metadata::metadata_dir().join("skills/known.json");
    let away = lib.tmp.path().join("incoming.json");
    fs::rename(&meta, &away).unwrap();
    crate::core::source_state::note_keeping_local("known").unwrap();
    lib.store.update_skill_after_reinstall(
        "known", "known", None, "local", None, None, None, None, None, None, None, "local_only"
    ).unwrap();
    crate::core::source_state::recover_at_startup(&lib.store);
    fs::rename(&away, &meta).unwrap();
    crate::core::sync_metadata::reindex_from_metadata(&lib.store).unwrap();
    assert_eq!(stored(&lib.store, "known").source_type, "local", "baseline present={}",
        baseline::load("known").unwrap().is_some());
}

#[test]
fn review11_rename_one_tag_preserves_an_unread_tag() {
    let lib = review10_deferred_library();
    lib.store.set_tags_for_skill("known", &["old".into()]).unwrap();
    let path = crate::core::sync_metadata::metadata_dir().join("skills/known.json");
    let mut record: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    record["tags"] = json!(["old", "remote"]);
    fs::write(&path, record.to_string()).unwrap();
    crate::commands::skills::rename_tag_internal(&lib.store, "old", "new").unwrap();
    crate::core::sync_metadata::reindex_from_metadata(&lib.store).unwrap();
    let tags = lib.store.get_tags_map().unwrap().remove("known").unwrap();
    assert!(tags.contains(&"remote".into()), "tags={tags:?}");
}

#[cfg(windows)]
#[test]
fn review11_cleanup_retry_preserves_the_newer_edit() {
    let lib = review10_deferred_library();
    let set = |tag: &str| {
        crate::commands::skills::set_skill_tags_internal(&lib.store, "known", &[tag.into()])
            .unwrap()
    };
    set("first");
    let path = crate::core::sync_metadata::deferred_edits_path();
    let held = refuse_moving(&path);
    let first = crate::core::sync_metadata::reindex_from_metadata(&lib.store);
    assert!(path.is_file());
    drop(held);
    set("latest");
    crate::core::sync_metadata::reindex_from_metadata(&lib.store).unwrap();
    let tags = lib.store.get_tags_map().unwrap().remove("known").unwrap();
    assert_eq!(tags, vec!["latest"], "first={first:?}");
}

#[test]
fn review11_alternate_record_after_first_reindex() {
    let lib = review10_deferred_library();
    let path = crate::core::sync_metadata::metadata_dir().join("skills/known.json");
    fs::rename(&path, path.with_file_name("incoming.json")).unwrap();
    let set = |tag: &str| {
        crate::commands::skills::set_skill_tags_internal(&lib.store, "known", &[tag.into()])
            .unwrap()
    };
    set("deferred");
    crate::core::sync_metadata::reindex_from_metadata(&lib.store).unwrap();
    set("later");
    crate::core::sync_metadata::reindex_from_metadata(&lib.store).unwrap();
}

#[cfg(windows)]
#[test]
fn review11_repoint_below_replaced_junction() {
    let home = legacy_home();
    legacy_database(&home);
    let old = old_library(&home);
    let original = home.tmp.path().join("original");
    let replacement = home.tmp.path().join("replacement");
    fs::create_dir_all(&original).unwrap();
    fs::rename(old.join("skills/foo"), original.join("foo")).unwrap();
    write(&replacement, "foo/SKILL.md", "---\nname: different\n---\n");
    let db = SkillStore::new(&database_file(&old, "")).unwrap();
    let mut foo = stored(&db, "foo");
    let prior_path = old.join("skills/group/foo");
    foo.central_path = prior_path.display().to_string();
    db.upsert_skill(&foo).unwrap();
    drop(db);
    link_folder(&original, &old.join("skills/group"));
    open_the_app();
    let group = home.tmp.path().join("library/skills/group");
    fs::rename(&group, home.tmp.path().join("saved-junction")).unwrap();
    link_folder(&replacement, &group);
    let store = app_state::initialize_cli_store().unwrap();
    let bound = PathBuf::from(stored(&store, "foo").central_path);
    junction::delete(&group).unwrap();
    assert_eq!(bound, prior_path);
}

#[test]
fn review11_v2_list_omitted_the_destination() {
    let home = legacy_home();
    let library = moved_by_an_earlier_version_beside_another(&home, "foo");
    let saved = home.tmp.path().join("saved-original");
    fs::rename(library.join("skills/foo-retained"), saved).unwrap();
    write(&library, "skills/elsewhere/notes.md", "from old library");
    let old = old_library(&home);
    let elsewhere = central_repo::entry_digest(&library.join("skills/elsewhere")).unwrap();
    let receipt = json!({
        "receipt_version":2, "legacy_root":old.display().to_string(),
        "adopted_paths":["skills/elsewhere/","skills/elsewhere/notes.md"],
        "adopted_digests":{"skills/elsewhere":elsewhere}
    });
    fs::write(library.join(".legacy-repoint-from"), receipt.to_string()).unwrap();
    let store = app_state::initialize_cli_store().unwrap();
    assert_eq!(PathBuf::from(stored(&store, "foo").central_path), old.join("skills/foo"));
}

#[test]
fn review11_compound_backup_checks_before_local_commit() {
    let lib = review10_deferred_library();
    let skills = central_repo::skills_dir();
    let remote = lib.tmp.path().join("remote.git");
    let peer = lib.tmp.path().join("peer");
    git(&skills, &["init", "-qb", "main"]);
    let before = commit(&skills, "known/SKILL.md", "---\nname: known\n---\ninitial\n");
    git(&skills, &["clone", "-q", "--bare", ".", remote.to_str().unwrap()]);
    git(&skills, &["remote", "add", "origin", remote.to_str().unwrap()]);
    git(&skills, &["fetch", "-q", "origin"]);
    git(&skills, &["branch", "--set-upstream-to=origin/main", "main"]);
    git(&skills, &["clone", "-q", remote.to_str().unwrap(), peer.to_str().unwrap()]);
    commit(&peer, "incoming.md", "incoming");
    git(&peer, &["push", "-q", "origin", "main"]);
    write(&skills, "local-notes.md", "local");
    fs::write(central_repo::base_dir().join(".legacy-repoint-from"), "pending").unwrap();
    let err = crate::core::sync_metadata::with_repo_lock("fixture sync", || {
        crate::commands::git_backup::run_sync_blocking(&lib.store, &skills, "owner changes")
    }).err().expect("expected adoption refusal");
    assert!(err.to_string().contains("old library"), "{err:#}");
    assert_eq!(git(&skills, &["rev-parse", "HEAD"]), before);
}

#[test]
fn review11_preset_delete_uses_actual_record_filename() {
    use crate::commands::presets::{create_preset_internal, delete_preset_internal};
    let lib = review10_deferred_library();
    let preset = create_preset_internal(&lib.store, "original", None, None).unwrap();
    let scenarios = crate::core::sync_metadata::metadata_dir().join("scenarios");
    let path = scenarios.join(format!("{}.json", preset.id));
    let alternate = scenarios.join("incoming.json");
    fs::rename(&path, &alternate).unwrap();
    delete_preset_internal(&lib.store, &preset.id).unwrap();
    crate::core::sync_metadata::reindex_from_metadata(&lib.store).unwrap();
    crate::core::sync_metadata::reindex_from_metadata(&lib.store).unwrap();
    let presets = lib.store.get_all_scenarios().unwrap();
    let resurrected = presets.into_iter().any(|p| p.id == preset.id);
    assert!(!resurrected, "resurrected, alternate file present={}", alternate.exists());
}

#[cfg(windows)]
#[test]
fn review11_failed_rename_remembers_original_folder() {
    let home = legacy_home();
    legacy_database(&home);
    let old = old_library(&home);
    let held = refuse_moving(&old.join("skills"));
    open_the_app();
    assert!(home.legacy_skill().is_file());
    drop(held);
    fs::rename(old.join("skills"), home.tmp.path().join("original")).unwrap();
    write(&old, "skills/foo/SKILL.md", "---\nname: different\n---\n");
    let store = app_state::initialize_cli_store().unwrap();
    assert_eq!(PathBuf::from(stored(&store, "foo").central_path), old.join("skills/foo"));
}

#[cfg(windows)]
#[test]
fn review11_record_with_uppercase_extension_keeps_its_path() {
    let home = legacy_home();
    legacy_database(&home);
    let library = home.tmp.path().join("library");
    let incoming = incoming_sync_record(&home);
    let mut data: Value = serde_json::from_slice(&fs::read(&incoming).unwrap()).unwrap();
    data["skill_id"] = json!("foo");
    let path = incoming.with_file_name("FOO.JSON");
    fs::rename(incoming, &path).unwrap();
    fs::write(&path, data.to_string()).unwrap();
    adoption_begun_by_an_older_version(&library);
    let _ = app_state::initialize_cli_store();
    let after: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(after["path"], data["path"]);
}

#[test]
fn review11_adoption_before_first_inventory_part_arrives() {
    let home = legacy_home();
    legacy_database(&home);
    let library = home.tmp.path().join("library");
    let _ = incoming_sync_record(&home);
    let metadata = library.join("skills/.skills-manager");
    let saved = home.tmp.path().join("incoming");
    fs::rename(&metadata, &saved).unwrap();
    fs::create_dir_all(&metadata).unwrap();
    adoption_begun_by_an_older_version(&library);
    let first = app_state::initialize_cli_store();
    drop(first);
    let pending = central_repo::skills_awaiting_sync_records().contains("foo");
    // Deliver only what the other device sent, just as separate file sync does.
    for name in ["schema.json", "skills", "scenarios"] {
        if metadata.join(name).exists() {
            let from = saved.join(name);
            if from.is_dir() {
                for entry in fs::read_dir(from).unwrap() {
                    let entry = entry.unwrap();
                    fs::copy(entry.path(), metadata.join(name).join(entry.file_name())).unwrap();
                }
            } else {
                fs::copy(from, metadata.join(name)).unwrap();
            }
        } else {
            fs::rename(saved.join(name), metadata.join(name)).unwrap();
        }
    }
    let store = app_state::initialize_cli_store().unwrap();
    assert!(store.get_skill_by_id("foo").unwrap().is_some(), "pending at first start={pending}");
}

#[test]
fn review11_key_matches_but_wal_is_still_away() {
    let home = legacy_home();
    let old = old_library(&home);
    let db = database_file(&old, "");
    legacy_database(&home);
    let store = SkillStore::new(&db).unwrap();
    store.set_setting("proxy_url", "http://proxy.invalid").unwrap();
    drop(store);
    let reader = rusqlite::Connection::open(&db).unwrap();
    reader.query_row("SELECT count(*) FROM sqlite_master", [], |_| Ok(())).unwrap();
    let writer = SkillStore::new(&db).unwrap();
    writer.set_setting("legacy_setting", "latest-in-wal").unwrap();
    let main = fs::read(&db).unwrap();
    let wal = fs::read(database_file(&old, "-wal")).unwrap();
    drop(writer);
    drop(reader);
    let library = home.tmp.path().join("library");
    fs::create_dir_all(&library).unwrap();
    fs::write(database_file(&library, ""), main).unwrap();
    let away = home.tmp.path().join("original");
    fs::rename(&old, &away).unwrap();
    fs::write(database_file(&away, "-wal"), wal).unwrap();
    fs::create_dir_all(&old).unwrap();
    fs::copy(away.join(".secret.key"), old.join(".secret.key")).unwrap();
    adoption_begun_by_an_older_version(&library);
    assert!(
        app_state::initialize_cli_store().is_err(),
        "an empty record accounted for the database here; WAL still away={}",
        database_file(&away, "-wal").is_file()
    );
    assert!(!database_file(&library, "-wal").exists());
}

/// [`review10_settled_wal_stays_identified_until_the_database_opens`] on any
/// platform: this version's record of a handoff stopped after the database
/// file and its WAL moved, before the key did. Another database's WAL in
/// place of the one that moved is refused; the one that moved, put back,
/// opens (sm-2eo.7 R11-17).
#[test]
fn review11_portable_settled_wal_stays_identified_until_the_database_opens() {
    let home = legacy_home();
    let library = database_split_from_its_wal(&home);
    let old = old_library(&home);
    let wal = format!("{}-wal", central_repo::DB_FILE_NAME);
    let key = central_repo::SECRET_KEY_FILE_NAME;
    let digest = |path: &Path| central_repo::entry_digest(path).unwrap();
    let digests = json!({
        central_repo::DB_FILE_NAME: digest(&database_file(&library, "")),
        wal.as_str(): digest(&old.join(&wal)),
        key: digest(&old.join(key)),
    });
    fs::rename(old.join(&wal), library.join(&wal)).unwrap();
    handoff_stopped_after_the_database_file(&home, json!({
        "receipt_version": 3,
        "moved_db_files": [central_repo::DB_FILE_NAME, wal],
        "expected_db_digests": digests,
    }));
    let original = home.tmp.path().join("original.wal");
    fs::rename(library.join(&wal), &original).unwrap();
    fs::write(library.join(&wal), review10_other_wal(&home)).unwrap();

    assert!(
        app_state::initialize_cli_store().is_err(),
        "the database opened with another database's WAL"
    );
    fs::remove_file(library.join(&wal)).unwrap();
    fs::rename(&original, library.join(&wal)).unwrap();
    let store = app_state::initialize_cli_store().unwrap();
    assert_eq!(store.get_setting("legacy_setting").unwrap().as_deref(), Some("kept"));
}

/// A link that deploys one skill, pointed by hand at another folder of the
/// old library: the skill's content hash proves nothing of that folder,
/// whatever it holds (sm-2eo.7 AGY R11-6).
#[cfg(windows)]
#[test]
fn review11_agy_a_deployed_hash_proves_only_its_own_skills_folder() {
    use crate::core::skill_store::SkillTargetRecord;
    let home = legacy_home();
    legacy_database(&home);
    let old = old_library(&home);
    write(&old, "skills/bar/SKILL.md", "---\nname: bar\n---\n");
    let store = SkillStore::new(&database_file(&old, "")).unwrap();
    let mut foo = stored(&store, "foo");
    let foo_dir = old.join("skills/foo");
    foo.content_hash = Some(crate::core::content_hash::hash_directory(&foo_dir).unwrap());
    store.upsert_skill(&foo).unwrap();
    let deployed = home.tmp.path().join("deployed");
    link_folder(&old.join("skills/bar"), &deployed);
    store.insert_target(&SkillTargetRecord {
        id: "deployment".into(), skill_id: "foo".into(), tool: "cursor".into(),
        target_path: deployed.display().to_string(), mode: "symlink".into(),
        status: "ok".into(), synced_at: None, last_error: None,
        source_hash: foo.content_hash.clone(),
    }).unwrap();
    drop(store);
    open_the_app();
    // What is now where bar moved holds foo's content, not what bar held.
    let bar_here = home.tmp.path().join("library/skills/bar");
    fs::remove_dir_all(&bar_here).unwrap();
    write(&bar_here, "SKILL.md", "---\nname: foo\n---\n");

    let _store = app_state::initialize_cli_store().unwrap();
    let resolved = fs::read_link(&deployed).unwrap();
    fs::remove_dir(&deployed).unwrap();
    let resolved = dunce::simplified(&resolved).to_path_buf();
    assert_eq!(resolved, old.join("skills/bar"), "the link followed foo's hash elsewhere");
}

/// The preset tool toggle, made while the reindex is put off, survives it
/// (sm-2eo.7 AGY R11-5).
#[test]
fn review11_agy_a_tool_toggle_while_the_reindex_is_put_off_survives_it() {
    use crate::commands::presets::{create_preset_internal, set_preset_skills_internal};
    let lib = review10_deferred_library();
    let preset = create_preset_internal(&lib.store, "shared", None, None).unwrap();
    set_preset_skills_internal(&lib.store, &preset.id, &["known".into()], true).unwrap();
    lib.store.set_scenario_skill_tool_enabled(&preset.id, "known", "cursor", true).unwrap();
    crate::core::sync_metadata::with_repo_lock("fixture", || {
        crate::core::sync_metadata::write_all_from_db_unlocked(&lib.store)
    })
    .unwrap();

    let toggle = crate::commands::sync::record_skill_tool_toggle;
    toggle(&lib.store, &preset.id, "known", "cursor", false).unwrap();
    crate::core::sync_metadata::reindex_from_metadata(&lib.store).unwrap();

    let tools = lib.store.get_scenario_skill_tool_toggles(&preset.id, "known").unwrap();
    let cursor = tools.iter().find(|tool| tool.tool == "cursor").map(|tool| tool.enabled);
    assert_eq!(cursor, Some(false), "tools={tools:?}");
}

// ── Round 12 reviewer assertions (sm-2eo.7 R12) ──

#[test]
fn review12_v2_pending_wal_requires_family_evidence() {
    let home = legacy_home();
    let _library = database_split_from_its_wal(&home);
    handoff_stopped_after_the_database_file(&home, json!({"receipt_version": 2}));
    let pending = database_file(&old_library(&home), "-wal");
    fs::rename(&pending, home.tmp.path().join("original.wal")).unwrap();
    fs::write(&pending, review10_other_wal(&home)).unwrap();

    if let Ok(store) = app_state::initialize_cli_store() {
        panic!("opened owner={:?}, other={:?}",
            store.get_setting("legacy_setting"), store.get_setting("second_store"));
    }
}

#[test]
fn review12_key_and_an_ordinary_file_do_not_account_for_the_wal() {
    let home = legacy_home();
    legacy_database(&home);
    let old = old_library(&home);
    let db = database_file(&old, "");
    let store = SkillStore::new(&db).unwrap();
    store.set_setting("proxy_url", "http://proxy.invalid").unwrap();
    drop(store);
    let reader = rusqlite::Connection::open(&db).unwrap();
    reader.query_row("SELECT count(*) FROM sqlite_master", [], |_| Ok(())).unwrap();
    let writer = SkillStore::new(&db).unwrap();
    writer.set_setting("legacy_setting", "latest-in-wal").unwrap();
    let main = fs::read(&db).unwrap();
    let wal = fs::read(database_file(&old, "-wal")).unwrap();
    drop(writer);
    drop(reader);

    let library = home.tmp.path().join("library");
    fs::create_dir_all(&library).unwrap();
    fs::write(database_file(&library, ""), main).unwrap();
    let saved = home.tmp.path().join("original");
    fs::rename(&old, &saved).unwrap();
    fs::write(database_file(&saved, "-wal"), wal).unwrap();
    fs::create_dir_all(&old).unwrap();
    fs::copy(saved.join(".secret.key"), old.join(".secret.key")).unwrap();
    write(&old, "notes.txt", "restoring this folder");
    adoption_begun_by_an_older_version(&library);

    assert!(
        app_state::initialize_cli_store().is_err(),
        "opened a revision an empty record cannot account for"
    );
    assert!(!database_file(&library, "-wal").exists());
}

#[test]
fn review12_v3_unbound_members_refuse_without_consuming_the_family() {
    let home = legacy_home();
    let library = database_split_from_its_wal(&home);
    let old = old_library(&home);
    let main_path = database_file(&library, "");
    let wal_path = database_file(&old, "-wal");
    let main = fs::read(&main_path).unwrap();
    let wal = fs::read(&wal_path).unwrap();
    let key = fs::read(old.join(".secret.key")).unwrap();
    handoff_stopped_after_the_database_file(&home, json!({
        "receipt_version": 3,
        "expected_db_digests": {
            central_repo::DB_FILE_NAME: central_repo::entry_digest(&main_path).unwrap()
        }
    }));

    for _ in 0..2 {
        let failure = app_state::initialize_cli_store().err().expect("unverified WAL was opened");
        let message = format!("{failure:#}");
        assert!(message.contains("does not say what each"), "{message}");
        assert_eq!(fs::read(&main_path).unwrap(), main);
        assert_eq!(fs::read(&wal_path).unwrap(), wal);
        assert_eq!(fs::read(old.join(".secret.key")).unwrap(), key);
        assert!(library.join(".legacy-adoption-pending").is_file());
    }
}

#[test]
fn review12_fork_only_before_inventory_delivery_keeps_the_adopted_row() {
    let home = legacy_home();
    legacy_database(&home);
    let library = home.tmp.path().join("library");
    let _incoming = incoming_sync_record(&home);
    let metadata = library.join("skills/.skills-manager");
    let saved = home.tmp.path().join("incoming");
    fs::rename(&metadata, &saved).unwrap();
    write(&metadata, "fork-example.json", "{}");
    adoption_begun_by_an_older_version(&library);
    drop(app_state::initialize_cli_store().unwrap());
    for name in ["schema.json", "skills", "scenarios"] {
        let to = metadata.join(name);
        let from = saved.join(name);
        if !to.exists() {
            fs::rename(&from, &to).unwrap();
        } else if from.is_dir() {
            for entry in fs::read_dir(&from).unwrap() {
                let entry = entry.unwrap();
                fs::copy(entry.path(), to.join(entry.file_name())).unwrap();
            }
        } else {
            fs::copy(&from, &to).unwrap();
        }
    }
    let store = app_state::initialize_cli_store().unwrap();
    assert!(store.get_skill_by_id("foo").unwrap().is_some(),
        "the adopted skill directory remains but its row is gone");
}

#[test]
fn review12_keep_local_with_record_in_transit_on_regular_restart() {
    let lib = review10_deferred_library();
    crate::core::sync_metadata::reindex_from_metadata(&lib.store).unwrap();
    assert!(!crate::core::reindex_guard::is_reindex_deferred());
    let record = crate::core::sync_metadata::metadata_dir().join("skills/known.json");
    let away = lib.tmp.path().join("incoming.json");
    fs::rename(&record, &away).unwrap();
    crate::core::source_state::note_keeping_local("known").unwrap();
    lib.store.update_skill_after_reinstall(
        "known", "known", None, "local", None, None, None, None, None, None, None, "local_only"
    ).unwrap();

    crate::core::source_state::recover_at_startup(&lib.store);
    fs::rename(&away, &record).unwrap();
    crate::core::sync_metadata::reindex_from_metadata(&lib.store).unwrap();
    assert_eq!(stored(&lib.store, "known").source_type, "local",
        "baseline present={}", baseline::load("known").unwrap().is_some());
}

#[cfg(windows)]
#[test]
fn review12_journal_write_failure_keeps_recovery_baseline() {
    let lib = review10_deferred_library();
    let record = crate::core::sync_metadata::metadata_dir().join("skills/known.json");
    fs::rename(&record, lib.tmp.path().join("in-transit.json")).unwrap();
    crate::core::source_state::note_keeping_local("known").unwrap();
    lib.store.update_skill_after_reinstall(
        "known", "known", None, "local", None, None, None, None, None, None, None, "local_only"
    ).unwrap();
    assert!(baseline::load("known").unwrap().is_some());
    let path = crate::core::sync_metadata::deferred_edits_path();
    fs::write(&path, r#"{"schema_version":1}"#).unwrap();
    let held = refuse_moving(&path);

    crate::core::source_state::recover_at_startup(&lib.store);
    drop(held);
    assert!(baseline::load("known").unwrap().is_some(),
        "an unsuccessful journal replacement consumed the recovery baseline");
}

#[test]
fn review12_reused_tag_name_survives_eager_write_and_replay() {
    use crate::commands::skills::rename_tag_internal;
    let lib = review10_deferred_library();
    lib.store.set_tags_for_skill("known", &["a".into(), "z".into()]).unwrap();
    let path = crate::core::sync_metadata::metadata_dir().join("skills/known.json");
    let mut record: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    record["tags"] = json!(["a", "remote", "z"]);
    fs::write(&path, record.to_string()).unwrap();

    rename_tag_internal(&lib.store, "a", "b").unwrap();
    rename_tag_internal(&lib.store, "z", "a").unwrap();
    crate::core::sync_metadata::reindex_from_metadata(&lib.store).unwrap();
    let tags = lib.store.get_tags_map().unwrap().remove("known").unwrap();
    assert_eq!(tags, vec!["a", "b", "remote"]);
}

/// A journal an earlier version kept, whole tags and members with no
/// version of its own: this version cannot tell from it what the owner did,
/// refuses the reindex, and leaves the journal as it is for the owner
/// (sm-2eo.7 R14).
#[test]
fn review12_previous_journal_survives_rewrite_and_replay() {
    use crate::commands::presets::create_preset_internal;
    let lib = review10_deferred_library();
    let preset = create_preset_internal(&lib.store, "existing", None, None).unwrap();
    lib.store.set_tags_for_skill("known", &["saved".into()]).unwrap();
    lib.store.add_skill_to_scenario(&preset.id, "known").unwrap();
    let path = crate::core::sync_metadata::deferred_edits_path();
    let journal = json!({
        "skill_tags": {"known": ["saved"]},
        "preset_members": {preset.id.as_str(): [{
            "schema_version":1, "scenario_id":preset.id, "skill_id":"known",
            "sort_order":0, "tools":{"cursor":true}
        }]}
    });
    fs::write(&path, journal.to_string()).unwrap();

    let reindexed = crate::core::sync_metadata::reindex_from_metadata(&lib.store);

    assert!(reindexed.is_err(), "an earlier version's journal was read");
    assert_eq!(fs::read_to_string(&path).unwrap(), journal.to_string());
}

#[test]
fn review12_partial_settlement_protects_unread_presets_on_next_edit() {
    use crate::commands::presets::{create_preset_internal, update_preset_internal};
    let lib = review10_deferred_library();
    let preset = create_preset_internal(&lib.store, "original", None, None).unwrap();
    let scenarios = crate::core::sync_metadata::metadata_dir().join("scenarios");
    let saved = lib.tmp.path().join("in-transit");
    fs::rename(&scenarios, &saved).unwrap();
    update_preset_internal(&lib.store, &preset.id, "first", None, None).unwrap();
    crate::core::sync_metadata::reindex_from_metadata(&lib.store).unwrap();
    assert!(crate::core::sync_metadata::deferred_edits_path().is_file());
    fs::rename(&saved, &scenarios).unwrap();
    let incoming = scenarios.join("from-another-device.json");
    let new_preset = json!({
        "schema_version":1, "scenario_id":"incoming", "name":"Shared",
        "description":null, "icon":null, "sort_order":1
    });
    fs::write(&incoming, new_preset.to_string()).unwrap();

    update_preset_internal(&lib.store, &preset.id, "second", None, None).unwrap();
    crate::core::sync_metadata::reindex_from_metadata(&lib.store).unwrap();
    let kept = lib.store.get_all_scenarios().unwrap();
    assert!(kept.iter().any(|p| p.id == "incoming"), "file present={}", incoming.exists());
}

#[test]
fn review12_deleting_preset_preserves_other_presets_embedded_membership() {
    use crate::commands::presets::{create_preset_internal, delete_preset_internal,
        set_preset_skills_internal};
    let lib = review10_deferred_library();
    let removed = create_preset_internal(&lib.store, "removed", None, None).unwrap();
    let kept = create_preset_internal(&lib.store, "kept", None, None).unwrap();
    set_preset_skills_internal(&lib.store, &kept.id, &["known".into()], true).unwrap();
    crate::core::sync_metadata::reindex_from_metadata(&lib.store).unwrap();
    let root = crate::core::sync_metadata::metadata_dir().join("scenario-skills");
    let saved = root.join(&removed.id).join("alternate.json");
    fs::create_dir_all(saved.parent().unwrap()).unwrap();
    fs::rename(root.join(&kept.id).join("known.json"), &saved).unwrap();
    crate::core::reindex_guard::record_reindex_deferred("incoming preset metadata");

    delete_preset_internal(&lib.store, &removed.id).unwrap();
    crate::core::sync_metadata::reindex_from_metadata(&lib.store).unwrap();
    let members = lib.store.get_skill_ids_for_scenario(&kept.id).unwrap();
    assert_eq!(members, vec!["known"], "file present={}", saved.exists());
}

#[test]
fn review12_full_write_after_uppercase_alternate_keeps_reindexable_inventory() {
    use crate::commands::presets::create_preset_internal;
    let lib = review10_deferred_library();
    let path = crate::core::sync_metadata::metadata_dir().join("skills/known.json");
    fs::rename(&path, path.with_file_name("incoming.JSON")).unwrap();
    crate::core::sync_metadata::reindex_from_metadata(&lib.store).unwrap();
    create_preset_internal(&lib.store, "second edit", None, None).unwrap();

    let result = crate::core::sync_metadata::reindex_from_metadata(&lib.store);
    assert!(result.is_ok(), "next reindex failed: {result:?}");
}

#[test]
fn review12_remove_add_toggle_and_set_tag_keep_new_intent() {
    use crate::commands::presets::{create_preset_internal, set_preset_skills_internal};
    use crate::commands::skills::{rename_tag_internal, set_skill_tags_internal};
    use crate::commands::sync::record_skill_tool_toggle;
    let lib = review10_deferred_library();
    let preset = create_preset_internal(&lib.store, "local", None, None).unwrap();
    let set_member = |present| {
        set_preset_skills_internal(&lib.store, &preset.id, &["known".into()], present).unwrap();
    };
    set_member(true);
    record_skill_tool_toggle(&lib.store, &preset.id, "known", "cursor", false).unwrap();
    set_member(false);
    set_member(true);
    record_skill_tool_toggle(&lib.store, &preset.id, "known", "cursor", true).unwrap();
    set_skill_tags_internal(&lib.store, "known", &["before".into()]).unwrap();
    rename_tag_internal(&lib.store, "before", "middle").unwrap();
    set_skill_tags_internal(&lib.store, "known", &["after".into()]).unwrap();

    crate::core::sync_metadata::reindex_from_metadata(&lib.store).unwrap();
    let tools = lib.store.get_scenario_skill_tool_toggles(&preset.id, "known").unwrap();
    assert!(tools.iter().any(|t| t.tool == "cursor" && t.enabled));
    let tags = lib.store.get_tags_map().unwrap().remove("known").unwrap();
    assert_eq!(tags, vec!["after"]);
}

#[test]
fn review12_toggling_one_member_preserves_another_members_file() {
    use crate::commands::presets::{create_preset_internal, set_preset_skills_internal};
    use crate::commands::sync::record_skill_tool_toggle;
    let lib = review10_deferred_library();
    add(&lib.store, git_skill("other", TEAM_URL));
    let preset = create_preset_internal(&lib.store, "shared", None, None).unwrap();
    set_preset_skills_internal(&lib.store, &preset.id, &["known".into()], true).unwrap();
    let root = crate::core::sync_metadata::metadata_dir()
        .join("scenario-skills")
        .join(&preset.id);
    let path = root.join("known.json");
    let incoming = json!({"schema_version":1, "scenario_id":preset.id,
        "skill_id":"other", "sort_order":2, "tools":{"cursor":true}});
    fs::write(&path, incoming.to_string()).unwrap();

    record_skill_tool_toggle(&lib.store, &preset.id, "known", "cursor", false).unwrap();
    let on_disk: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    crate::core::sync_metadata::reindex_from_metadata(&lib.store).unwrap();
    crate::core::sync_metadata::reindex_from_metadata(&lib.store).unwrap();
    let members = lib.store.get_skill_ids_for_scenario(&preset.id).unwrap();
    let tools = lib.store.get_scenario_skill_tool_toggles(&preset.id, "other").unwrap();
    let cursor_on = tools.iter().any(|t| t.tool == "cursor" && t.enabled);
    assert!(members.contains(&"other".into()) && cursor_on,
        "after edit={on_disk}, after two reindexes={members:?} {tools:?}");
}

#[cfg(windows)]
#[test]
fn review12_verified_wal_restoration_resumes_the_fresh_handoff() {
    let home = legacy_home();
    let old = old_library(&home);
    let (main, wal) = database_with_a_commit_in_its_wal(&home);
    fs::write(database_file(&old, ""), main).unwrap();
    fs::write(database_file(&old, "-wal"), &wal).unwrap();
    let held = refuse_moving(&database_file(&old, ""));
    assert!(app_state::initialize_cli_store().is_err());
    drop(held);
    fs::write(database_file(&old, "-wal"), review10_other_wal(&home)).unwrap();
    assert!(app_state::initialize_cli_store().is_err());
    fs::write(database_file(&old, "-wal"), &wal).unwrap();
    let store = app_state::initialize_cli_store().unwrap();
    assert_eq!(store.get_setting("legacy_setting").unwrap().as_deref(), Some("kept"));
}

#[test]
fn review12_normal_preset_delete_removes_the_uppercase_alternate_it_read() {
    use crate::commands::presets::{create_preset_internal, delete_preset_internal};
    let lib = review10_deferred_library();
    let preset = create_preset_internal(&lib.store, "temporary", None, None).unwrap();
    let records = crate::core::sync_metadata::metadata_dir().join("scenarios");
    let alternate = records.join("incoming.JSON");
    fs::rename(records.join(format!("{}.json", preset.id)), &alternate).unwrap();
    crate::core::sync_metadata::reindex_from_metadata(&lib.store).unwrap();

    delete_preset_internal(&lib.store, &preset.id).unwrap();
    crate::core::sync_metadata::reindex_from_metadata(&lib.store).unwrap();
    let presets = lib.store.get_all_scenarios().unwrap();
    assert!(!presets.iter().any(|p| p.id == preset.id), "file present={}", alternate.exists());
}

#[test]
fn review12_previously_converted_listing_does_not_expand_name_proof() {
    let home = legacy_home();
    let library = moved_by_an_earlier_version_beside_another(&home, "foo");
    fs::rename(library.join("skills/foo-retained"), home.tmp.path().join("saved-foo")).unwrap();
    write(&library, "skills/elsewhere/notes.md", "from old library");
    let old = old_library(&home);
    let digest = central_repo::entry_digest(&library.join("skills/elsewhere")).unwrap();
    // The prior tip's serialized result for the v2 list used by review11_v2_list_omitted.
    let receipt = json!({
        "receipt_version":3, "legacy_root":old.display().to_string(),
        "adopted_paths":["skills/elsewhere/"], "adopted_digests":{"skills/elsewhere":digest},
        "historical_unlisted_reconcile":true
    });
    fs::write(library.join(".legacy-repoint-from"), receipt.to_string()).unwrap();
    let store = app_state::initialize_cli_store().unwrap();
    assert_eq!(PathBuf::from(stored(&store, "foo").central_path), old.join("skills/foo"));
}

/// A handoff a listing record stopped after the database file moved, whose
/// WAL and key it kept nothing of, refuses, and so it does with the database
/// file put back beside them in the old library: the record cannot tell them
/// from another database's. Once the owner has also removed the record, as
/// the refusal says, the database moves in as one (sm-2eo.7 R12-14, R14).
#[test]
fn review12_reuniting_unbound_family_at_source_recovers_cleanly() {
    let home = legacy_home();
    let library = database_split_from_its_wal(&home);
    let old = old_library(&home);
    let moved = database_file(&library, "");
    let digest = central_repo::entry_digest(&moved).unwrap();
    let digests = json!({ central_repo::DB_FILE_NAME: digest });
    handoff_stopped_after_the_database_file(&home, json!({ "expected_db_digests": digests }));
    let pending = library.join(".legacy-adoption-pending");
    let refused = app_state::initialize_cli_store().err().expect("an unbound WAL opened");
    assert!(format!("{refused:#}").contains("does not say what each"), "{refused:#}");

    fs::rename(&moved, database_file(&old, "")).unwrap();
    let refused = app_state::initialize_cli_store().err().expect("an unbound record was taken");
    assert!(format!("{refused:#}").contains("does not say what each"), "{refused:#}");
    assert!(pending.is_file());

    fs::remove_file(&pending).unwrap();
    let store = app_state::initialize_cli_store().unwrap();
    assert_eq!(store.get_setting("legacy_setting").unwrap().as_deref(), Some("kept"));
    assert!(!pending.exists());
}

/// Two updates fetched one after the other while the reindex is put off: the
/// record the first moved on is moved on by the second too, and the reindex
/// keeps where the second left it (sm-2eo.7 AGY R12-2).
#[test]
fn review12_agy_two_sequential_fetched_updates_while_deferred_keep_second_update() {
    use crate::core::sync_metadata::{with_repo_lock, write_skill_edit_unlocked, SkillEdit};
    let lib = review10_deferred_library();
    let fetch_moving_to = |branch: &str| {
        let before = stored(&lib.store, "known");
        let after = SkillRecord { source_branch: Some(branch.into()), ..before.clone() };
        lib.store.upsert_skill(&after).unwrap();
        let edit = SkillEdit::FetchedUpdate { before: &before };
        with_repo_lock("fetched update", || {
            write_skill_edit_unlocked(&lib.store, "known", edit)
        })
        .unwrap();
    };
    fetch_moving_to("first");
    fetch_moving_to("second");

    let record = crate::core::sync_metadata::metadata_dir().join("skills/known.json");
    let on_disk: Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
    crate::core::sync_metadata::reindex_from_metadata(&lib.store).unwrap();
    let kept = stored(&lib.store, "known").source_branch;
    assert_eq!(kept.as_deref(), Some("second"), "record after the updates: {on_disk}");
}

/// A tag deleted, then another renamed to the name it had, while the reindex
/// is put off: the record the edits were laid on at once is not laid with
/// them again, and the renamed tag stays (sm-2eo.7 AGY R12-1).
#[test]
fn review12_agy_delete_then_rename_to_deleted_tag_survives_deferred_reindex() {
    use crate::commands::skills::{delete_tag_internal, rename_tag_internal};
    let lib = review10_deferred_library();
    lib.store.set_tags_for_skill("known", &["x".into(), "y".into()]).unwrap();
    let path = crate::core::sync_metadata::metadata_dir().join("skills/known.json");
    let mut record: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    record["tags"] = json!(["x", "y"]);
    fs::write(&path, record.to_string()).unwrap();

    delete_tag_internal(&lib.store, "x").unwrap();
    rename_tag_internal(&lib.store, "y", "x").unwrap();
    crate::core::sync_metadata::reindex_from_metadata(&lib.store).unwrap();
    let tags = lib.store.get_tags_map().unwrap().remove("known").unwrap_or_default();
    assert_eq!(tags, vec!["x"]);
}

/// After a failed reindex, a full metadata write updates a skill's record in
/// the file it is kept in, `incoming.JSON`, and makes no second file beside
/// it (sm-2eo.7 AGY R12-3).
#[test]
fn review12_agy_full_write_under_reindex_failed_updates_alternate_file_in_place() {
    let lib = library();
    add(&lib.store, git_skill("known", TEAM_URL));
    crate::core::sync_metadata::write_all_from_db(&lib.store).unwrap();
    let skills = crate::core::sync_metadata::metadata_dir().join("skills");
    let alternate = skills.join("incoming.JSON");
    fs::rename(skills.join("known.json"), &alternate).unwrap();
    let failed: anyhow::Result<()> = Err(anyhow::anyhow!("a reindex that failed"));
    crate::core::reindex_guard::record_reindex_outcome(&failed);

    lib.store.set_tags_for_skill("known", &["after".into()]).unwrap();
    crate::core::sync_metadata::write_all_from_db(&lib.store).unwrap();
    let names: Vec<String> = fs::read_dir(&skills)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, vec!["incoming.JSON"]);
    let record: Value = serde_json::from_slice(&fs::read(&alternate).unwrap()).unwrap();
    assert_eq!(record["tags"], json!(["after"]));
}

fn change_tags_in_both_records(lib: &Library) -> (PathBuf, Value) {
    lib.store.set_tags_for_skill("known", &["x".into(), "y".into()]).unwrap();
    let file = crate::core::sync_metadata::metadata_dir().join("skills/known.json");
    let mut original: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    original["tags"] = json!(["x", "y"]);
    fs::write(&file, original.to_string()).unwrap();
    (file, original)
}

fn reuse_deleted_tag(lib: &Library) {
    use crate::commands::skills::{delete_tag_internal, rename_tag_internal};
    delete_tag_internal(&lib.store, "x").unwrap();
    rename_tag_internal(&lib.store, "y", "x").unwrap();
}

#[test]
fn review13_file_at_recorded_folder_is_not_wal_evidence() {
    let home = legacy_home();
    legacy_database(&home);
    let old = old_library(&home);
    let db = database_file(&old, "");
    let store = SkillStore::new(&db).unwrap();
    store.set_setting("proxy_url", "http://proxy.invalid").unwrap();
    drop(store);
    let reader = rusqlite::Connection::open(&db).unwrap();
    reader.query_row("SELECT count(*) FROM sqlite_master", [], |_| Ok(())).unwrap();
    let writer = SkillStore::new(&db).unwrap();
    writer.set_setting("legacy_setting", "latest-in-wal").unwrap();
    let main = fs::read(&db).unwrap();
    let wal = fs::read(database_file(&old, "-wal")).unwrap();
    drop(writer);
    drop(reader);

    let library = home.tmp.path().join("library");
    fs::create_dir_all(&library).unwrap();
    fs::write(database_file(&library, ""), main).unwrap();
    let saved = home.tmp.path().join("original");
    fs::rename(&old, &saved).unwrap();
    fs::write(database_file(&saved, "-wal"), wal).unwrap();
    fs::create_dir_all(&old).unwrap();
    fs::copy(saved.join(".secret.key"), old.join(".secret.key")).unwrap();
    write(&old, "skills/foo", "restore inventory placeholder");
    adoption_begun_by_an_older_version(&library);

    assert!(
        app_state::initialize_cli_store().is_err(),
        "opened a revision an empty record cannot account for"
    );
    assert!(!database_file(&library, "-wal").exists());
}

#[test]
fn review13_listed_plan_before_first_rename_needs_independent_wal_evidence() {
    let home = legacy_home();
    let library = database_split_from_its_wal(&home);
    let old = old_library(&home);
    let db = central_repo::DB_FILE_NAME;
    fs::rename(database_file(&library, ""), database_file(&old, "")).unwrap();
    let main_digest = central_repo::entry_digest(&old.join(db)).unwrap();
    handoff_stopped_after_the_database_file(&home, json!({
        "moved_db_files": [],
        "in_flight_db_file": {"name": db, "digest": main_digest}
    }));
    let wal = database_file(&old, "-wal");
    fs::rename(&wal, home.tmp.path().join("owner.wal")).unwrap();
    fs::write(&wal, review10_other_wal(&home)).unwrap();
    if let Ok(store) = app_state::initialize_cli_store() {
        panic!("opened owner={:?}, second={:?}",
            store.get_setting("legacy_setting"), store.get_setting("second_store"));
    }
}

#[test]
fn review13_all_undigested_listing_still_restricts_name_proof() {
    let home = legacy_home();
    let library = moved_by_an_earlier_version_beside_another(&home, "foo");
    fs::rename(library.join("skills/foo-retained"), home.tmp.path().join("original")).unwrap();
    let old = old_library(&home);
    // Previously saved by 932aa98 for a v2 ["skills/unrelated"] list with no digests.
    let kept = json!({"receipt_version":3, "legacy_root":old.display().to_string(),
        "adopted_paths":[], "adopted_digests":{}, "historical_unlisted_reconcile":true});
    fs::write(library.join(".legacy-repoint-from"), kept.to_string()).unwrap();
    let store = app_state::initialize_cli_store().unwrap();
    assert_eq!(PathBuf::from(stored(&store, "foo").central_path), old.join("skills/foo"));
}

#[test]
fn review13_in_session_reconciliation_preserves_awaiting_path() {
    let home = legacy_home();
    legacy_database(&home);
    let library = home.tmp.path().join("library");
    let _incoming = incoming_sync_record(&home);
    let metadata = library.join("skills/.skills-manager");
    let saved = home.tmp.path().join("incoming");
    fs::rename(&metadata, &saved).unwrap();
    write(&metadata, "fork-example.json", "{}");
    adoption_begun_by_an_older_version(&library);
    let store = app_state::initialize_cli_store().unwrap();
    let expected = PathBuf::from(stored(&store, "foo").central_path);
    assert!(expected.join("SKILL.md").is_file());
    assert!(central_repo::skills_awaiting_sync_records().contains("foo"));
    for name in ["schema.json", "skills", "scenarios"] {
        let to = metadata.join(name);
        let from = saved.join(name);
        if !to.exists() {
            fs::rename(&from, &to).unwrap();
        } else if from.is_dir() {
            for entry in fs::read_dir(&from).unwrap() {
                let entry = entry.unwrap();
                fs::copy(entry.path(), to.join(entry.file_name())).unwrap();
            }
        } else {
            fs::copy(&from, &to).unwrap();
        }
    }
    let result = crate::core::sync_metadata::with_repo_lock("reconcile", || {
        crate::commands::git_backup::reconcile_skills_index_unlocked(&store)
    });
    let path = PathBuf::from(stored(&store, "foo").central_path);
    assert_eq!(path, expected, "reconcile returned {result:?}");
}

#[test]
fn review13_keep_local_while_whole_snapshot_is_away() {
    let lib = review10_deferred_library();
    let sync = crate::core::sync_metadata::metadata_dir();
    crate::core::sync_metadata::reindex_from_metadata(&lib.store).unwrap();
    assert!(baseline::load("known").unwrap().is_some());
    let saved = lib.tmp.path().join("snapshot-in-transit");
    fs::rename(&sync, &saved).unwrap();
    crate::core::source_state::note_keeping_local("known").unwrap();
    lib.store.update_skill_after_reinstall("known", "known", None, "local",
        None, None, None, None, None, None, None, "local_only").unwrap();
    crate::core::source_state::recover_at_startup(&lib.store);
    fs::rename(&saved, &sync).unwrap();
    crate::core::sync_metadata::reindex_from_metadata(&lib.store).unwrap();
    assert_eq!(stored(&lib.store, "known").source_type, "local",
        "baseline retained={}", baseline::load("known").unwrap().is_some());
}

#[test]
fn review13_older_membership_removal_survives_upgrade() {
    use crate::commands::presets::{create_preset_internal, set_preset_skills_internal};
    let lib = review10_deferred_library();
    let preset = create_preset_internal(&lib.store, "shared", None, None).unwrap();
    set_preset_skills_internal(&lib.store, &preset.id, &["known".into()], true).unwrap();
    crate::core::sync_metadata::reindex_from_metadata(&lib.store).unwrap();
    assert_eq!(lib.store.get_skill_ids_for_scenario(&preset.id).unwrap(), vec!["known"]);

    // The prior binary saved the whole post-removal list while the older file was in transit.
    // This version cannot read that journal: the reindex refuses and leaves it as it is (R14).
    lib.store.remove_skill_from_scenario(&preset.id, "known").unwrap();
    let journal = crate::core::sync_metadata::deferred_edits_path();
    let older = json!({"preset_members": {preset.id.as_str(): []}}).to_string();
    fs::write(&journal, &older).unwrap();
    let result = crate::core::sync_metadata::reindex_from_metadata(&lib.store);
    assert!(result.is_err(), "an earlier version's journal was read");
    assert_eq!(fs::read_to_string(&journal).unwrap(), older);
}

#[test]
fn review13_unrelated_record_edit_preserves_applied_tags() {
    let lib = review10_deferred_library();
    let (file, _) = change_tags_in_both_records(&lib);
    reuse_deleted_tag(&lib);
    let mut record: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    assert_eq!(record["tags"], json!(["x"]));
    record["source"]["branch"] = json!("remote-branch");
    fs::write(&file, record.to_string()).unwrap();

    crate::core::sync_metadata::reindex_from_metadata(&lib.store).unwrap();
    assert_eq!(stored(&lib.store, "known").source_branch.as_deref(), Some("remote-branch"));
    assert_eq!(lib.store.get_tags_map().unwrap().get("known"), Some(&vec!["x".to_string()]));
}

#[test]
fn review13_retry_after_preset_read_error_applies_tag_edits_once() {
    let lib = review10_deferred_library();
    let (file, mut original) = change_tags_in_both_records(&lib);
    reuse_deleted_tag(&lib);
    original["tags"] = json!(["x", "y", "remote"]);
    fs::write(&file, original.to_string()).unwrap();
    let partial = crate::core::sync_metadata::metadata_dir().join("scenarios/transferring.json");
    fs::write(&partial, "{").unwrap();
    assert!(crate::core::sync_metadata::reindex_from_metadata(&lib.store).is_err());
    let once: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    assert_eq!(once["tags"], json!(["remote", "x"]));
    fs::remove_file(partial).unwrap();

    crate::core::sync_metadata::reindex_from_metadata(&lib.store).unwrap();
    let tags = lib.store.get_tags_map().unwrap().remove("known").unwrap_or_default();
    assert_eq!(tags, vec!["remote", "x"]);
}

#[test]
fn review13_failed_reindex_keeps_unparsed_file_at_next_free_name() {
    let lib = review10_deferred_library();
    crate::core::sync_metadata::reindex_from_metadata(&lib.store).unwrap();
    let skills = crate::core::sync_metadata::metadata_dir().join("skills");
    let named = skills.join("known.json");
    let mut other: Value = serde_json::from_slice(&fs::read(&named).unwrap()).unwrap();
    other["skill_id"] = json!("other");
    other["path"] = json!("other");
    other["path_key"] = json!("other");
    fs::write(&named, other.to_string()).unwrap();
    let unfinished = skills.join("known-1.json");
    let bytes = br#"{"skill_id":"in-transit","#;
    fs::write(&unfinished, bytes).unwrap();
    assert!(crate::core::sync_metadata::reindex_from_metadata(&lib.store).is_err());
    let _result = crate::core::sync_metadata::write_all_from_db(&lib.store);
    assert_eq!(String::from_utf8_lossy(&fs::read(unfinished).unwrap()),
        String::from_utf8_lossy(bytes));
}

#[test]
fn review13_toggle_survives_membership_delivery_after_presets() {
    use crate::commands::presets::{create_preset_internal, set_preset_skills_internal};
    use crate::commands::sync::record_skill_tool_toggle;
    use crate::core::sync_metadata::{metadata_dir, reindex_from_metadata};
    let lib = review10_deferred_library();
    let preset = create_preset_internal(&lib.store, "team", None, None).unwrap();
    set_preset_skills_internal(&lib.store, &preset.id, &["known".into()], true).unwrap();
    record_skill_tool_toggle(&lib.store, &preset.id, "known", "cursor", true).unwrap();
    reindex_from_metadata(&lib.store).unwrap();
    let scenarios = metadata_dir().join("scenarios");
    let members = metadata_dir().join("scenario-skills");
    let away = lib.tmp.path();
    fs::rename(&scenarios, away.join("presets")).unwrap();
    fs::rename(&members, away.join("members")).unwrap();
    crate::core::reindex_guard::record_reindex_deferred("partial inventory");
    record_skill_tool_toggle(&lib.store, &preset.id, "known", "cursor", false).unwrap();
    reindex_from_metadata(&lib.store).unwrap();
    assert!(crate::core::sync_metadata::deferred_edits_path().exists());

    fs::rename(away.join("presets"), scenarios).unwrap();
    reindex_from_metadata(&lib.store).unwrap();
    fs::rename(away.join("members"), members).unwrap();
    reindex_from_metadata(&lib.store).unwrap();
    let tools = lib.store.get_scenario_skill_tool_toggles(&preset.id, "known").unwrap();
    assert!(tools.iter().any(|t| t.tool == "cursor" && !t.enabled), "{tools:?}");
}

#[test]
fn review13_empty_snapshot_reindex_keeps_unread_skill_fields_on_next_edit() {
    use crate::core::sync_metadata::{metadata_dir, reindex_from_metadata};
    let lib = review10_deferred_library();
    crate::commands::skills::set_skill_tags_internal(&lib.store, "known", &["mine".into()])
        .unwrap();
    let metadata = metadata_dir();
    let saved = lib.tmp.path().join("metadata-away");
    fs::rename(&metadata, &saved).unwrap();
    reindex_from_metadata(&lib.store).unwrap();
    assert!(crate::core::sync_metadata::deferred_edits_path().is_file());
    fs::rename(&saved, &metadata).unwrap();
    let file = metadata.join("skills/known.json");
    let mut incoming: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    incoming["source"]["branch"] = json!("other-device");
    fs::write(&file, incoming.to_string()).unwrap();
    crate::commands::presets::create_preset_internal(&lib.store, "team", None, None).unwrap();
    reindex_from_metadata(&lib.store).unwrap();
    assert_eq!(stored(&lib.store, "known").source_branch.as_deref(), Some("other-device"));
}

#[test]
fn review13_finishing_local_conversion_preserves_unread_tags() {
    let lib = review10_deferred_library();
    crate::core::sync_metadata::reindex_from_metadata(&lib.store).unwrap();
    let file = crate::core::sync_metadata::metadata_dir().join("skills/known.json");
    let mut incoming: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    incoming["tags"] = json!(["other-device"]);
    fs::write(&file, incoming.to_string()).unwrap();
    crate::core::source_state::note_keeping_local("known").unwrap();
    lib.store.update_skill_after_reinstall("known", "known", None, "local",
        None, None, None, None, None, None, None, "local_only").unwrap();
    crate::core::source_state::recover_at_startup(&lib.store);
    crate::core::sync_metadata::reindex_from_metadata(&lib.store).unwrap();
    assert_eq!(stored(&lib.store, "known").source_type, "local");
    let tags = lib.store.get_tags_map().unwrap().remove("known").unwrap_or_default();
    assert_eq!(tags, vec!["other-device"]);
}

#[test]
fn review13_reindex_before_returning_record_keeps_local_conversion() {
    let lib = review10_deferred_library();
    add(&lib.store, git_skill("other", TEAM_URL));
    crate::core::sync_metadata::write_all_from_db(&lib.store).unwrap();
    crate::core::sync_metadata::reindex_from_metadata(&lib.store).unwrap();
    let file = crate::core::sync_metadata::metadata_dir().join("skills/known.json");
    let away = lib.tmp.path().join("incoming.json");
    fs::rename(&file, &away).unwrap();
    crate::core::source_state::note_keeping_local("known").unwrap();
    lib.store.update_skill_after_reinstall("known", "known", None, "local",
        None, None, None, None, None, None, None, "local_only").unwrap();
    crate::core::source_state::recover_at_startup(&lib.store);
    assert!(crate::core::sync_metadata::deferred_edits_path().exists());
    crate::core::sync_metadata::reindex_from_metadata(&lib.store).unwrap();
    fs::rename(away, file).unwrap();
    crate::core::sync_metadata::reindex_from_metadata(&lib.store).unwrap();
    assert_eq!(stored(&lib.store, "known").source_type, "local",
        "baseline retained={}", baseline::load("known").unwrap().is_some());
}

/// The old library's checkpoint in the library, its latest commit left in
/// a WAL in the old library saved aside as `original`, and in the old
/// library's place a folder with a copy of its key alone. Returns that folder.
fn checkpoint_whose_wal_was_saved_aside(home: &LegacyHome) -> PathBuf {
    legacy_database(home);
    let old = old_library(home);
    let db = database_file(&old, "");
    let store = SkillStore::new(&db).unwrap();
    store.set_setting("proxy_url", "http://proxy.invalid").unwrap();
    drop(store);
    let reader = rusqlite::Connection::open(&db).unwrap();
    reader.query_row("SELECT count(*) FROM sqlite_master", [], |_| Ok(())).unwrap();
    let writer = SkillStore::new(&db).unwrap();
    writer.set_setting("legacy_setting", "latest-in-wal").unwrap();
    let main = fs::read(&db).unwrap();
    let wal = fs::read(database_file(&old, "-wal")).unwrap();
    drop(writer);
    drop(reader);

    let library = home.tmp.path().join("library");
    fs::create_dir_all(&library).unwrap();
    fs::write(database_file(&library, ""), main).unwrap();
    let saved = home.tmp.path().join("original");
    fs::rename(&old, &saved).unwrap();
    fs::write(database_file(&saved, "-wal"), wal).unwrap();
    fs::create_dir_all(&old).unwrap();
    fs::copy(saved.join(".secret.key"), old.join(".secret.key")).unwrap();
    adoption_begun_by_an_older_version(&library);
    old
}

#[test]
fn review13_folder_without_its_skill_file_is_not_wal_evidence() {
    let home = legacy_home();
    let old = checkpoint_whose_wal_was_saved_aside(&home);
    write(&old, "skills/foo/notes.md", "restore inventory placeholder");

    let refused = app_state::initialize_cli_store();

    assert!(refused.is_err(), "a folder without its skill file was taken for the old library");
}

// ── Round 14 reviewer assertions (sm-2eo.7 R14) ──

#[cfg(test)]
mod round14 {
    use super::*;
    use crate::commands::presets::{create_preset_internal, set_preset_skills_internal};
    use crate::commands::skills::{rename_tag_internal, set_skill_tags_internal};
    use crate::commands::sync::record_skill_tool_toggle;
    use crate::core::sync_metadata::{
        deferred_edits_path, metadata_dir, reindex_from_metadata, write_all_from_db,
    };

    fn json_at(path: &Path) -> Value {
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
    }

    fn save(path: &Path, record: &Value) {
        fs::write(path, record.to_string()).unwrap();
    }

    fn actual_tags(lib: &Library, id: &str) -> Vec<String> {
        lib.store.get_tags_map().unwrap().remove(id).unwrap_or_default()
    }

    fn with_second_skill(lib: &Library) {
        add(&lib.store, git_skill("other", TEAM_URL));
        write_all_from_db(&lib.store).unwrap();
    }

    fn convert_known(lib: &Library) {
        crate::core::source_state::note_keeping_local("known").unwrap();
        lib.store.update_skill_after_reinstall(
            "known", "known", None, "local", None, None, None, None, None, None, None, "local_only",
        ).unwrap();
        crate::core::source_state::recover_at_startup(&lib.store);
    }

    /// A symbolic link at `link` to the folder `target`, which may be gone
    /// once it is made.
    fn symlink_folder(target: &Path, link: &Path) {
        #[cfg(windows)]
        std::os::windows::fs::symlink_dir(target, link).unwrap();
        #[cfg(not(windows))]
        std::os::unix::fs::symlink(target, link).unwrap();
    }

    /// Remove the folder link at `link`, not what it names.
    fn remove_folder_link(link: &Path) {
        #[cfg(windows)]
        fs::remove_dir(link).unwrap();
        #[cfg(not(windows))]
        fs::remove_file(link).unwrap();
    }

    /// An empty record and a database here: no copy of a skill in the old
    /// library's place vouches for the WAL, and nothing opens.
    #[test]
    fn review14_original_skill_copy_is_not_evidence_for_the_latest_wal() {
        let home = legacy_home();
        let old = checkpoint_whose_wal_was_saved_aside(&home);
        let original = home.tmp.path().join("original/skills/foo/SKILL.md");
        let folder = old.join("skills/foo");
        fs::create_dir_all(&folder).unwrap();
        fs::copy(original, folder.join("SKILL.md")).unwrap();

        assert!(
            app_state::initialize_cli_store().is_err(),
            "a skill's copy was taken for evidence of the latest WAL"
        );
    }

    #[test]
    fn review14_reunited_bound_family_rejects_an_unlisted_wal() {
        let home = legacy_home();
        legacy_database(&home);
        let old = old_library(&home);
        let library = home.tmp.path().join("library");
        fs::create_dir_all(&library).unwrap();
        let db = central_repo::DB_FILE_NAME;
        let key = central_repo::SECRET_KEY_FILE_NAME;
        let store = SkillStore::new(&database_file(&old, "")).unwrap();
        store.set_setting("proxy_url", "http://proxy.invalid").unwrap();
        drop(store);
        assert!(!database_file(&old, "-wal").exists());
        let main_digest = central_repo::entry_digest(&old.join(db)).unwrap();
        let key_digest = central_repo::entry_digest(&old.join(key)).unwrap();
        fs::rename(old.join(db), library.join(db)).unwrap();
        handoff_stopped_after_the_database_file(&home, json!({
            "receipt_version":3, "expected_db_files":[db,key],
            "expected_db_digests":{(db):main_digest,(key):key_digest}
        }));
        fs::rename(library.join(db), old.join(db)).unwrap();
        fs::write(database_file(&old, "-wal"), review10_other_wal(&home)).unwrap();

        assert!(
            app_state::initialize_cli_store().is_err(),
            "a WAL the plan never listed joined the reunited database"
        );
        assert!(!database_file(&library, "").exists());
        assert!(database_file(&old, "-wal").is_file());
    }

    fn awaiting_store(home: &LegacyHome) -> (Arc<SkillStore>, PathBuf) {
        legacy_database(home);
        let _incoming = incoming_sync_record(home);
        let library = home.tmp.path().join("library");
        let metadata = library.join("skills/.skills-manager");
        let saved = home.tmp.path().join("incoming");
        fs::rename(&metadata, &saved).unwrap();
        write(&metadata, "fork-example.json", "{}");
        adoption_begun_by_an_older_version(&library);
        let store = app_state::initialize_cli_store().unwrap();
        assert!(central_repo::skills_awaiting_sync_records().contains("foo"));
        for name in ["schema.json", "skills", "scenarios"] {
            let dst = metadata.join(name);
            let src = saved.join(name);
            if !dst.exists() {
                fs::rename(src, dst).unwrap();
            } else if src.is_dir() {
                for entry in fs::read_dir(src).unwrap() {
                    let entry = entry.unwrap();
                    fs::copy(entry.path(), dst.join(entry.file_name())).unwrap();
                }
            } else {
                fs::copy(src, dst).unwrap();
            }
        }
        (store, metadata)
    }

    #[test]
    fn review14_live_reindex_preserves_awaited_id_when_its_record_names_another_folder() {
        let home = legacy_home();
        let (store, metadata) = awaiting_store(&home);
        let original = stored(&store, "foo").central_path;
        let incoming = metadata.join("skills/other.json");
        let mut data = json_at(&incoming);
        data["skill_id"] = json!("foo");
        save(&incoming, &data);

        let result = reindex_from_metadata(&store);
        let actual = stored(&store, "foo").central_path;
        assert_eq!(actual, original, "conflicting incoming record, reindex={result:?}");
    }

    #[cfg(windows)]
    #[test]
    fn review14_unreadable_awaited_receipt_keeps_the_row() {
        use std::os::windows::fs::OpenOptionsExt;
        let home = legacy_home();
        let (store, _) = awaiting_store(&home);
        let receipt = home.tmp.path().join("library/.legacy-sync-records-awaited");
        let original = stored(&store, "foo").central_path;
        let held = fs::OpenOptions::new().read(true).share_mode(0).open(&receipt).unwrap();
        let result = reindex_from_metadata(&store);
        drop(held);
        assert_eq!(store.get_skill_by_id("foo").unwrap().map(|s| s.central_path),
            Some(original), "unreadable receipt, reindex={result:?}");
    }

    /// The record of skills awaiting their sync record, kept by another
    /// version: the reindex refuses, the row stays, and so does the record.
    #[test]
    fn review14_an_awaited_receipt_of_another_version_keeps_the_row() {
        let home = legacy_home();
        let (store, _) = awaiting_store(&home);
        let receipt = home.tmp.path().join("library/.legacy-sync-records-awaited");
        let original = stored(&store, "foo").central_path;
        let mut older = json_at(&receipt);
        older["receipt_version"] = json!(3);
        save(&receipt, &older);

        let result = reindex_from_metadata(&store);

        assert!(result.is_err(), "a record of another version was read");
        assert_eq!(store.get_skill_by_id("foo").unwrap().map(|s| s.central_path), Some(original));
        assert_eq!(json_at(&receipt), older);
    }

    /// The old library moved in whole, `foo`'s row proving its folder by
    /// content, and `record` kept as the record of what moved in.
    fn moved_in_with_repoint_record(home: &LegacyHome, record: &str) -> PathBuf {
        legacy_database(home);
        let old = old_library(home);
        let old_db = SkillStore::new(&database_file(&old, "")).unwrap();
        let mut foo = stored(&old_db, "foo");
        let hash = crate::core::content_hash::hash_directory(&old.join("skills/foo")).unwrap();
        foo.content_hash = Some(hash);
        old_db.upsert_skill(&foo).unwrap();
        drop(old_db);
        let library = database_moved_in(home);
        fs::rename(old.join("skills"), library.join("skills")).unwrap();
        fs::write(library.join(".legacy-repoint-from"), record).unwrap();
        library
    }

    /// A record of what moved in that this version did not keep, of any
    /// shape: `foo` stays where its row says, and the record stays as it is,
    /// though this version's own record would rebind it by content.
    #[test]
    fn review14_a_repoint_record_of_another_version_rebinds_nothing() {
        for shape in ["plain text", "unversioned", "3", "5", "unparseable"] {
            let home = legacy_home();
            let old = old_library(&home);
            let root = old.display().to_string();
            let record = match shape {
                "plain text" => root,
                "unversioned" => json!({ "legacy_root": root }).to_string(),
                "unparseable" => "{".to_string(),
                version => {
                    let version: u32 = version.parse().unwrap();
                    json!({ "receipt_version": version, "legacy_root": root }).to_string()
                }
            };
            let library = moved_in_with_repoint_record(&home, &record);

            let store = app_state::initialize_cli_store().unwrap();

            let foo = PathBuf::from(stored(&store, "foo").central_path);
            assert_eq!(foo, old.join("skills/foo"), "{shape}");
            let left = fs::read_to_string(library.join(".legacy-repoint-from")).unwrap();
            assert_eq!(left, record, "{shape}");
        }
        let home = legacy_home();
        let library = moved_in_with_repoint_record(&home, &repoint_from(&old_library(&home)));
        let store = app_state::initialize_cli_store().unwrap();
        assert_eq!(PathBuf::from(stored(&store, "foo").central_path), library.join("skills/foo"));
    }

    #[test]
    fn review14_late_source_after_locally_generated_record_stays_local() {
        let lib = review10_deferred_library();
        with_second_skill(&lib);
        reindex_from_metadata(&lib.store).unwrap();
        let file = metadata_dir().join("skills/known.json");
        let original = fs::read(&file).unwrap();
        fs::remove_file(&file).unwrap();
        convert_known(&lib);
        assert!(deferred_edits_path().is_file());
        assert!(baseline::load("known").unwrap().is_none());

        create_preset_internal(&lib.store, "other change", None, None).unwrap();
        reindex_from_metadata(&lib.store).unwrap();
        fs::write(file, original).unwrap();
        reindex_from_metadata(&lib.store).unwrap();
        assert_eq!(stored(&lib.store, "known").source_type, "local");
    }

    #[test]
    fn review14_keep_local_survives_both_folder_and_record_in_transit() {
        let lib = review10_deferred_library();
        with_second_skill(&lib);
        reindex_from_metadata(&lib.store).unwrap();
        let file = metadata_dir().join("skills/known.json");
        let folder = central_repo::skills_dir().join("known");
        let saved = lib.tmp.path();
        fs::rename(&file, saved.join("record")).unwrap();
        convert_known(&lib);
        fs::rename(&folder, saved.join("folder")).unwrap();
        reindex_from_metadata(&lib.store).unwrap();
        fs::rename(saved.join("folder"), folder).unwrap();
        fs::rename(saved.join("record"), file).unwrap();
        reindex_from_metadata(&lib.store).unwrap();
        assert_eq!(stored(&lib.store, "known").source_type, "local");
    }

    #[test]
    fn review14_keep_local_and_set_tags_reach_the_same_late_record() {
        let lib = review10_deferred_library();
        with_second_skill(&lib);
        reindex_from_metadata(&lib.store).unwrap();
        let file = metadata_dir().join("skills/known.json");
        let original = fs::read(&file).unwrap();
        crate::core::reindex_guard::record_reindex_deferred("incoming metadata");
        set_skill_tags_internal(&lib.store, "known", &["mine".into()]).unwrap();
        fs::remove_file(&file).unwrap();
        convert_known(&lib);
        reindex_from_metadata(&lib.store).unwrap();
        fs::write(file, original).unwrap();
        reindex_from_metadata(&lib.store).unwrap();
        assert_eq!(stored(&lib.store, "known").source_type, "local");
        assert_eq!(actual_tags(&lib, "known"), vec!["mine"]);
    }

    #[test]
    fn review14_tag_command_after_empty_reindex_keeps_unread_branch() {
        let lib = review10_deferred_library();
        set_skill_tags_internal(&lib.store, "known", &["first".into()]).unwrap();
        let metadata = metadata_dir();
        let away = lib.tmp.path().join("metadata-away");
        fs::rename(&metadata, &away).unwrap();
        reindex_from_metadata(&lib.store).unwrap();
        fs::rename(away, &metadata).unwrap();
        let record = metadata.join("skills/known.json");
        let mut updated = json_at(&record);
        updated["source"]["branch"] = json!("remote-change");
        save(&record, &updated);

        set_skill_tags_internal(&lib.store, "known", &["second".into()]).unwrap();
        reindex_from_metadata(&lib.store).unwrap();
        assert_eq!(stored(&lib.store, "known").source_branch.as_deref(), Some("remote-change"));
    }

    #[cfg(windows)]
    #[test]
    fn review14_record_write_failure_preserves_previous_tag_checkpoint() {
        use std::os::windows::fs::OpenOptionsExt;
        let lib = review10_deferred_library();
        let (file, mut data) = change_tags_in_both_records(&lib);
        data["tags"] = json!(["x", "y", "z"]);
        save(&file, &data);
        lib.store.set_tags_for_skill("known", &["x".into(), "y".into(), "z".into()]).unwrap();
        reuse_deleted_tag(&lib);
        assert_eq!(json_at(&file)["tags"], json!(["x", "z"]));

        let held = fs::OpenOptions::new().read(true).share_mode(1).open(&file).unwrap();
        let failed = rename_tag_internal(&lib.store, "z", "w");
        drop(held);
        assert!(failed.is_err());
        assert_eq!(json_at(&file)["tags"], json!(["x", "z"]));

        reindex_from_metadata(&lib.store).unwrap();
        assert_eq!(actual_tags(&lib, "known"), vec!["w", "x"]);
    }

    /// The prior tip kept each tag watermark as the digest of the file it
    /// read: this version cannot read that journal, refuses the reindex, and
    /// leaves the journal as it is.
    #[test]
    fn review14_prior_tip_watermark_preserves_an_applied_rename() {
        use sha2::{Digest, Sha256};
        let lib = review10_deferred_library();
        let (file, _) = change_tags_in_both_records(&lib);
        reuse_deleted_tag(&lib);
        let journal = deferred_edits_path();
        let mut kept = json_at(&journal);
        let hash = format!("{:x}", Sha256::digest(fs::read(&file).unwrap()));
        kept["tag_watermarks"] = json!({ "skills/known.json": { "seq": 1, "file_sha256": hash } });
        save(&journal, &kept);

        assert!(reindex_from_metadata(&lib.store).is_err(), "the prior tip's journal was read");
        assert_eq!(json_at(&journal), kept);
    }

    #[test]
    fn review14_file_renamed_after_tag_replay_keeps_its_result() {
        let lib = review10_deferred_library();
        let (file, _) = change_tags_in_both_records(&lib);
        reuse_deleted_tag(&lib);
        fs::rename(&file, file.with_file_name("incoming.JSON")).unwrap();

        reindex_from_metadata(&lib.store).unwrap();
        assert_eq!(actual_tags(&lib, "known"), vec!["x"]);
    }

    #[test]
    fn review14_new_id_at_watermarked_path_gets_global_tag_edit() {
        let lib = review10_deferred_library();
        let (file, mut data) = change_tags_in_both_records(&lib);
        crate::commands::skills::delete_tag_internal(&lib.store, "x").unwrap();
        set_skill_tags_internal(&lib.store, "known", &["x".into()]).unwrap();
        assert_eq!(json_at(&file)["tags"], json!(["x"]));
        write(&central_repo::skills_dir(), "other/SKILL.md", "---\nname: other\n---");
        data["skill_id"] = json!("other");
        data["path"] = json!("other");
        data["path_key"] = json!("other");
        data["tags"] = json!(["x"]);
        save(&file, &data);

        reindex_from_metadata(&lib.store).unwrap();
        assert!(actual_tags(&lib, "other").is_empty(), "new occupant kept the deleted tag");
    }

    #[test]
    fn review14_locally_generated_member_record_does_not_acknowledge_delivery() {
        let lib = review10_deferred_library();
        let preset = create_preset_internal(&lib.store, "team", None, None).unwrap();
        set_preset_skills_internal(&lib.store, &preset.id, &["known".into()], true).unwrap();
        record_skill_tool_toggle(&lib.store, &preset.id, "known", "cursor", true).unwrap();
        reindex_from_metadata(&lib.store).unwrap();
        let member = metadata_dir().join("scenario-skills").join(&preset.id).join("known.json");
        let before = fs::read(&member).unwrap();
        fs::remove_file(&member).unwrap();
        crate::core::reindex_guard::record_reindex_deferred("member file in transit");
        record_skill_tool_toggle(&lib.store, &preset.id, "known", "cursor", false).unwrap();
        reindex_from_metadata(&lib.store).unwrap();
        fs::write(member, before).unwrap();
        reindex_from_metadata(&lib.store).unwrap();
        let tools = lib.store.get_scenario_skill_tool_toggles(&preset.id, "known").unwrap();
        assert!(tools.iter().any(|t| t.tool == "cursor" && !t.enabled), "{tools:?}");
    }

    /// The whole membership an earlier version journaled: this version
    /// cannot read that journal, refuses the reindex, and leaves the journal
    /// as it is.
    #[test]
    fn review14_older_whole_membership_preserves_reordered_rows() {
        let lib = review10_deferred_library();
        with_second_skill(&lib);
        let preset = create_preset_internal(&lib.store, "team", None, None).unwrap();
        set_preset_skills_internal(&lib.store, &preset.id, &["known".into(), "other".into()], true)
            .unwrap();
        reindex_from_metadata(&lib.store).unwrap();
        let dir = metadata_dir().join("scenario-skills").join(&preset.id);
        let mut known = json_at(&dir.join("known.json"));
        let mut other = json_at(&dir.join("other.json"));
        known["sort_order"] = json!(1);
        other["sort_order"] = json!(0);
        let old = json!({"preset_members":{(preset.id.as_str()):[other, known]}});
        save(&deferred_edits_path(), &old);

        let reindexed = reindex_from_metadata(&lib.store);

        assert!(reindexed.is_err(), "an earlier version's journal was read");
        assert_eq!(json_at(&deferred_edits_path()), old);
        let members = lib.store.get_skill_ids_for_scenario(&preset.id).unwrap();
        assert_eq!(members, vec!["known", "other"]);
    }

    #[test]
    fn review14_path_of_deleted_row_is_available_to_earlier_upsert() {
        let lib = review10_deferred_library();
        with_second_skill(&lib);
        reindex_from_metadata(&lib.store).unwrap();
        let skills = metadata_dir().join("skills");
        let files = fs::read_dir(&skills).unwrap().map(|e| e.unwrap().path()).collect::<Vec<_>>();
        assert_eq!(files.len(), 2);
        let recipient = json_at(&files[0]);
        let previous = json_at(&files[1]);
        let new_folder = previous["path"].as_str().unwrap();
        let mut updated = recipient.clone();
        updated["path"] = json!(new_folder);
        updated["path_key"] = json!(new_folder);
        save(&files[0], &updated);
        let mut gone = previous.clone();
        gone["path"] = json!("removed-on-other-device");
        gone["path_key"] = gone["path"].clone();
        save(&files[1], &gone);

        reindex_from_metadata(&lib.store).unwrap();
        let id = recipient["skill_id"].as_str().unwrap();
        assert_eq!(PathBuf::from(stored(&lib.store, id).central_path), central_repo::skills_dir().join(new_folder));
    }

    #[test]
    fn review14_v4_receipt_saved_before_proof_keeps_v3_restriction() {
        let home = legacy_home();
        let library = moved_by_an_earlier_version_beside_another(&home, "foo");
        let old = old_library(&home);
        fs::rename(library.join("skills/foo-retained"), home.tmp.path().join("original")).unwrap();
        // aaeb2f0 saved this translated v3 record while marking foo as awaiting sync,
        // before prove_what_moved had an opportunity to narrow the evidence.
        let receipt = json!({
            "receipt_version":4, "legacy_root":old.display().to_string(),
            "historical_unlisted_reconcile":true, "pending_sync_ids":["foo"],
            "adopted_paths":[], "adopted_digests":{}
        });
        save(&library.join(".legacy-repoint-from"), &receipt);
        let store = app_state::initialize_cli_store().unwrap();
        assert_eq!(PathBuf::from(stored(&store, "foo").central_path), old.join("skills/foo"));
    }

    #[test]
    fn review14_distinct_opaque_fallback_names_remain_intact() {
        let lib = review10_deferred_library();
        reindex_from_metadata(&lib.store).unwrap();
        let skills = metadata_dir().join("skills");
        let canonical = skills.join("known.json");
        let mut other = json_at(&canonical);
        other["skill_id"] = json!("other");
        other["path"] = json!("other");
        other["path_key"] = json!("other");
        save(&canonical, &other);
        fs::write(skills.join("KNOWN-1.JSON"), b"{").unwrap();
        fs::create_dir(skills.join("known-2.json")).unwrap();
        assert!(reindex_from_metadata(&lib.store).is_err());
        write_all_from_db(&lib.store).unwrap();
        assert_eq!(fs::read(skills.join("KNOWN-1.JSON")).unwrap(), b"{");
        assert!(skills.join("known-2.json").is_dir());
        assert_eq!(json_at(&skills.join("known-3.json"))["skill_id"], json!("known"));
        assert_eq!(json_at(&canonical)["skill_id"], json!("other"));
    }

    #[test]
    fn review14_full_write_before_first_reindex_keeps_opaque_incoming_record() {
        let lib = review10_deferred_library();
        reindex_from_metadata(&lib.store).unwrap();
        let skills = metadata_dir().join("skills");
        let file = skills.join("known.json");
        let mut other = json_at(&file);
        other["skill_id"] = json!("other");
        other["path"] = json!("other");
        other["path_key"] = json!("other");
        save(&file, &other);
        let incoming = skills.join("known-1.json");
        fs::write(&incoming, b"{").unwrap();

        let result = create_preset_internal(&lib.store, "unrelated", None, None);
        assert_eq!(fs::read(&incoming).ok(), Some(vec![b'{']), "preset result={result:?}");
    }

    #[test]
    fn review14_awaited_row_survives_when_its_directory_is_in_transit() {
        let home = legacy_home();
        let (store, _) = awaiting_store(&home);
        let original = stored(&store, "foo").central_path;
        let away = home.tmp.path().join("folder-in-transit");
        fs::rename(&original, &away).unwrap();
        let result = reindex_from_metadata(&store);
        fs::rename(away, &original).unwrap();
        assert_eq!(store.get_skill_by_id("foo").unwrap().map(|s| s.central_path),
            Some(original), "reindex={result:?}, awaiting={:?}", central_repo::skills_awaiting_sync_records());
    }

    #[test]
    fn review14_live_delivery_settles_genuine_adoption() {
        let home = legacy_home();
        let (store, metadata) = awaiting_store(&home);
        let original = stored(&store, "foo").central_path;
        crate::core::sync_metadata::with_repo_lock("backup reconciliation", || {
            crate::commands::git_backup::reconcile_skills_index_unlocked(&store)
        }).unwrap();
        assert_eq!(stored(&store, "foo").central_path, original);
        assert_eq!(json_at(&metadata.join("skills/foo.json"))["skill_id"], json!("foo"));
        assert!(!central_repo::skills_awaiting_sync_records().contains("foo"));
        assert!(store.get_skill_by_id("other").unwrap().is_some());
    }

    // ── Round 15 reviewer assertions (sm-2eo.7 R15) ──

    #[test]
    fn review15_keep_local_after_full_write_while_deferred() {
        let lib = review10_deferred_library();
        with_second_skill(&lib);
        let file = metadata_dir().join("skills/known.json");
        let incoming = fs::read(&file).unwrap();
        fs::remove_file(&file).unwrap();
        let folder = central_repo::skills_dir().join("known");
        baseline::record("known", REVISION, baseline::Origin::Install, &folder).unwrap();
        assert!(baseline::load("known").unwrap().is_some());
        convert_known(&lib);
        assert!(deferred_edits_path().is_file());
        assert!(baseline::load("known").unwrap().is_none());

        create_preset_internal(&lib.store, "another preset", None, None).unwrap();
        let generated = file.exists();
        reindex_from_metadata(&lib.store).unwrap();
        fs::write(file, incoming).unwrap();
        reindex_from_metadata(&lib.store).unwrap();
        assert_eq!(stored(&lib.store, "known").source_type, "local", "generated={generated}");
    }

    #[test]
    fn review15_toggle_after_unrelated_full_write() {
        let lib = review10_deferred_library();
        let preset = create_preset_internal(&lib.store, "team", None, None).unwrap();
        set_preset_skills_internal(&lib.store, &preset.id, &["known".into()], true).unwrap();
        record_skill_tool_toggle(&lib.store, &preset.id, "known", "cursor", true).unwrap();
        reindex_from_metadata(&lib.store).unwrap();
        let member = metadata_dir().join("scenario-skills").join(&preset.id).join("known.json");
        let incoming = fs::read(&member).unwrap();
        fs::remove_file(&member).unwrap();
        crate::core::reindex_guard::record_reindex_deferred("member in transit");
        record_skill_tool_toggle(&lib.store, &preset.id, "known", "cursor", false).unwrap();
        assert!(!member.exists());

        create_preset_internal(&lib.store, "unrelated", None, None).unwrap();
        let generated = member.is_file();
        reindex_from_metadata(&lib.store).unwrap();
        fs::write(member, incoming).unwrap();
        reindex_from_metadata(&lib.store).unwrap();
        let tools = lib.store.get_scenario_skill_tool_toggles(&preset.id, "known").unwrap();
        assert_eq!(tools.iter().find(|t| t.tool == "cursor").map(|t| t.enabled), Some(false), "generated={generated}");
    }

    #[test]
    fn review15_tag_only_edit_waits_for_its_record() {
        let lib = review10_deferred_library();
        with_second_skill(&lib);
        let file = metadata_dir().join("skills/known.json");
        let incoming = fs::read(&file).unwrap();
        fs::remove_file(&file).unwrap();
        set_skill_tags_internal(&lib.store, "known", &["mine".into()]).unwrap();
        assert!(deferred_edits_path().is_file());

        reindex_from_metadata(&lib.store).unwrap();
        let pending = deferred_edits_path().exists();
        fs::write(file, incoming).unwrap();
        reindex_from_metadata(&lib.store).unwrap();
        assert_eq!(actual_tags(&lib, "known"), vec!["mine"], "journal retained={pending}");
    }

    #[test]
    fn review15_partial_settlement_preserves_new_tag_checkpoint() {
        let lib = review10_deferred_library();
        with_second_skill(&lib);
        let (file, mut original) = change_tags_in_both_records(&lib);
        reuse_deleted_tag(&lib);
        let other = metadata_dir().join("skills/other.json");
        fs::remove_file(other).unwrap();
        crate::core::sync_metadata::with_repo_lock("save source choice", || {
            crate::core::sync_metadata::write_source_edit_unlocked(&lib.store, "other")
        }).unwrap();
        original["tags"] = json!(["x", "y", "remote"]);
        save(&file, &original);

        reindex_from_metadata(&lib.store).unwrap();
        assert_eq!(actual_tags(&lib, "known"), vec!["remote", "x"]);
        assert!(deferred_edits_path().is_file());
        fs::rename(&file, file.with_file_name("new-name.JSON")).unwrap();
        reindex_from_metadata(&lib.store).unwrap();
        assert_eq!(actual_tags(&lib, "known"), vec!["remote", "x"]);
    }

    #[test]
    fn review15_rename_keeps_unread_tags_and_branch() {
        let lib = review10_deferred_library();
        let (file, mut original) = change_tags_in_both_records(&lib);
        reindex_from_metadata(&lib.store).unwrap();
        original["tags"] = json!(["x", "y", "remote"]);
        original["source"]["branch"] = json!("incoming");
        save(&file, &original);

        rename_tag_internal(&lib.store, "y", "renamed").unwrap();
        reindex_from_metadata(&lib.store).unwrap();
        assert_eq!(stored(&lib.store, "known").source_branch.as_deref(), Some("incoming"));
        assert_eq!(actual_tags(&lib, "known"), vec!["remote", "renamed", "x"]);
    }

    #[cfg(windows)]
    #[test]
    fn review15_current_awaited_receipt_retries_after_read_error() {
        use std::os::windows::fs::OpenOptionsExt;
        let home = legacy_home();
        let (store, metadata) = awaiting_store(&home);
        let receipt = central_repo::base_dir().join(".legacy-sync-records-awaited");
        let before = fs::read(&receipt).unwrap();
        let original = stored(&store, "foo").central_path;
        let locked = fs::OpenOptions::new().read(true).share_mode(0).open(&receipt).unwrap();
        let result = reindex_from_metadata(&store);
        drop(locked);
        assert!(result.is_err());
        assert_eq!(fs::read(&receipt).unwrap(), before);
        assert_eq!(stored(&store, "foo").central_path, original);
        reindex_from_metadata(&store).unwrap();
        assert_eq!(json_at(&metadata.join("skills/foo.json"))["skill_id"], "foo");
        assert!(!receipt.exists());
    }

    #[test]
    fn review15_offline_incoming_folder_preserves_awaited_path() {
        let home = legacy_home();
        let (store, metadata) = awaiting_store(&home);
        let original = stored(&store, "foo").central_path;
        let file = metadata.join("skills/other.json");
        let mut incoming = json_at(&file);
        incoming["skill_id"] = json!("foo");
        incoming["path"] = json!("offline-copy");
        incoming["path_key"] = json!("offline-copy");
        save(&file, &incoming);
        let target = home.tmp.path().join("disconnected-drive");
        fs::create_dir(&target).unwrap();
        let link = central_repo::skills_dir().join("offline-copy");
        symlink_folder(&target, &link);
        fs::remove_dir(&target).unwrap();

        let result = reindex_from_metadata(&store);
        remove_folder_link(&link);
        assert_eq!(stored(&store, "foo").central_path, original, "reindex={result:?}");
        assert!(central_repo::skills_awaiting_sync_records().contains("foo"));
    }

    #[test]
    fn review15_empty_marker_refuses_each_destination_family_member() {
        for suffix in ["main", "-wal", "-shm", "key"] {
            let home = legacy_home();
            legacy_database(&home);
            let library = central_repo::base_dir();
            fs::create_dir_all(&library).unwrap();
            let file = match suffix {
                "main" => database_file(&library, ""),
                "key" => library.join(central_repo::SECRET_KEY_FILE_NAME),
                part => database_file(&library, part),
            };
            fs::write(&file, b"retained").unwrap();
            let marker = library.join(".legacy-adoption-pending");
            fs::write(&marker, b" \n").unwrap();
            assert!(app_state::initialize_cli_store().is_err(), "{suffix}");
            assert_eq!(fs::read(&file).unwrap(), b"retained");
            assert_eq!(fs::read(marker).unwrap(), b" \n");
            assert!(home.legacy_skill().is_file());
        }
    }

    #[test]
    fn review15_refused_journals_keep_current_data_byte_for_byte() {
        let lib = review10_deferred_library();
        let file = metadata_dir().join("skills/known.json");
        let original = fs::read(&file).unwrap();
        let before = stored(&lib.store, "known").central_path;
        let journal = deferred_edits_path();
        for bytes in [
            r#"{"schema_version":8,"tag_edits":[]}"#,
            r#"{"schema_version":1,"skill_tags":{}}"#,
            r#"{"schema_version":1,"preset_members":{}}"#,
            r#"{"schema_version":1,"tag_watermarks":{"known":[{"seq":1,"file_sha256":"old"}]}}"#,
        ] {
            fs::write(&journal, bytes).unwrap();
            assert!(reindex_from_metadata(&lib.store).is_err());
            assert_eq!(fs::read(&journal).unwrap(), bytes.as_bytes());
            assert_eq!(fs::read(&file).unwrap(), original);
            assert_eq!(stored(&lib.store, "known").central_path, before);
        }
    }

    #[test]
    fn review15_opaque_preset_and_member_survive_stale_sweep() {
        let lib = review10_deferred_library();
        reindex_from_metadata(&lib.store).unwrap();
        let root = metadata_dir();
        let preset = root.join("scenarios/arriving.JSON");
        let member = root.join("scenario-skills/arriving/known.json");
        fs::create_dir_all(member.parent().unwrap()).unwrap();
        for file in [&preset, &member] {
            fs::write(file, b"{unfinished").unwrap();
        }
        create_preset_internal(&lib.store, "local preset", None, None).unwrap();
        for file in [&preset, &member] {
            assert_eq!(fs::read(file).unwrap(), b"{unfinished");
        }
    }

    #[test]
    fn review15_current_repoint_requires_more_than_equal_names() {
        let home = legacy_home();
        let library = moved_by_an_earlier_version_beside_another(&home, "foo");
        let old = old_library(&home);
        let record = repoint_from(&old);
        fs::write(library.join(".legacy-repoint-from"), record).unwrap();
        let store = app_state::initialize_cli_store().unwrap();
        assert_eq!(PathBuf::from(stored(&store, "foo").central_path), old.join("skills/foo"));
        assert!(library.join("skills/foo-retained/SKILL.md").is_file());
        assert!(library.join("skills/foo/SKILL.md").is_file());
    }

    #[test]
    fn review15_path_transfer_commits_record_tags_and_deletion_together() {
        let lib = review10_deferred_library();
        with_second_skill(&lib);
        reindex_from_metadata(&lib.store).unwrap();
        let dir = metadata_dir().join("skills");
        let mut known = json_at(&dir.join("known.json"));
        known["path"] = json!("other");
        known["path_key"] = json!("other");
        known["tags"] = json!(["after-transfer"]);
        save(&dir.join("known.json"), &known);
        let mut retired = json_at(&dir.join("other.json"));
        retired["path"] = json!("away");
        retired["path_key"] = json!("away");
        save(&dir.join("other.json"), &retired);

        for _ in 0..2 {
            reindex_from_metadata(&lib.store).unwrap();
            assert!(lib.store.get_skill_by_id("other").unwrap().is_none());
            let row = stored(&lib.store, "known");
            assert_eq!(PathBuf::from(row.central_path), central_repo::skills_dir().join("other"));
            assert_eq!(actual_tags(&lib, "known"), vec!["after-transfer"]);
        }
    }

    #[test]
    fn review15_unrecognized_repoint_payload_is_left_for_the_owner() {
        let home = legacy_home();
        let old = old_library(&home);
        let previous = json!({
            "receipt_version": 4,
            "legacy_root": old.display().to_string(),
            "historical_unlisted_reconcile": true,
            "pending_sync_ids": ["foo"],
            "adopted_paths": [],
            "adopted_digests": {}
        }).to_string();
        let library = moved_in_with_repoint_record(&home, &previous);
        let read_refused = central_repo::take_legacy_repoint_from().is_err();
        let store = app_state::initialize_cli_store().unwrap();
        let row = PathBuf::from(stored(&store, "foo").central_path);
        let bytes = fs::read(library.join(".legacy-repoint-from")).ok();
        let unchanged = bytes.as_deref() == Some(previous.as_bytes());
        assert_eq!((read_refused, unchanged, row), (true, true, old.join("skills/foo")));
    }

    // ── Round 16 reviewer assertions (sm-2eo.7 R16) ──

    #[test]
    fn review16_adoption_seed_does_not_acknowledge_keep_local() {
        let home = legacy_home();
        let (store, metadata) = awaiting_store(&home);
        let file = metadata.join("skills/foo.json");
        assert!(!file.exists());
        let mut incoming = json_at(&metadata.join("skills/other.json"));
        incoming["skill_id"] = json!("foo");
        incoming["path"] = json!("foo");
        incoming["path_key"] = json!("foo");
        let folder = PathBuf::from(stored(&store, "foo").central_path);
        baseline::record("foo", REVISION, baseline::Origin::Install, &folder).unwrap();
        crate::core::source_state::note_keeping_local("foo").unwrap();
        store.update_skill_after_reinstall(
            "foo", "foo", None, "local", None, None, None, None, None, None, None, "local_only",
        ).unwrap();
        crate::core::source_state::recover_at_startup(&store);
        assert!(deferred_edits_path().is_file());
        assert!(baseline::load("foo").unwrap().is_none());

        reindex_from_metadata(&store).unwrap();
        let seeded = file.exists();
        let pending = deferred_edits_path().exists();
        save(&file, &incoming);
        reindex_from_metadata(&store).unwrap();
        assert_eq!(stored(&store, "foo").source_type, "local", "seeded={seeded}, pending={pending}");
    }

    #[test]
    fn review16_delivered_set_retires_while_another_id_waits() {
        let lib = review10_deferred_library();
        with_second_skill(&lib);
        let root = metadata_dir().join("skills");
        let first = root.join("known.json");
        let second = root.join("other.json");
        let delayed = fs::read(&second).unwrap();
        fs::remove_file(&second).unwrap();
        set_skill_tags_internal(&lib.store, "other", &["pending".into()]).unwrap();
        set_skill_tags_internal(&lib.store, "known", &["first".into()]).unwrap();
        reindex_from_metadata(&lib.store).unwrap();
        assert_eq!(actual_tags(&lib, "known"), ["first"]);

        let mut newer = json_at(&first);
        newer["tags"] = json!(["first", "later-device-edit"]);
        save(&first, &newer);
        fs::write(second, delayed).unwrap();
        reindex_from_metadata(&lib.store).unwrap();
        assert_eq!(actual_tags(&lib, "other"), ["pending"]);
        assert_eq!(actual_tags(&lib, "known"), ["first", "later-device-edit"]);
    }

    #[test]
    fn review16_global_rename_includes_delivered_tag_on_second_skill() {
        let lib = review10_deferred_library();
        with_second_skill(&lib);
        set_skill_tags_internal(&lib.store, "known", &["old".into()]).unwrap();
        reindex_from_metadata(&lib.store).unwrap();
        let other = metadata_dir().join("skills/other.json");
        let mut incoming = json_at(&other);
        incoming["tags"] = json!(["old", "unrelated"]);
        save(&other, &incoming);

        rename_tag_internal(&lib.store, "old", "new").unwrap();
        reindex_from_metadata(&lib.store).unwrap();
        assert_eq!(actual_tags(&lib, "known"), ["new"]);
        assert_eq!(actual_tags(&lib, "other"), ["new", "unrelated"]);
    }

    #[test]
    fn review16_record_before_folder_survives_next_preset_write() {
        let lib = review10_deferred_library();
        with_second_skill(&lib);
        let file = metadata_dir().join("skills/known.json");
        let folder = central_repo::skills_dir().join("known");
        let saved_folder = lib.tmp.path().join("folder-in-transit");
        let delayed = fs::read(&file).unwrap();
        fs::remove_file(&file).unwrap();
        fs::rename(&folder, &saved_folder).unwrap();
        set_skill_tags_internal(&lib.store, "known", &["owner-edit".into()]).unwrap();
        reindex_from_metadata(&lib.store).unwrap();
        assert!(lib.store.get_skill_by_id("known").unwrap().is_some());

        fs::write(&file, delayed).unwrap();
        reindex_from_metadata(&lib.store).unwrap();
        let row_present = lib.store.get_skill_by_id("known").unwrap().is_some();
        create_preset_internal(&lib.store, "unrelated", None, None).unwrap();
        fs::rename(saved_folder, &folder).unwrap();
        reindex_from_metadata(&lib.store).unwrap();
        assert_eq!(actual_tags(&lib, "known"), ["owner-edit"], "row={row_present}, file={}", file.exists());
    }

    #[cfg(windows)]
    #[test]
    fn review16_rename_retry_after_record_sharing_error_converges() {
        use std::os::windows::fs::OpenOptionsExt;
        let lib = review10_deferred_library();
        let (file, _) = change_tags_in_both_records(&lib);
        reindex_from_metadata(&lib.store).unwrap();
        let held = fs::OpenOptions::new().read(true).share_mode(1).open(&file).unwrap();
        let first = rename_tag_internal(&lib.store, "y", "renamed");
        drop(held);
        assert!(first.is_err());
        let retry = rename_tag_internal(&lib.store, "y", "renamed").unwrap();
        reindex_from_metadata(&lib.store).unwrap();
        assert_eq!(actual_tags(&lib, "known"), ["renamed", "x"], "retry affected={retry:?}");
    }

    #[test]
    fn review16_parking_repoint_preserves_unsupported_awaited_receipt() {
        let home = legacy_home();
        let old = old_library(&home);
        let library = moved_in_with_repoint_record(&home, &repoint_from(&old));
        let aside = library.join(".legacy-sync-records-awaited");
        let unsupported = br#"{"receipt_version":4,"legacy_root":"retained","unrecognized":true}"#;
        fs::write(&aside, unsupported).unwrap();
        assert!(!crate::core::sync_metadata::snapshot_here_or_arriving());

        let _opened = app_state::initialize_cli_store();
        let bytes = fs::read(&aside).unwrap();
        assert_eq!(String::from_utf8_lossy(&bytes), String::from_utf8_lossy(unsupported));
    }

    #[test]
    fn review16_parking_repoint_retains_both_current_awaited_ids() {
        let home = legacy_home();
        let old = old_library(&home);
        let library = moved_in_with_repoint_record(&home, &repoint_from(&old));
        let store = SkillStore::new(&central_repo::db_path()).unwrap();
        add(&store, git_skill("earlier", TEAM_URL));
        drop(store);
        let aside = library.join(".legacy-sync-records-awaited");
        let receipt = json!({
            "receipt_version": 4, "legacy_root": old.display().to_string(),
            "pending_sync_ids": ["earlier"]
        });
        save(&aside, &receipt);
        assert!(!crate::core::sync_metadata::snapshot_here_or_arriving());

        let _opened = app_state::initialize_cli_store();
        let remaining = central_repo::try_skills_awaiting_sync_records().unwrap();
        assert!(remaining.contains("foo") && remaining.contains("earlier"), "{remaining:?}");
    }

    /// A tag deletion that failed to write a record the database had already
    /// dropped the tag from: its retry finds no skill affected, and writes
    /// the record still (sm-2eo.7 R16).
    #[cfg(windows)]
    #[test]
    fn review16_delete_retry_after_record_sharing_error_converges() {
        use std::os::windows::fs::OpenOptionsExt;
        let lib = review10_deferred_library();
        let (file, _) = change_tags_in_both_records(&lib);
        reindex_from_metadata(&lib.store).unwrap();
        let held = fs::OpenOptions::new().read(true).share_mode(1).open(&file).unwrap();
        let first = crate::commands::skills::delete_tag_internal(&lib.store, "y");
        drop(held);
        assert!(first.is_err());
        let retry = crate::commands::skills::delete_tag_internal(&lib.store, "y").unwrap();
        reindex_from_metadata(&lib.store).unwrap();
        assert_eq!(actual_tags(&lib, "known"), ["x"], "retry affected={retry:?}");
    }

    /// One skill's tags set, a tag renamed, then another skill's tags set,
    /// while the second's record is away: the first's set retires once its
    /// record is read, so another device's later change of it stays, and
    /// the edits left keep their order for the second (sm-2eo.7 R16).
    #[test]
    fn review16_retired_set_keeps_the_order_of_the_edits_left() {
        let lib = review10_deferred_library();
        with_second_skill(&lib);
        let root = metadata_dir().join("skills");
        let (first, second) = (root.join("known.json"), root.join("other.json"));
        let mut delayed = json_at(&second);
        delayed["tags"] = json!(["x"]);
        fs::remove_file(&second).unwrap();
        set_skill_tags_internal(&lib.store, "known", &["a".into(), "x".into()]).unwrap();
        rename_tag_internal(&lib.store, "x", "y").unwrap();
        set_skill_tags_internal(&lib.store, "other", &["x".into()]).unwrap();
        reindex_from_metadata(&lib.store).unwrap();
        assert_eq!(actual_tags(&lib, "known"), ["a", "y"]);
        assert!(deferred_edits_path().is_file());

        let mut newer = json_at(&first);
        newer["tags"] = json!(["a", "remote", "y"]);
        save(&first, &newer);
        save(&second, &delayed);
        reindex_from_metadata(&lib.store).unwrap();
        assert_eq!(actual_tags(&lib, "known"), ["a", "remote", "y"]);
        assert_eq!(actual_tags(&lib, "other"), ["x"]);
        assert!(!deferred_edits_path().exists());
    }
}
