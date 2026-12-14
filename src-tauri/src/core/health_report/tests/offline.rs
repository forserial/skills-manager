//! A report from the record asks no remote anything, even where the library
//! is a partial clone whose promisor remote git would fetch missing objects
//! from on demand.

use super::*;

#[test]
fn a_partial_clone_library_is_reported_without_fetching_a_missing_object() {
    git_credentials::use_mock_keyring();
    let lib = library();
    let store = &lib.store;
    let remote = lib.tmp.path().join("remote");
    write(&remote, "a/SKILL.md", "---\nname: a\n---\n");
    git(&remote, &["init", "-q", "-b", "main"]);
    git(&remote, &["config", "uploadpack.allowFilter", "true"]);
    commit(&remote, "b/SKILL.md", "---\nname: b\n---\n");

    // The library holds every commit but no tree, and nothing checked out:
    // reading its status needs trees only the promisor remote has.
    let dir = central_repo::skills_dir();
    git(
        lib.tmp.path(),
        &[
            "clone",
            "-q",
            "--filter=tree:0",
            "--no-checkout",
            &file_url(&remote),
            &dir.to_string_lossy(),
        ],
    );
    let host = CountingHost::start();
    git(&dir, &["remote", "set-url", "origin", &host.url("backup")]);

    let (report, _, _) = health(store, false);
    plain(store);

    assert!(!report.checked);
    assert_eq!(
        host.connections(),
        0,
        "a report from the record fetched from the promisor remote"
    );
}
