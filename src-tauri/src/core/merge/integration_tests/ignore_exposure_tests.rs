//! sm-clv: a snapshot restore brings back the snapshot's ignore files. A file
//! that only a rule added since keeps out of every backup stops the restore
//! before anything changes, and a restore that goes on lets nothing new into
//! a commit.

use super::local_only_files_tests::{files_in_head, read_file, stopped_restore, write_file};
use super::*;
use crate::commands::git_backup::run_sync_blocking;
use crate::core::git_credentials;

/// The bytes of every private file below. No Git object may ever hold them.
const SECRET: &str = "only copy 7f3c";
const PRIVATE: &str = "alpha/private.md";

fn add_rules(device: &Device, file: &str, rules: &str) {
    let existing = std::fs::read_to_string(device.skills.join(file)).unwrap_or_default();
    write_file(device, file, &format!("{existing}{rules}"));
}

/// A device whose ignore file `rules_file` held `older_rules` at its older
/// snapshot (no skill ignore file when empty) and gained `rules` since, with
/// `private` files on disk that no backup holds; and the older snapshot's tag.
fn device_with_private_files(
    env: &Env,
    rules_file: &str,
    older_rules: &str,
    rules: &str,
    private: &[&str],
) -> (Device, String) {
    let a = env.device_a();
    a.write_skill("skill-1", "alpha", "base content");
    a.commit("seed");
    if !older_rules.is_empty() {
        add_rules(&a, rules_file, older_rules);
        a.commit("older rules");
    }
    a.push();
    let older = git_backup::create_snapshot_tag_unlocked(&a.skills).unwrap();

    add_rules(&a, rules_file, rules);
    a.write_skill("skill-1", "alpha", "new content");
    a.commit("keep private files out");
    for file in private {
        write_file(&a, file, SECRET);
    }
    assert!(!git_backup::has_uncommitted_changes(&a.skills).unwrap(), "a private file is not ignored");
    (a, older)
}

/// Neither an object of the repository at `dir`, reachable or not, holds the
/// private bytes, nor does any commit name `path`.
fn assert_no_trace_of(path: &str, dir: &Path) {
    let objects = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["cat-file", "--batch-all-objects", "--batch"])
        .output()
        .unwrap();
    assert!(objects.status.success());
    let objects = String::from_utf8_lossy(&objects.stdout);
    assert!(!objects.contains(SECRET), "{} holds the private bytes", dir.display());

    let named = git(dir, &["rev-list", "--all", "--objects"]);
    assert!(!named.lines().any(|line| line.ends_with(&format!(" {path}"))), "{} names {path}", dir.display());
}

fn stopped_letting_in(device: &Device, tag: &str) -> String {
    let message = stopped_restore(device, tag);
    assert!(
        message.starts_with(
            "Restore stopped: the snapshot's ignore rules would let files that no backup holds \
             into the backup: "
        ),
        "{message}"
    );
    message
}

// ── a rule the snapshot lacks ──

#[test]
fn restore_stops_when_the_snapshot_lacks_the_rule_for_a_private_file() {
    for (rules_file, rule) in [("alpha/.gitignore", "private.md\n"), (".gitignore", "/alpha/private.md\n")] {
        let env = setup();
        let (a, older) = device_with_private_files(&env, rules_file, "", rule, &[PRIVATE]);

        let message = stopped_letting_in(&a, &older);

        assert!(message.contains(": alpha/private.md — "), "{rules_file}: {message}");
        assert_eq!(read_file(&a, PRIVATE), SECRET);

        std::fs::remove_file(a.skills.join(PRIVATE)).unwrap();
        git_backup::restore_snapshot_version_unlocked(&a.skills, &older).unwrap();
        assert_eq!(a.skill_md("alpha"), "base content");
    }
}

#[test]
fn restore_keeps_a_private_file_out_of_every_backup_when_the_snapshot_has_its_rule() {
    git_credentials::use_mock_keyring();
    for (rules_file, rule) in [("alpha/.gitignore", "private.md\n"), (".gitignore", "/alpha/private.md\n")] {
        let env = setup();
        let (a, older) = device_with_private_files(&env, rules_file, rule, "notes-*.md\n", &[PRIVATE]);

        let safety_tag = git_backup::restore_snapshot_version_unlocked(&a.skills, &older).unwrap();
        assert_eq!(a.skill_md("alpha"), "base content");
        run_sync_blocking(&a.store, &a.skills, "backup").unwrap();
        // Undo the restore, as the backup history offers.
        git_backup::restore_snapshot_version_unlocked(&a.skills, &safety_tag).unwrap();
        run_sync_blocking(&a.store, &a.skills, "backup").unwrap();

        assert_eq!(a.skill_md("alpha"), "new content");
        assert_eq!(read_file(&a, PRIVATE), SECRET);
        assert_no_trace_of(PRIVATE, &a.skills);
        assert_no_trace_of(PRIVATE, &env.remote);
    }
}

// ── the user's own excludes file (Codex #25) ──

/// Git reads a relative `core.excludesFile` from the library's top folder.
#[test]
fn restore_reads_the_excludes_file_the_library_names() {
    for relative in [true, false] {
        let env = setup();
        let a = env.device_a();
        a.write_skill("skill-1", "alpha", "base content");
        a.commit("seed");
        let older = git_backup::create_snapshot_tag_unlocked(&a.skills).unwrap();

        let excludes = a.skills.join(".git/info/private-excludes");
        std::fs::write(&excludes, format!("/{PRIVATE}\n")).unwrap();
        let setting = if relative {
            ".git/info/private-excludes".to_string()
        } else {
            excludes.to_str().unwrap().to_string()
        };
        git(&a.skills, &["config", "core.excludesFile", &setting]);
        a.write_skill("skill-1", "alpha", "new content");
        a.commit("new content");
        write_file(&a, PRIVATE, SECRET);
        assert!(!git_backup::has_uncommitted_changes(&a.skills).unwrap(), "{setting} keeps nothing out");

        git_backup::restore_snapshot_version_unlocked(&a.skills, &older).unwrap();

        assert_eq!(a.skill_md("alpha"), "base content", "{setting}");
        assert_eq!(read_file(&a, PRIVATE), SECRET);
        assert_no_trace_of(PRIVATE, &a.skills);
    }
}

// ── how rules match ──

#[test]
fn a_folder_rule_counts_for_the_files_below_the_folder() {
    let token = "alpha/cache/sub/token.json";
    {
        let env = setup();
        let (a, older) = device_with_private_files(&env, "alpha/.gitignore", "", "cache/\n", &[token]);
        let message = stopped_letting_in(&a, &older);
        assert!(message.contains(": alpha/cache/ — "), "{message}");
        assert_eq!(read_file(&a, token), SECRET);
    }

    let env = setup();
    let (a, older) =
        device_with_private_files(&env, "alpha/.gitignore", "cache/\n", "*.log\n", &[token]);
    git_backup::restore_snapshot_version_unlocked(&a.skills, &older).unwrap();
    assert_eq!(read_file(&a, token), SECRET);
    assert!(!files_in_head(&a).contains(&token.to_string()));
}

/// A `!` line lets a file back in, unless a rule keeps out a folder above it:
/// Git then never looks inside.
#[test]
fn a_negated_rule_lets_a_file_in_unless_its_folder_is_kept_out() {
    let keep = "alpha/data/keep.json";
    {
        let env = setup();
        let (a, older) =
            device_with_private_files(&env, "alpha/.gitignore", "*.json\n!keep.json\n", "keep.json\n", &[keep]);
        let message = stopped_letting_in(&a, &older);
        assert!(message.contains(": alpha/data/ — "), "{message}");
    }

    let env = setup();
    let (a, older) =
        device_with_private_files(&env, "alpha/.gitignore", "data/\n!data/keep.json\n", "*.json\n", &[keep]);
    git_backup::restore_snapshot_version_unlocked(&a.skills, &older).unwrap();
    assert_eq!(read_file(&a, keep), SECRET);
    assert!(!files_in_head(&a).contains(&keep.to_string()));
}

// ── oversized skills ──

/// A device whose skill "big" is above the size limit and kept out of the
/// backup, with its older snapshot from before "big" existed. With
/// `tracked_before`, that snapshot tracks a file inside the folder.
fn device_with_an_oversized_skill(env: &Env, tracked_before: bool) -> (Device, String) {
    git_backup::TEST_SKILL_SIZE_LIMIT.with(|limit| limit.set(Some(1024)));
    let a = env.device_a();
    a.write_skill("skill-1", "alpha", "base content");
    if tracked_before {
        write_file(&a, "big/old.md", "backed up once");
    }
    a.commit("seed");
    let older = git_backup::create_snapshot_tag_unlocked(&a.skills).unwrap();

    if tracked_before {
        // A folder that the index still holds is never kept out.
        std::fs::remove_dir_all(a.skills.join("big")).unwrap();
        a.commit("drop the old folder");
    }
    a.write_skill("skill-2", "big", "a big skill");
    write_file(&a, "big/data.bin", &SECRET.repeat(400));
    a.commit("a big skill");
    assert!(!files_in_head(&a).iter().any(|file| file.starts_with("big/")));
    (a, older)
}

#[test]
fn restore_keeps_an_oversized_skill_out_when_the_snapshot_never_tracked_it() {
    let env = setup();
    let (a, older) = device_with_an_oversized_skill(&env, false);

    git_backup::restore_snapshot_version_unlocked(&a.skills, &older).unwrap();

    assert_eq!(a.skill_md("big"), "a big skill");
    assert!(read_file(&a, ".gitignore").contains("/big/\n"));
    assert!(!files_in_head(&a).iter().any(|file| file.starts_with("big/") || file.contains("skill-2")));
}

/// Once the snapshot tracks a file in the folder, the restored library backs
/// the folder up: the oversized skill's local files would go with it.
#[test]
fn restore_stops_when_the_snapshot_tracks_a_file_in_an_oversized_skill() {
    let env = setup();
    let (a, older) = device_with_an_oversized_skill(&env, true);

    let message = stopped_letting_in(&a, &older);

    assert!(message.contains(".skills-manager/skills/skill-2.json"), "{message}");
    assert!(message.contains("big/"), "{message}");
    assert_eq!(a.skill_md("big"), "a big skill");
}

// ── the app's own lines ──

/// A snapshot from before the app's standard ignore lines, which tracks
/// compiled Python and an atomic-write leftover of its own.
#[test]
fn restore_puts_the_standard_ignore_lines_back_before_it_commits() {
    const DISPOSABLE: [&str; 3] = ["alpha/__pycache__/tool.cpython-312.pyc", "alpha/draft.tmp", "alpha/.DS_Store"];
    const OLD_COMPILED: &str = "alpha/__pycache__/old.cpython-312.pyc";
    const LEFTOVER: &str = ".skills-manager/skills/skill-1.json.tmp.0190";
    let env = setup();
    let a = env.device_a();
    a.write_skill("skill-1", "alpha", "base content");
    a.commit("seed");
    write_file(&a, ".gitignore", "# the user's own rules\n");
    write_file(&a, OLD_COMPILED, "old bytes");
    write_file(&a, LEFTOVER, "{}");
    git(&a.skills, &["add", "-A", "-f", ".gitignore", OLD_COMPILED, LEFTOVER]);
    git(&a.skills, &["commit", "-q", "-m", "an old backup"]);
    let older = git_backup::create_snapshot_tag_unlocked(&a.skills).unwrap();
    a.write_skill("skill-1", "alpha", "new content");
    a.commit("edit");
    for file in DISPOSABLE {
        write_file(&a, file, "can be made again");
    }

    git_backup::restore_snapshot_version_unlocked(&a.skills, &older).unwrap();

    let rules = read_file(&a, ".gitignore");
    for line in git_backup::STANDARD_IGNORES {
        assert!(rules.lines().any(|rule| rule == line), "{line} is missing: {rules}");
    }
    let head = files_in_head(&a);
    for file in DISPOSABLE.iter().chain([&OLD_COMPILED, &LEFTOVER]) {
        assert!(!head.contains(&file.to_string()), "{file} was committed");
    }
    for file in DISPOSABLE.iter().chain([&OLD_COMPILED]) {
        assert!(a.skills.join(file).exists(), "{file} is gone");
    }
    assert!(!a.skills.join(LEFTOVER).exists());
    assert!(!git_backup::has_uncommitted_changes(&a.skills).unwrap());
}
