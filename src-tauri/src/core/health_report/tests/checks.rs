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
