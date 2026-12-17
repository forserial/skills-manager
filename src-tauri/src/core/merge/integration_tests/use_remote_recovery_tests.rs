//! sm-wm7: "Use remote" moves the local skill folder aside instead of deleting
//! it, so a file saved after its check is never lost: not before the move, not
//! through a handle still open after it, and not while a failure is undone.
//! Every test runs over each shape the local and the remote path can take.

use std::cell::{Cell, RefCell};
use std::io::Write as _;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;
use std::sync::mpsc;
use std::time::Duration;

use super::commit_step_tests::{REFUSING_HOOK, install_pre_commit_hook};
use super::local_only_files_tests::{library_files, records_of, resolve};
use super::*;
use crate::core::baseline::{self, Origin};
use crate::core::fail_points;
use crate::core::fork_files::{self, ForkConcern};
use crate::core::local_only_files::{recover_use_remote_unlocked, recover_use_remote_waiting, use_remote_hooks};
use crate::core::repo_lock::RepoLock;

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
    /// Deeper inside it, below a folder that neither side has.
    DeepInside,
    /// The local folder is inside the remote one's path, which is taken here,
    /// so the remote copy goes to a free path beside it.
    LocalInside,
    Elsewhere,
}

const SHAPES: [Shape; 6] = [
    Shape::Deleted,
    Shape::SamePath,
    Shape::RemoteInside,
    Shape::DeepInside,
    Shape::LocalInside,
    Shape::Elsewhere,
];
const SHAPES_WITH_A_REMOTE_COPY: [Shape; 5] =
    [Shape::SamePath, Shape::RemoteInside, Shape::DeepInside, Shape::LocalInside, Shape::Elsewhere];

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
            Shape::DeepInside => Some("alpha/beta/gamma"),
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
    // Codex #18: the folders made for the remote copy are gone too.
    if shape == Shape::DeepInside {
        assert!(!a.skills.join("alpha/beta").exists(), "{shape:?}: a folder made for the remote copy is left");
    }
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

/// Stops "Use remote" just before the remote copy moves in, with the record
/// naming it, and returns the record as it was before.
fn stop_before_the_remote_copy_moves_in(a: &Device) -> Vec<u8> {
    let record_before = record_bytes(a);
    let crash = fail_points::arm("resolve.before_place");
    let crashed = catch_unwind(AssertUnwindSafe(|| resolve(a, ResolveAction::UseRemote)));
    drop(crash);
    assert!(crashed.is_err());
    assert_eq!(recorded_path(&a.skills), "beta");
    record_before
}

// ── Codex #1: an undo stopped part way, and stopped again ──

/// The undo stops right after it took the remote copy, with a file written
/// into it, out of the library; the next start stops right after it marked
/// that copy as kept. The start after that puts the local version back and
/// keeps the remote copy with the file, and the one after leaves both alone.
#[test]
fn an_undo_stopped_twice_keeps_the_local_version_and_the_remote_copy_written_into() {
    for shape in SHAPES_WITH_A_REMOTE_COPY {
        let env = setup();
        let a = conflict(&env, shape);
        let record_before = record_bytes(&a);

        let failure = fail_points::arm("resolve.commit");
        let write = use_remote_hooks::on("use_remote.before_roll_back", |skills_dir| {
            let folder = skills_dir.join(recorded_path(skills_dir));
            std::fs::write(folder.join("new.md"), LATE).unwrap();
        });
        let stop = use_remote_hooks::on("use_remote.after_take_out", |_| panic!("the app stopped"));
        let crashed = catch_unwind(AssertUnwindSafe(|| resolve(&a, ResolveAction::UseRemote)));
        drop((failure, write, stop));
        assert!(crashed.is_err(), "{shape:?}");

        let stop = use_remote_hooks::on("use_remote.kept", |_| panic!("the app stopped again"));
        let crashed = catch_unwind(AssertUnwindSafe(|| recover_use_remote_unlocked(&a.skills)));
        drop(stop);
        assert!(crashed.is_err(), "{shape:?}: the remote copy was never marked as kept");

        assert!(!recover_use_remote_unlocked(&a.skills), "{shape:?}: kept files were not reported");
        let kept = recovery_root(&a);
        assert!(holds(&kept, "new.md", LATE), "{shape:?}: the file written into the remote copy is lost");
        assert!(holds(&kept, "SKILL.md", "edited on B"), "{shape:?}");
        assert_eq!(a.skill_md(shape.local()), "edited on A", "{shape:?}");
        assert_eq!(record_bytes(&a), record_before, "{shape:?}");
        assert!(!library_files(&a).values().any(|content| content == "edited on B"), "{shape:?}");
        assert_eq!(a.store.list_pending_conflicts().unwrap().len(), 1, "{shape:?}");

        assert!(recover_use_remote_unlocked(&a.skills), "{shape:?}");
        assert!(holds(&kept, "new.md", LATE), "{shape:?}: a later start removed a kept copy");
        assert_eq!(a.skill_md(shape.local()), "edited on A", "{shape:?}");
    }
}

/// AGY MINOR-2: with the local folder gone before it could be set aside, an
/// undo still takes the remote copy out of the library.
#[test]
fn an_undone_use_remote_takes_out_the_remote_copy_when_the_local_folder_was_gone() {
    for shape in [Shape::SamePath, Shape::RemoteInside, Shape::DeepInside] {
        let env = setup();
        let a = conflict(&env, shape);
        let record_before = record_bytes(&a);

        let moved_away = a.base.join("moved-away");
        let failure = fail_points::arm("resolve.commit");
        let hook = use_remote_hooks::on("use_remote.before_park", move |folder| {
            std::fs::rename(folder, &moved_away).unwrap();
        });
        let message = format!("{:#}", resolve(&a, ResolveAction::UseRemote).unwrap_err());
        drop((failure, hook));

        assert!(message.contains("injected failure: resolve.commit"), "{shape:?}: {message}");
        assert!(!library_files(&a).values().any(|content| content == "edited on B"), "{shape:?}");
        assert!(!a.skills.join(shape.local()).exists(), "{shape:?}");
        assert_eq!(record_bytes(&a), record_before, "{shape:?}");
        assert!(!recovery_root(&a).exists(), "{shape:?}");
    }
}

// ── Codex #2: a file written while the copy is deleted ──

/// A program still holds a file of the local copy open for writing, and
/// writes to it after the check, while the copy is deleted: the file and
/// what was written are kept, and the message says where.
#[test]
fn use_remote_keeps_a_file_of_the_local_copy_written_while_it_is_deleted() {
    for shape in SHAPES {
        let env = setup();
        let a = conflict(&env, shape);

        let writer: Rc<RefCell<Option<std::fs::File>>> = Rc::default();
        let opened = use_remote_hooks::on("use_remote.after_check", {
            let writer = Rc::clone(&writer);
            move |parked| *writer.borrow_mut() = Some(open_for_writing(&parked.join("SKILL.md")))
        });
        let written = use_remote_hooks::on("use_remote.before_delete", {
            let writer = Rc::clone(&writer);
            move |_| writer.borrow().as_ref().unwrap().write_all(b" and saved late").unwrap()
        });
        let message = format!("{:#}", resolve(&a, ResolveAction::UseRemote).unwrap_err());
        drop((opened, written));
        writer.borrow_mut().take();

        assert!(message.contains("files that no backup holds"), "{shape:?}: {message}");
        let kept = kept_at(&message);
        assert_eq!(
            std::fs::read_to_string(kept.join("SKILL.md")).unwrap(),
            "edited on A and saved late",
            "{shape:?}: {message}"
        );
        assert_remote_version_in_place(&a, shape);
    }
}

/// Open for writing as an editor holds a file: others may read, write and
/// delete it meanwhile.
fn open_for_writing(path: &Path) -> std::fs::File {
    let mut options = std::fs::OpenOptions::new();
    options.append(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE};
        options.share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE);
    }
    options.open(path).unwrap()
}

// ── Codex #3: what else is in the recovery folder ──

/// A folder that no "Use remote" wrote is never removed.
#[test]
fn the_next_start_leaves_a_folder_it_did_not_write_in_the_recovery_folder() {
    let env = setup();
    let a = conflict(&env, Shape::Elsewhere);
    let notes = recovery_root(&a).join("manual-notes/important.txt");
    std::fs::create_dir_all(notes.parent().unwrap()).unwrap();
    std::fs::write(&notes, "mine").unwrap();
    let record_before = stop_before_the_remote_copy_moves_in(&a);

    assert!(recover_use_remote_unlocked(&a.skills));

    assert_eq!(std::fs::read_to_string(&notes).unwrap(), "mine");
    assert_eq!(a.skill_md("alpha"), "edited on A");
    assert_eq!(record_bytes(&a), record_before);
}

/// Two libraries in one folder share the recovery folder. Each start touches
/// only the folders whose record names its own library: never another's,
/// one being written now, or one whose record cannot be read.
#[test]
fn the_next_start_touches_only_its_own_library_s_folders() {
    let env = setup();
    let a = conflict(&env, Shape::Elsewhere);
    let record_before = stop_before_the_remote_copy_moves_in(&a);
    let root = recovery_root(&a);
    let own = std::fs::read_dir(&root).unwrap().next().unwrap().unwrap().path();

    let sibling = a.base.join("sibling-library");
    std::fs::create_dir_all(&sibling).unwrap();
    let mut record: serde_json::Value = serde_json::from_slice(&std::fs::read(own.join("record.json")).unwrap()).unwrap();
    record["library"] = serde_json::json!(sibling);
    let others = [
        ("sibling-in-progress", serde_json::to_vec(&record).unwrap(), "record.json"),
        ("unreadable", b"{ not a record".to_vec(), "record.json"),
        ("being-written", Vec::new(), "record.json.tmp"),
    ];
    for (name, bytes, file) in &others {
        let folder = root.join(name);
        std::fs::create_dir_all(folder.join("parked/alpha")).unwrap();
        std::fs::write(folder.join("parked/alpha/SKILL.md"), "another's work").unwrap();
        std::fs::write(folder.join(file), bytes).unwrap();
    }
    let assert_others_untouched = || {
        for (name, _, _) in &others {
            let file = root.join(name).join("parked/alpha/SKILL.md");
            assert_eq!(std::fs::read_to_string(file).unwrap(), "another's work", "{name}");
        }
    };

    recover_use_remote_unlocked(&sibling);
    assert_others_untouched();
    assert!(own.join("record.json").exists(), "the sibling's start touched this library's resolution");
    assert_eq!(recorded_path(&a.skills), "beta");

    recover_use_remote_unlocked(&a.skills);
    assert_others_untouched();
    assert!(!own.exists());
    assert_eq!(a.skill_md("alpha"), "edited on A");
    assert_eq!(record_bytes(&a), record_before);
}

// ── Codex #4: which commit landed ──

/// Stopped before its commit, with a commit made since by another client or
/// with Git: the next start still undoes the resolution.
#[test]
fn the_next_start_undoes_a_use_remote_stopped_before_its_commit_whatever_was_committed_since() {
    let env = setup();
    let shape = Shape::Elsewhere;
    let a = conflict(&env, shape);
    let record_before = stop_before_the_remote_copy_moves_in(&a);
    git(&a.skills, &["commit", "--allow-empty", "-m", "made meanwhile"]);

    assert!(recover_use_remote_unlocked(&a.skills));

    assert_local_version_kept(&a, shape, &record_before);
}

/// Stopped right after its commit, before it could note it, and with a
/// commit made since: the next start finds the commit and finishes.
#[test]
fn the_next_start_finishes_a_use_remote_whose_commit_landed_before_it_stopped() {
    for shape in [Shape::SamePath, Shape::DeepInside, Shape::Elsewhere] {
        let env = setup();
        let a = conflict(&env, shape);
        let crash = fail_points::arm("resolve.after_commit");
        let crashed = catch_unwind(AssertUnwindSafe(|| resolve(&a, ResolveAction::UseRemote)));
        drop(crash);
        assert!(crashed.is_err(), "{shape:?}");
        git(&a.skills, &["commit", "--allow-empty", "-m", "made meanwhile"]);

        assert!(recover_use_remote_unlocked(&a.skills), "{shape:?}");

        assert!(!recovery_root(&a).exists(), "{shape:?}");
        a.reindex();
        let meta = a.meta_of("skill-1").unwrap();
        assert_eq!(a.skill_md(&meta.path), "edited on B", "{shape:?}");
        assert!(!library_files(&a).values().any(|content| content == "edited on A"), "{shape:?}");
    }
}

/// A remote version with a link in it, at the local path: the link is
/// committed as Git stores one, a blob of its target under the link mode.
fn conflict_over_a_link(env: &Env) -> Device {
    let a = env.device_a();
    a.write_skill("skill-1", "alpha", "base content");
    a.commit("seed");
    a.push();

    let b = env.device_b();
    b.activate();
    b.write_skill("skill-1", "alpha", "edited on B");
    git(&b.skills, &["config", "core.symlinks", "false"]);
    std::fs::write(b.skills.join("alpha/link"), "SKILL.md").unwrap();
    let blob = git(&b.skills, &["hash-object", "-w", "alpha/link"]);
    git(&b.skills, &["update-index", "--add", "--cacheinfo", &format!("120000,{blob},alpha/link")]);
    b.commit("change on B");
    assert!(git(&b.skills, &["ls-tree", "HEAD", "alpha/link"]).starts_with("120000"));
    b.push();

    a.activate();
    a.write_skill("skill-1", "alpha", "edited on A");
    a.commit("edit on A");
    a.pull();
    assert_eq!(a.store.list_pending_conflicts().unwrap().len(), 1);
    a
}

/// The remote copy is extracted with its link as a file that holds the
/// target, so the commit holds the link's blob under another mode. Stopped
/// right after that commit, before it could note it, the next start still
/// finds the commit and finishes.
#[test]
fn the_next_start_finishes_a_use_remote_of_a_link_whose_commit_landed_before_it_stopped() {
    let env = setup();
    let a = conflict_over_a_link(&env);
    let crash = fail_points::arm("resolve.after_commit");
    let crashed = catch_unwind(AssertUnwindSafe(|| resolve(&a, ResolveAction::UseRemote)));
    drop(crash);
    assert!(crashed.is_err());

    assert!(recover_use_remote_unlocked(&a.skills));

    assert!(!recovery_root(&a).exists());
    assert_eq!(a.skill_md("alpha"), "edited on B");
    assert_eq!(std::fs::read_to_string(a.skills.join("alpha/link")).unwrap(), "SKILL.md");
    assert!(!library_files(&a).values().any(|content| content == "edited on A"));
}

// ── Codex #17: a start that cannot settle it ──

/// While another holds the repo lock, a start leaves the resolution as it is,
/// says so and answers `false`, which keeps the reindex off the library. The
/// next start settles it.
#[test]
fn a_start_that_cannot_lock_the_library_leaves_an_interrupted_use_remote_for_the_next() {
    let env = setup();
    let shape = Shape::Elsewhere;
    let a = conflict(&env, shape);
    let record_before = stop_before_the_remote_copy_moves_in(&a);
    central_repo::take_startup_errors();

    let (locked, release) = (mpsc::channel(), mpsc::channel::<()>());
    let holder = std::thread::spawn(move || {
        let _lock = RepoLock::acquire("hold the library").unwrap();
        locked.0.send(()).unwrap();
        release.1.recv().unwrap();
    });
    locked.1.recv().unwrap();
    let settled = recover_use_remote_waiting(&a.skills, Duration::from_millis(200));
    release.0.send(()).unwrap();
    holder.join().unwrap();

    assert!(!settled);
    let errors = central_repo::take_startup_errors();
    assert!(
        errors.iter().any(|error| error.contains("left an interrupted \"Use remote\" for the next start")),
        "{errors:?}"
    );
    assert_eq!(recorded_path(&a.skills), "beta");

    assert!(recover_use_remote_waiting(&a.skills, Duration::from_secs(10)));
    assert_local_version_kept(&a, shape, &record_before);
}

// ── Codex #19: the database follows a resolution that landed ──

/// The resolution landed but kept the local copy: the database and the audit
/// log say so, and the message says where the copy is kept.
#[test]
fn a_use_remote_that_kept_the_local_copy_still_updates_the_database_and_the_audit_log() {
    let env = setup();
    let a = conflict(&env, Shape::Elsewhere);

    let hook = use_remote_hooks::on("use_remote.after_check", |parked| {
        std::fs::write(parked.join("late.md"), LATE).unwrap();
    });
    let resolved = crate::commands::git_backup::resolve_conflict_blocking(
        &a.store,
        &a.skills,
        "skill-1",
        ResolveAction::UseRemote,
    );
    drop(hook);

    let message = format!("{:#}", resolved.unwrap_err());
    assert!(message.contains("kept at"), "{message}");
    let skills = a.store.get_all_skills().unwrap();
    let skill = skills.iter().find(|skill| skill.id == "skill-1").unwrap();
    assert!(Path::new(&skill.central_path).ends_with("beta"), "{skill:?}");
    assert!(a.store.list_pending_conflicts().unwrap().is_empty());
    let audit = a.store.list_audit(None).unwrap();
    assert!(audit.iter().any(|entry| entry.action == "resolve_conflict"), "{audit:?}");
}

// ── Codex #26: a commit refused by a hook ──

/// A pre-commit hook refuses the resolution commit after its changes were
/// staged: the undo puts the index back as well as the files, the skill's
/// baseline and automatic hold included, which the resolution had changed.
#[test]
fn a_use_remote_whose_commit_a_hook_refuses_leaves_the_index_as_it_was() {
    for shape in SHAPES {
        let env = setup();
        let a = conflict(&env, shape);
        let fork_files_before = with_a_baseline_and_a_hold(&a);
        let (record_before, records_before) = (record_bytes(&a), records_of(&a));
        let head_before = git(&a.skills, &["rev-parse", "HEAD"]);

        install_pre_commit_hook(&a, REFUSING_HOOK);
        let undone = Rc::new(Cell::new(false));
        let hook = use_remote_hooks::on("use_remote.before_roll_back", {
            let undone = Rc::clone(&undone);
            move |_| undone.set(true)
        });
        let message = format!("{:#}", resolve(&a, ResolveAction::UseRemote).unwrap_err());
        drop(hook);

        assert!(message.contains("refused by policy"), "{shape:?}: {message}");
        assert!(undone.get(), "{shape:?}: the hook refused an earlier commit: {message}");
        assert_eq!(git(&a.skills, &["rev-parse", "HEAD"]), head_before, "{shape:?}");
        assert_local_version_kept(&a, shape, &record_before);
        git(&a.skills, &["diff", "--cached", "--quiet", "HEAD"]);
        assert_eq!(records_of(&a), records_before, "{shape:?}");
        assert_eq!(fork_files_of(&a), fork_files_before, "{shape:?}");
    }
}

/// Commits a baseline and an automatic hold for the skill, as an install and
/// an automatic update leave them, and returns their bytes. The library copy
/// differs from the installed one, or the reindex would forget the hold.
fn with_a_baseline_and_a_hold(a: &Device) -> [Option<Vec<u8>>; 2] {
    let installed = a.base.join("installed");
    std::fs::create_dir_all(&installed).unwrap();
    std::fs::write(installed.join("SKILL.md"), "installed content").unwrap();
    baseline::record_unlocked("skill-1", "installed-revision", Origin::Install, &installed).unwrap();
    let hold = serde_json::json!({
        "remote_revision": "held-revision",
        "outcome": "held_removals",
        "held_at": 0,
    });
    fork_files::write_unlocked(ForkConcern::AutoHold, "skill-1", &hold).unwrap();
    a.commit("baseline and hold");
    let fork_files = fork_files_of(a);
    assert_eq!(fork_files.each_ref().map(Option::is_some), [true, true], "the baseline, the hold");
    fork_files
}

fn fork_files_of(device: &Device) -> [Option<Vec<u8>>; 2] {
    ["fork-baseline", "fork-auto-hold"]
        .map(|stem| std::fs::read(device.skills.join(format!(".skills-manager/{stem}.skill-1.json"))).ok())
}
