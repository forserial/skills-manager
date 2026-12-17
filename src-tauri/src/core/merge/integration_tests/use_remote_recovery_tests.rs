//! sm-wm7: "Use remote" moves the local skill folder aside instead of deleting
//! it, so a file saved after its check is never lost: not before the move, not
//! through a handle still open after it, and not while a failure is undone.
//! Every test runs over each shape the local and the remote path can take.

use std::panic::{AssertUnwindSafe, catch_unwind};

use super::local_only_files_tests::{library_files, records_of, resolve};
use super::*;
use crate::core::fail_points;
use crate::core::local_only_files::{recover_use_remote_unlocked, use_remote_hooks};

const RECOVERY_ROOT: &str = ".sm-use-remote-recovery";
const LATE: &str = "saved late";

/// Where the skill is on this device and where the remote side has it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Shape {
    /// The remote side deleted it.
    Deleted,
    SamePath,
    /// The remote folder is inside the local one's path.
    RemoteInside,
    /// The local folder is inside the remote one's path, which is taken here,
    /// so the remote copy goes to a free path beside it.
    LocalInside,
    Elsewhere,
}

const SHAPES: [Shape; 5] =
    [Shape::Deleted, Shape::SamePath, Shape::RemoteInside, Shape::LocalInside, Shape::Elsewhere];
const SHAPES_WITH_A_REMOTE_COPY: [Shape; 4] =
    [Shape::SamePath, Shape::RemoteInside, Shape::LocalInside, Shape::Elsewhere];

impl Shape {
    fn local(self) -> &'static str {
        match self {
            Shape::LocalInside => "alpha/beta",
            _ => "alpha",
        }
    }

    fn remote(self) -> Option<&'static str> {
        match self {
            Shape::Deleted => None,
            Shape::SamePath => Some("alpha"),
            Shape::RemoteInside => Some("alpha/beta"),
            Shape::LocalInside => Some("alpha"),
            Shape::Elsewhere => Some("beta"),
        }
    }
}

/// A device with a pending conflict over "skill-1": edited here at
/// `shape.local()`, moved and edited (or deleted) on the other device.
fn conflict(env: &Env, shape: Shape) -> Device {
    let local = shape.local();
    let a = env.device_a();
    a.write_skill("skill-1", local, "base content");
    a.commit("seed");
    a.push();

    let b = env.device_b();
    b.activate();
    match shape.remote() {
        None => b.remove_skill("skill-1", local),
        Some(remote) => {
            if remote != local {
                let moving = b.base.join("moving");
                std::fs::rename(b.skills.join(local), &moving).unwrap();
                if let Some(parent) = Path::new(local).parent().filter(|p| !p.as_os_str().is_empty()) {
                    std::fs::remove_dir(b.skills.join(parent)).unwrap();
                }
                let to = b.skills.join(remote);
                std::fs::create_dir_all(to.parent().unwrap()).unwrap();
                std::fs::rename(&moving, &to).unwrap();
            }
            b.write_skill("skill-1", remote, "edited on B");
        }
    }
    b.commit("change on B");
    b.push();

    a.activate();
    a.write_skill("skill-1", local, "edited on A");
    a.commit("edit on A");
    a.pull();
    assert_eq!(a.store.list_pending_conflicts().unwrap().len(), 1, "{shape:?}");
    a
}

fn record_bytes(device: &Device) -> Vec<u8> {
    std::fs::read(device.skills.join(".skills-manager/skills/skill-1.json")).unwrap()
}

fn recovery_root(device: &Device) -> PathBuf {
    device.base.join(RECOVERY_ROOT)
}

/// What a "Use remote" that failed and was undone must leave: the local folder
/// and its record as they were, no remote copy, no staged or set-aside copy,
/// and the conflict pending.
fn assert_local_version_kept(a: &Device, shape: Shape, record_before: &[u8]) {
    assert_eq!(a.skill_md(shape.local()), "edited on A", "{shape:?}");
    assert_eq!(record_bytes(a), record_before, "{shape:?}: the record was not put back");
    assert!(
        !library_files(a).values().any(|content| content == "edited on B"),
        "{shape:?}: the remote copy is still in the library"
    );
    assert!(!recovery_root(a).exists(), "{shape:?}: a set-aside copy is left");
    let staged = std::fs::read_dir(&a.base)
        .unwrap()
        .flatten()
        .any(|entry| entry.file_name().to_string_lossy().starts_with(".sm-resolve-"));
    assert!(!staged, "{shape:?}: the staged copy is left");
    assert_eq!(a.store.list_pending_conflicts().unwrap().len(), 1, "{shape:?}");
    git(&a.skills, &["rev-parse", "--verify", &conflict_ref("skill-1")]);
}

/// What a "Use remote" that went through must leave.
fn assert_remote_version_in_place(a: &Device, shape: Shape) {
    a.reindex();
    match shape.remote() {
        None => {
            assert!(a.meta_of("skill-1").is_none(), "{shape:?}");
            assert!(!a.skills.join(shape.local()).join("SKILL.md").exists(), "{shape:?}");
        }
        Some(_) => {
            let meta = a.meta_of("skill-1").unwrap();
            assert_eq!(a.skill_md(&meta.path), "edited on B", "{shape:?}");
        }
    }
    assert!(a.store.list_pending_conflicts().unwrap().is_empty(), "{shape:?}");
    assert!(!git_backup::has_uncommitted_changes(&a.skills).unwrap(), "{shape:?}");
}

/// The folder a message says something is kept at. What follows a path in a
/// message starts with "; " or ": ", which no Windows drive letter does.
fn kept_at(message: &str) -> PathBuf {
    let (_, path) = message.rsplit_once("kept at ").unwrap_or_else(|| panic!("{message}"));
    let path = path.split("; ").next().unwrap().split(": ").next().unwrap();
    PathBuf::from(path.trim())
}

/// Whether a file named `name` holding `content` is in `dir` or below.
fn holds(dir: &Path, name: &str, content: &str) -> bool {
    walkdir::WalkDir::new(dir).into_iter().flatten().any(|entry| {
        entry.file_name() == name
            && std::fs::read_to_string(entry.path()).is_ok_and(|text| text == content)
    })
}

/// The path that the skill's record names right now.
fn recorded_path(skills_dir: &Path) -> String {
    let record = std::fs::read(skills_dir.join(".skills-manager/skills/skill-1.json")).unwrap();
    serde_json::from_slice::<SkillMetaFile>(&record).unwrap().path
}

// ── a file saved after the check ──

/// Saved into the local folder before it moves: "Use remote" stops, and a
/// retry once the file is gone goes through and leaves no copy behind.
#[test]
fn use_remote_stops_for_a_file_saved_after_its_check() {
    for shape in SHAPES {
        let env = setup();
        let a = conflict(&env, shape);
        let (record_before, records_before) = (record_bytes(&a), records_of(&a));

        let hook = use_remote_hooks::on("use_remote.before_park", |folder| {
            std::fs::write(folder.join("late.md"), LATE).unwrap();
        });
        let message = format!("{:#}", resolve(&a, ResolveAction::UseRemote).unwrap_err());
        drop(hook);

        let late = format!("{}/late.md", shape.local());
        assert!(message.contains("files that no backup holds"), "{shape:?}: {message}");
        assert!(message.contains(&late), "{shape:?}: {message}");
        assert_eq!(std::fs::read_to_string(a.skills.join(&late)).unwrap(), LATE, "{shape:?}");
        std::fs::remove_file(a.skills.join(&late)).unwrap();
        assert_local_version_kept(&a, shape, &record_before);
        assert_eq!(records_of(&a), records_before, "{shape:?}");

        resolve(&a, ResolveAction::UseRemote).unwrap();
        assert_remote_version_in_place(&a, shape);
        assert!(!recovery_root(&a).exists(), "{shape:?}: the set-aside copy is left");
    }
}

/// Written through a handle still open once the folder has moved and been
/// checked: the resolution goes through, and the copy with the new file is
/// kept and named. The next start leaves it alone.
#[test]
fn use_remote_keeps_the_local_copy_when_a_file_is_written_into_it_after_the_check() {
    for shape in SHAPES {
        let env = setup();
        let a = conflict(&env, shape);

        let hook = use_remote_hooks::on("use_remote.after_check", |parked| {
            std::fs::write(parked.join("late.md"), LATE).unwrap();
        });
        let message = format!("{:#}", resolve(&a, ResolveAction::UseRemote).unwrap_err());
        drop(hook);

        assert!(message.contains("files that no backup holds"), "{shape:?}: {message}");
        let kept = kept_at(&message);
        assert_eq!(std::fs::read_to_string(kept.join("late.md")).unwrap(), LATE, "{shape:?}");
        assert_eq!(std::fs::read_to_string(kept.join("SKILL.md")).unwrap(), "edited on A", "{shape:?}");
        assert_remote_version_in_place(&a, shape);

        recover_use_remote_unlocked(&a.skills);
        assert!(kept.join("late.md").exists(), "{shape:?}: the next start removed a kept copy");
    }
}

// ── a failure undone ──

/// A folder made again at the local path before the undo: neither it nor the
/// local copy is lost, and the message says where the one that could not go
/// back is.
#[test]
fn an_undone_use_remote_keeps_a_folder_made_again_at_the_local_path() {
    for shape in SHAPES {
        let env = setup();
        let a = conflict(&env, shape);
        let local = shape.local();

        let failure = fail_points::arm("resolve.commit");
        let hook = use_remote_hooks::on("use_remote.before_roll_back", move |skills_dir| {
            let folder = skills_dir.join(local);
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::write(folder.join("new.md"), LATE).unwrap();
        });
        let message = format!("{:#}", resolve(&a, ResolveAction::UseRemote).unwrap_err());
        drop((failure, hook));

        assert!(message.contains("injected failure: resolve.commit"), "{shape:?}: {message}");
        assert!(message.contains("kept at"), "{shape:?}: {message}");
        let (library, kept) = (a.skills.as_path(), recovery_root(&a));
        assert!(holds(library, "new.md", LATE) || holds(&kept, "new.md", LATE), "{shape:?}");
        assert!(
            holds(&library.join(local), "SKILL.md", "edited on A") || holds(&kept, "SKILL.md", "edited on A"),
            "{shape:?}"
        );
        assert_eq!(a.store.list_pending_conflicts().unwrap().len(), 1, "{shape:?}");
    }
}

/// A file written into the remote copy before the undo stays, in the remote
/// copy taken out of the library, and the local version is back.
#[test]
fn an_undone_use_remote_keeps_a_file_written_into_the_remote_copy() {
    for shape in SHAPES_WITH_A_REMOTE_COPY {
        let env = setup();
        let a = conflict(&env, shape);
        let record_before = record_bytes(&a);

        let failure = fail_points::arm("resolve.commit");
        let hook = use_remote_hooks::on("use_remote.before_roll_back", |skills_dir| {
            let folder = skills_dir.join(recorded_path(skills_dir));
            std::fs::write(folder.join("new.md"), LATE).unwrap();
        });
        let message = format!("{:#}", resolve(&a, ResolveAction::UseRemote).unwrap_err());
        drop((failure, hook));

        let kept = kept_at(&message);
        assert_eq!(std::fs::read_to_string(kept.join("new.md")).unwrap(), LATE, "{shape:?}: {message}");
        assert_eq!(std::fs::read_to_string(kept.join("SKILL.md")).unwrap(), "edited on B", "{shape:?}");
        assert_eq!(a.skill_md(shape.local()), "edited on A", "{shape:?}");
        assert_eq!(record_bytes(&a), record_before, "{shape:?}");
        assert_eq!(a.store.list_pending_conflicts().unwrap().len(), 1, "{shape:?}");
    }
}

// ── each step that can fail ──

fn assert_failure_at_keeps_the_local_version(point: &'static str, shapes: &[Shape]) {
    for &shape in shapes {
        let env = setup();
        let a = conflict(&env, shape);
        let record_before = record_bytes(&a);

        let failure = fail_points::arm(point);
        let message = format!("{:#}", resolve(&a, ResolveAction::UseRemote).unwrap_err());
        drop(failure);

        assert!(message.contains(&format!("injected failure: {point}")), "{shape:?}: {message}");
        assert_local_version_kept(&a, shape, &record_before);
    }
}

#[test]
fn use_remote_that_cannot_move_the_local_folder_aside_keeps_the_local_version() {
    assert_failure_at_keeps_the_local_version("use_remote.park", &SHAPES);
}

/// sm-ifw: with overlapping paths too.
#[test]
fn use_remote_that_cannot_write_the_record_keeps_the_local_version() {
    assert_failure_at_keeps_the_local_version("resolve.write_meta", &SHAPES_WITH_A_REMOTE_COPY);
}

#[test]
fn use_remote_that_cannot_place_the_remote_copy_keeps_the_local_version() {
    assert_failure_at_keeps_the_local_version("resolve.place", &SHAPES_WITH_A_REMOTE_COPY);
}

#[test]
fn use_remote_whose_commit_fails_keeps_the_local_version() {
    assert_failure_at_keeps_the_local_version("resolve.commit", &SHAPES);
}

// ── what the copy set aside may hold ──

/// Only the app's standard ignore lines make a file disposable, matched by the
/// path it had in the library: a line anchored at the library's root does not
/// match inside a skill, and a rule of the user's own is no backup either.
#[test]
fn the_local_copy_may_hold_only_files_that_the_standard_ignore_lines_match() {
    let env = setup();
    let shape = Shape::Elsewhere;
    let a = conflict(&env, shape);
    std::fs::write(a.skills.join(".git/info/exclude"), "*.secret\n").unwrap();

    for kept_file in [".notes.staged-1/keep.md", "token.secret"] {
        let hook = use_remote_hooks::on("use_remote.after_park", move |parked| {
            let file = parked.join(kept_file);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, LATE).unwrap();
        });
        let message = format!("{:#}", resolve(&a, ResolveAction::UseRemote).unwrap_err());
        drop(hook);

        assert!(message.contains(&format!("alpha/{kept_file}")), "{message}");
        assert_eq!(std::fs::read_to_string(a.skills.join("alpha").join(kept_file)).unwrap(), LATE);
        assert!(!recovery_root(&a).exists());
        let top = kept_file.split('/').next().unwrap();
        let _ = std::fs::remove_dir_all(a.skills.join("alpha").join(top));
        let _ = std::fs::remove_file(a.skills.join("alpha").join(top));
    }

    let hook = use_remote_hooks::on("use_remote.after_park", |parked| {
        for file in ["__pycache__/tool.cpython-312.pyc", "draft.tmp", ".DS_Store"] {
            let file = parked.join(file);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, "can be made again").unwrap();
        }
    });
    resolve(&a, ResolveAction::UseRemote).unwrap();
    drop(hook);
    assert_remote_version_in_place(&a, shape);
    assert!(!recovery_root(&a).exists());
}

// ── the next start ──

/// sm-9m5 A1: stopped between the new record and the new folder, the next
/// start puts the local record back, and the resolution can run again.
#[test]
fn the_next_start_undoes_a_use_remote_stopped_before_the_remote_copy_moved_in() {
    let env = setup();
    let shape = Shape::Elsewhere;
    let a = conflict(&env, shape);
    let record_before = record_bytes(&a);

    let crash = fail_points::arm("resolve.before_place");
    let crashed = catch_unwind(AssertUnwindSafe(|| resolve(&a, ResolveAction::UseRemote)));
    drop(crash);
    assert!(crashed.is_err());
    assert_eq!(recorded_path(&a.skills), "beta");

    recover_use_remote_unlocked(&a.skills);

    assert_local_version_kept(&a, shape, &record_before);
    a.reindex();
    resolve(&a, ResolveAction::UseRemote).unwrap();
    assert_remote_version_in_place(&a, shape);
}

/// Stopped with the local folder set aside: the next start moves it back.
#[test]
fn the_next_start_puts_back_a_local_folder_set_aside() {
    for shape in [Shape::Deleted, Shape::SamePath, Shape::Elsewhere] {
        let env = setup();
        let a = conflict(&env, shape);
        let record_before = record_bytes(&a);

        let hook = use_remote_hooks::on("use_remote.after_check", |_| panic!("the app stopped"));
        let crashed = catch_unwind(AssertUnwindSafe(|| resolve(&a, ResolveAction::UseRemote)));
        drop(hook);
        assert!(crashed.is_err(), "{shape:?}");
        assert!(!a.skills.join(shape.local()).exists(), "{shape:?}");

        recover_use_remote_unlocked(&a.skills);

        assert_local_version_kept(&a, shape, &record_before);
    }
}

/// Stopped after the resolution commit: the next start deletes the copy set
/// aside, which holds nothing new.
#[test]
fn the_next_start_finishes_a_use_remote_stopped_after_its_commit() {
    let env = setup();
    let shape = Shape::SamePath;
    let a = conflict(&env, shape);

    let hook = use_remote_hooks::on("use_remote.before_finish", |_| panic!("the app stopped"));
    let crashed = catch_unwind(AssertUnwindSafe(|| resolve(&a, ResolveAction::UseRemote)));
    drop(hook);
    assert!(crashed.is_err());
    assert!(recovery_root(&a).exists());

    recover_use_remote_unlocked(&a.skills);

    assert!(!recovery_root(&a).exists());
    assert_remote_version_in_place(&a, shape);
    assert!(!files_in_head_contain(&a, RECOVERY_ROOT));
}

fn files_in_head_contain(device: &Device, part: &str) -> bool {
    git(&device.skills, &["ls-tree", "-r", "--name-only", "HEAD"]).contains(part)
}
