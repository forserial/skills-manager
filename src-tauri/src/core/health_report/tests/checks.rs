//! `health --check`: what it reads, and a check whose outcome could not be
//! kept.

use super::*;

/// A local HTTP host that answers every request with [`advertisement`], and
/// counts the connections it is sent.
fn counting_advertising_host() -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/owner/skills.git", listener.local_addr().unwrap());
    let connections = Arc::new(AtomicUsize::new(0));
    let counted = connections.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            counted.fetch_add(1, Ordering::SeqCst);
            read_request(&mut stream);
            let _ = stream.write_all(&advertisement());
        }
    });
    (url, connections)
}

/// Skills from one repository share its remote reads, as a check of every
/// skill does.
#[test]
fn skills_from_one_repository_share_one_read_of_it() {
    let lib = library();
    let store = &lib.store;
    let (url, connections) = counting_advertising_host();
    add(store, git_skill("a", &url));
    health(store, true);
    let one_skill = connections.swap(0, Ordering::SeqCst);
    assert!(one_skill > 0);

    add(store, git_skill("b", &url));
    add(store, git_skill("c", &url));
    let (report, _, _) = health(store, true);
    assert_eq!(report.updates.counts[&SkillState::UpToDate], 3);
    assert_eq!(connections.load(Ordering::SeqCst), one_skill);
}

/// What one read of a repository found about its unchanged subtrees is kept
/// once for all its skills, not once per skill: a check of a monorepo's N
/// skills holds N pairs, not N².
#[test]
fn skills_from_one_repository_share_what_its_read_found() {
    let lib = library();
    let store = &lib.store;
    let (url, _) = counting_advertising_host();
    let skills: Vec<SkillRecord> = ["a", "b", "c"]
        .into_iter()
        .map(|id| git_skill(id, &url))
        .collect();
    for skill in &skills {
        add(store, skill.clone());
    }

    let prefetched = cmd::prefetch_skill_remotes(store, &skills, true, None);
    assert_eq!(prefetched.len(), 3);
    assert!(prefetched["a"].shares_unchanged_with(&prefetched["b"]));
    assert!(prefetched["a"].shares_unchanged_with(&prefetched["c"]));
}

/// A check whose outcome the database refused to keep is no all-clear: the
/// record still says what an older check found.
#[test]
fn a_check_whose_outcome_could_not_be_kept_needs_the_owner() {
    let lib = library();
    let store = &lib.store;
    let (url, _) = counting_advertising_host();
    add(store, git_skill("a", &url));
    store
        .conn
        .lock()
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER refuse_checks BEFORE UPDATE ON skills
             BEGIN SELECT RAISE(ABORT, 'database or disk is full'); END;",
        )
        .unwrap();

    let (_, json, exit_code) = health(store, true);
    assert_eq!(exit_code, 3, "{json}");
    assert_eq!(json["needs_owner"], true);
    let unrecorded = &json["updates"]["unrecorded_checks"];
    assert_eq!(unrecorded[0]["id"], "a", "{json}");
    let error = unrecorded[0]["error"].as_str().unwrap();
    assert!(error.contains("database or disk is full"), "{error}");
    let text = health_cli::run(store, true, false).unwrap().output;
    assert!(text.contains("could not be recorded"), "{text}");
}

/// A local HTTP host that runs `meanwhile` on every request, as another
/// writer would while the check reads the remote, then answers `answer`.
fn host_meanwhile(answer: Vec<u8>, meanwhile: impl Fn() + Send + 'static) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/owner/skills.git", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            read_request(&mut stream);
            meanwhile();
            let _ = stream.write_all(&answer);
        }
    });
    url
}

/// Runs `sql` on the library's database from a connection of its own.
fn another_writer(sql: String) -> impl Fn() + Send + 'static {
    let db = central_repo::db_path();
    move || {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.busy_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        conn.execute_batch(&sql).unwrap();
    }
}

/// Another writer that touched the skill while its remote was read says
/// nothing of whether this check's own outcome was kept.
#[test]
fn a_refused_check_is_unrecorded_though_another_writer_touched_the_skill() {
    let lib = library();
    let store = &lib.store;
    let refusal =
        b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    let url = host_meanwhile(
        refusal.to_vec(),
        another_writer(
            "UPDATE skills SET last_checked_at = last_checked_at + 1 WHERE id = 'a';".into(),
        ),
    );
    add(store, git_skill("a", &url));
    store
        .conn
        .lock()
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER refuse_failures BEFORE UPDATE ON skills
             WHEN NEW.last_check_error IS NOT NULL
             BEGIN SELECT RAISE(ABORT, 'database or disk is full'); END;",
        )
        .unwrap();

    let (report, json, exit_code) = health(store, true);
    assert!(
        stored(store, "a").last_checked_at > Some(1),
        "the other writer never ran"
    );
    assert_eq!(report.updates.unrecorded_checks.len(), 1, "{json}");
    assert_eq!(exit_code, 3);
}

/// A skill pointed at another source while its old one was read is checked
/// against the source it reads now, not skipped as though it were checked.
#[test]
fn a_skill_repointed_during_the_read_is_checked_at_its_new_source() {
    let lib = library();
    let store = &lib.store;
    let new_source = advertising_host();
    let old_source = host_meanwhile(
        advertisement(),
        another_writer(format!(
            "UPDATE skills SET source_ref = '{new_source}', source_ref_resolved = '{new_source}' \
             WHERE id = 'a';"
        )),
    );
    add(
        store,
        SkillRecord {
            remote_revision: None,
            update_status: "unknown".to_string(),
            ..git_skill("a", &old_source)
        },
    );

    let (report, json, exit_code) = health(store, true);
    let checked = stored(store, "a");
    assert_eq!(
        checked.source_ref_resolved.as_deref(),
        Some(new_source.as_str())
    );
    assert!(checked.last_checked_at > Some(1), "{json}");
    assert_eq!(checked.remote_revision.as_deref(), Some(REVISION));
    assert_eq!(report.updates.counts[&SkillState::UpToDate], 1, "{json}");
    assert_eq!(exit_code, 0);
}

/// What a read of the remote found answers only for the folder and revision
/// it compared: a skill moved since to another folder of the same branch is
/// compared again, never judged by the folder it left.
#[test]
fn a_skill_moved_to_another_folder_of_its_branch_is_compared_again() {
    let lib = library();
    let store = &lib.store;
    let upstream = lib.tmp.path().join("upstream");
    fs::create_dir_all(&upstream).unwrap();
    git(&upstream, &["init", "-q"]);
    write(&upstream, "skills/a/SKILL.md", "---\nname: a\n---\na\n");
    let first = commit(&upstream, "skills/b/SKILL.md", "---\nname: b\n---\nb\n");
    commit(&upstream, "README.md", "only the readme\n");
    let url = file_url(&upstream);
    add(
        store,
        SkillRecord {
            source_revision: Some(first.clone()),
            remote_revision: Some(first.clone()),
            update_status: "unknown".to_string(),
            ..git_skill("a", &url)
        },
    );

    let read_for_folder_a = cmd::prefetch_skill_remote(store, "a", true, None);
    store
        .update_skill_source_metadata("a", Some(&url), Some("skills/b"), None, Some(&first))
        .unwrap();
    let checked = check_one(store, "a", read_for_folder_a, None).unwrap();

    assert!(matches!(checked, Checked::Recorded));
    assert_eq!(stored(store, "a").update_status, "up_to_date");
}

/// A source that cannot be read as one is reported as such, not as a
/// source that moved on every read.
#[test]
fn a_source_that_cannot_be_parsed_is_reported_for_what_it_is() {
    let lib = library();
    let store = &lib.store;
    add(
        store,
        SkillRecord {
            source_type: "skillssh".to_string(),
            source_ref: Some("no-separator".to_string()),
            source_ref_resolved: None,
            source_subpath: None,
            ..git_skill("odd", TEAM_URL)
        },
    );

    let (_, json, exit_code) = health(store, true);

    assert_eq!(exit_code, 3, "{json}");
    let error = json["updates"]["unrecorded_checks"][0]["error"]
        .as_str()
        .unwrap();
    assert!(
        error.contains("Invalid skills.sh source reference"),
        "{error}"
    );
}

/// A read made for a skill installed from a repository's root answers only
/// for the revision it was made at: an update that lands while the read is
/// in flight is never turned back into an update to the older head.
#[test]
fn a_root_skill_updated_while_its_read_is_in_flight_stays_up_to_date() {
    let lib = library();
    let store = &lib.store;
    let upstream = lib.tmp.path().join("upstream");
    fs::create_dir_all(&upstream).unwrap();
    git(&upstream, &["init", "-q"]);
    let first = commit(&upstream, "SKILL.md", "---\nname: root\n---\nv1\n");
    let url = file_url(&upstream);
    add(
        store,
        SkillRecord {
            source_subpath: None,
            source_revision: Some(first.clone()),
            remote_revision: Some(first.clone()),
            ..git_skill("root", &url)
        },
    );

    let read_at_first = cmd::prefetch_skill_remote(store, "root", true, None);
    let second = commit(&upstream, "SKILL.md", "---\nname: root\n---\nv2\n");
    store.update_skill_source_revision("root", &second).unwrap();
    store
        .update_skill_check_state("root", Some(&second), "up_to_date", None)
        .unwrap();
    let checked = check_one(store, "root", read_at_first, None).unwrap();

    assert!(matches!(checked, Checked::Recorded));
    let after = stored(store, "root");
    assert_eq!(after.update_status, "up_to_date");
    assert_eq!(after.remote_revision.as_deref(), Some(second.as_str()));
}

/// A root skill of `url`, `id`, installed at `revision` and up to date then.
fn root_skill_at(store: &SkillStore, id: &str, url: &str, revision: &str) -> SkillRecord {
    let skill = SkillRecord {
        source_subpath: None,
        source_revision: Some(revision.to_string()),
        remote_revision: Some(revision.to_string()),
        ..git_skill(id, url)
    };
    add(store, skill.clone());
    skill
}

/// A read a check of every skill shares across the root skills of one
/// repository answers for each skill at its own revision only: a peer's
/// revision never vouches for a skill that has moved to it since.
#[test]
fn batched_read_is_bound_to_each_root_skills_own_revision() {
    let lib = library();
    let store = &lib.store;
    let upstream = lib.tmp.path().join("upstream");
    fs::create_dir_all(&upstream).unwrap();
    git(&upstream, &["init", "-q"]);
    let first = commit(&upstream, "SKILL.md", "---\nname: root\n---\nv1\n");
    let second = commit(&upstream, "SKILL.md", "---\nname: root\n---\nv2\n");
    git(&upstream, &["reset", "-q", "--hard", &first]);
    let url = file_url(&upstream);
    let target = root_skill_at(store, "target", &url, &first);
    let peer = root_skill_at(store, "peer", &url, &second);

    let mut reads = cmd::prefetch_skill_remotes(store, &[target, peer], true, None);
    store
        .update_skill_source_revision("target", &second)
        .unwrap();
    store
        .update_skill_check_state("target", Some(&second), "up_to_date", None)
        .unwrap();
    git(&upstream, &["reset", "-q", "--hard", &second]);
    let checked = check_one(store, "target", reads.remove("target"), None).unwrap();

    assert!(matches!(checked, Checked::Recorded));
    let after = stored(store, "target");
    assert_eq!(after.source_revision.as_deref(), Some(second.as_str()));
    assert_eq!(after.update_status, "up_to_date");
    assert_eq!(after.remote_revision.as_deref(), Some(second.as_str()));
}

/// Of two checks of one root skill, the one read first and recorded last
/// never turns back what the later read found.
#[test]
fn earlier_check_cannot_clear_a_newer_root_update() {
    let lib = library();
    let store = &lib.store;
    let upstream = lib.tmp.path().join("upstream");
    fs::create_dir_all(&upstream).unwrap();
    git(&upstream, &["init", "-q"]);
    let first = commit(&upstream, "SKILL.md", "---\nname: root\n---\nv1\n");
    let url = file_url(&upstream);
    root_skill_at(store, "root", &url, &first);

    let earlier = cmd::prefetch_skill_remote(store, "root", true, None);
    let second = commit(&upstream, "SKILL.md", "---\nname: root\n---\nv2\n");
    let later = cmd::prefetch_skill_remote(store, "root", true, None);
    check_one(store, "root", later, None).unwrap();
    assert_eq!(stored(store, "root").update_status, "update_available");
    let checked = check_one(store, "root", earlier, None).unwrap();

    assert!(matches!(checked, Checked::Recorded));
    let after = stored(store, "root");
    assert_eq!(after.source_revision.as_deref(), Some(first.as_str()));
    assert_eq!(after.update_status, "update_available");
    assert_eq!(after.remote_revision.as_deref(), Some(second.as_str()));
}

/// An upstream repository with one commit of a root skill, and its address.
fn root_upstream(lib: &Library) -> (PathBuf, String, String) {
    let upstream = lib.tmp.path().join("upstream");
    fs::create_dir_all(&upstream).unwrap();
    git(&upstream, &["init", "-q"]);
    let first = commit(&upstream, "SKILL.md", "---\nname: root\n---\nv1\n");
    let url = file_url(&upstream);
    (upstream, url, first)
}

/// Of two checks of every skill that read one root skill as it was, the
/// one that read the newer head and writes last is never thrown away.
#[test]
fn a_newer_read_of_a_check_of_all_survives_an_older_one_written_first() {
    let lib = library();
    let store = &lib.store;
    let (upstream, url, first) = root_upstream(&lib);
    let skill = root_skill_at(store, "root", &url, &first);

    let mut older = cmd::prefetch_skill_remotes(store, std::slice::from_ref(&skill), true, None);
    let second = commit(&upstream, "SKILL.md", "---\nname: root\n---\nv2\n");
    let mut newer = cmd::prefetch_skill_remotes(store, &[skill], true, None);
    cmd::check_prefetched_skill(store, "root", true, None, older.remove("root")).unwrap();
    let checked = cmd::check_prefetched_skill(store, "root", true, None, newer.remove("root"));

    assert!(checked.is_ok(), "{:?}", checked.err());
    let after = stored(store, "root");
    assert_eq!(after.remote_revision.as_deref(), Some(second.as_str()));
    assert_eq!(after.update_status, "update_available");
}

/// Set by [`wait_for_the_write_lock`] once a write had to wait.
static WRITE_WAITED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// A busy handler that notes a write waited, then waits a little and tries
/// again.
fn wait_for_the_write_lock(attempts: i32) -> bool {
    WRITE_WAITED.store(true, Ordering::SeqCst);
    std::thread::sleep(std::time::Duration::from_millis(20));
    attempts < 500
}

/// A check `skills check` runs, which read the row before a newer check
/// wrote and writes once that one is done, never overwrites what the newer
/// one found.
#[test]
fn a_check_waiting_to_write_never_overwrites_a_newer_one() {
    let lib = library();
    let store = &lib.store;
    let (upstream, url, first) = root_upstream(&lib);
    root_skill_at(store, "root", &url, &first);
    commit(&upstream, "SKILL.md", "---\nname: root\n---\nv2\n");
    WRITE_WAITED.store(false, Ordering::SeqCst);
    store
        .conn
        .lock()
        .unwrap()
        .busy_handler(Some(wait_for_the_write_lock))
        .unwrap();

    // A newer check holds the database's write lock until the CLI's check
    // waits for it, reads the newer head, and records it.
    let db = central_repo::db_path();
    let (holding, held) = std::sync::mpsc::channel();
    let newer = std::thread::spawn({
        let upstream = upstream.clone();
        move || {
            let conn = rusqlite::Connection::open(&db).unwrap();
            conn.execute_batch("BEGIN IMMEDIATE").unwrap();
            holding.send(()).unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            while !WRITE_WAITED.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            let third = commit(&upstream, "SKILL.md", "---\nname: root\n---\nv3\n");
            conn.execute(
                "UPDATE skills SET remote_revision = ?1, update_status = 'update_available',
                 last_checked_at = 99 WHERE id = 'root'",
                [&third],
            )
            .unwrap();
            conn.execute_batch("COMMIT").unwrap();
            third
        }
    });
    held.recv().unwrap();
    let _ = cmd::check_skill_update_internal(store, "root", true, None);
    let third = newer.join().unwrap();

    let after = stored(store, "root");
    assert_eq!(after.remote_revision.as_deref(), Some(third.as_str()));
    assert_eq!(after.update_status, "update_available");
}

/// The same for the check of every skill the app runs as it starts, with
/// no force: a read already made is never thrown away because an older one
/// renewed the skill's check first.
#[test]
fn a_newer_read_of_a_default_check_of_all_survives_an_older_one_written_first() {
    let lib = library();
    let store = &lib.store;
    let (upstream, url, first) = root_upstream(&lib);
    // Last checked long ago: its check is due.
    let skill = root_skill_at(store, "root", &url, &first);

    let mut older = cmd::prefetch_skill_remotes(store, std::slice::from_ref(&skill), false, None);
    let second = commit(&upstream, "SKILL.md", "---\nname: root\n---\nv2\n");
    let mut newer = cmd::prefetch_skill_remotes(store, &[skill], false, None);
    assert!(newer.contains_key("root"), "the second check made no read");
    cmd::check_prefetched_skill(store, "root", false, None, older.remove("root")).unwrap();
    let checked = cmd::check_prefetched_skill(store, "root", false, None, newer.remove("root"));

    assert!(checked.is_ok(), "{:?}", checked.err());
    let after = stored(store, "root");
    assert_eq!(after.remote_revision.as_deref(), Some(second.as_str()));
    assert_eq!(after.update_status, "update_available");
}

/// A read of `root`'s remote, after which another check records first.
fn read_then_lose_the_race(
    store: &SkillStore,
    reads: &AtomicUsize,
) -> Option<cmd::PrefetchedRemote> {
    reads.fetch_add(1, Ordering::SeqCst);
    let read = cmd::prefetch_skill_remote(store, "root", true, None);
    store
        .conn
        .lock()
        .unwrap()
        .execute(
            "UPDATE skills SET last_checked_at = last_checked_at + 1 WHERE id = 'root'",
            [],
        )
        .unwrap();
    read
}

/// A check that loses to another after every read reads the remote only as
/// often as it can write what it read: never once more, only to throw the
/// read away.
#[test]
fn a_check_that_keeps_losing_reads_no_more_than_it_can_write() {
    let lib = library();
    let store = &lib.store;
    let (_, url, first) = root_upstream(&lib);
    root_skill_at(store, "root", &url, &first);
    let reads = AtomicUsize::new(0);
    let first_read = read_then_lose_the_race(store, &reads);

    let checked = cmd::check_with_reads(
        store,
        "root",
        true,
        first_read,
        || RepoLock::acquire_foreground("check skill update").map_err(AppError::db),
        || read_then_lose_the_race(store, &reads),
    );

    assert!(checked.is_err());
    assert_eq!(reads.load(Ordering::SeqCst), cmd::CHECK_READS);
}

#[test]
fn a_health_check_that_keeps_losing_reads_no_more_than_it_can_write() {
    let lib = library();
    let store = &lib.store;
    let (_, url, first) = root_upstream(&lib);
    root_skill_at(store, "root", &url, &first);
    let reads = AtomicUsize::new(0);
    let first_read = read_then_lose_the_race(store, &reads);

    let checked = check_one_with_reads(store, "root", first_read, || {
        read_then_lose_the_race(store, &reads)
    })
    .unwrap();

    assert!(matches!(checked, Checked::Unrecorded(_)));
    assert_eq!(reads.load(Ordering::SeqCst), REMOTE_READS);
}
