//! Proof that a skill is gone from a fetched checkout (sm-2eo.4).
//!
//! `source_gone` is terminal: checks and automatic rounds stop asking
//! upstream. So it is recorded only when the fetched Git tree proves that no
//! lookup `resolve_skill_dir` could make would find the skill. The resolver's
//! own search is no such proof: it stops six levels down, skips markers it
//! cannot read and markers that are links, and follows links on its direct
//! candidates. Anything short of a complete inspection of the tree (an object
//! that cannot be read, a link the resolver might follow, a stored path that
//! is not a plain relative path) leaves the failure a retryable error.
//!
//! Git modes are read rather than filesystem types: Windows may materialize a
//! link (mode 120000) as an ordinary file.

use std::path::{Component, Path};

use git2::{ObjectType, Repository, Tree, TreeEntry, TreeWalkMode, TreeWalkResult};
use walkdir::WalkDir;

use crate::core::skill_metadata;

const SYMLINK_MODE: i32 = 0o120000;

/// Whether `repo_dir`, checked out at the fetched revision, proves that the
/// skill stored at `subpath` (found again by `locator`, for skills.sh) is gone.
pub(crate) fn proves_skill_gone(
    repo_dir: &Path,
    subpath: Option<&str>,
    locator: Option<&str>,
) -> bool {
    let segments = match subpath.map(plain_segments) {
        Some(None) => return false,
        Some(Some(segments)) => Some(segments),
        None => None,
    };
    let Ok(repo) = Repository::open(repo_dir) else {
        return false;
    };
    let Ok(tree) = repo.head().and_then(|head| head.peel_to_tree()) else {
        return false;
    };
    match locator {
        Some(id) => {
            let stored_dir = segments.map(|segments| segments.join("/"));
            locator_finds_nothing(&repo, &tree, stored_dir.as_deref(), id)
                && working_tree_is_listable(repo_dir)
        }
        None => segments.is_some_and(|segments| stored_path_is_absent(&tree, &segments)),
    }
}

/// The stored subpath as Git tree path segments, or `None` unless it is a
/// plain relative path. Windows installs store `\` separators. `..`, `.`, a
/// root or a drive prefix anywhere makes it unusable as proof: a missing
/// directory ahead of `..` says nothing about where the path really ends.
fn plain_segments(subpath: &str) -> Option<Vec<String>> {
    let normalized = subpath.replace('\\', "/");
    let trimmed = normalized.trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    trimmed
        .split('/')
        .map(|segment| is_plain_segment(segment).then(|| segment.to_string()))
        .collect()
}

fn is_plain_segment(segment: &str) -> bool {
    let mut components = Path::new(segment).components();
    matches!(
        (components.next(), components.next()),
        (Some(Component::Normal(name)), None) if name == segment
    )
}

/// Without a locator the resolver reads exactly the stored path, following
/// links, so the path must end at something that is not a directory.
fn stored_path_is_absent(tree: &Tree, segments: &[String]) -> bool {
    let mut path = String::new();
    for segment in segments {
        if !path.is_empty() {
            path.push('/');
        }
        path.push_str(segment);
        // `/`-joined: Git tree paths never use the platform separator.
        match tree.get_path(Path::new(&path)) {
            Err(err) if err.code() == git2::ErrorCode::NotFound => return true,
            Err(_) => return false,
            Ok(entry) if entry.filemode() == SYMLINK_MODE => return false,
            Ok(entry) => match entry.kind() {
                Some(ObjectType::Tree) => {}
                Some(ObjectType::Blob) => return true,
                // A submodule materializes as a directory.
                _ => return false,
            },
        }
    }
    // Present in the tree: a checkout that lacks it failed to materialize it.
    false
}

/// With a locator the resolver may take the stored path or search the whole
/// checkout, at any depth, by directory name or by the name in a marker's
/// front matter. Only a complete walk that meets no marker it could match,
/// no link it might follow and no object it cannot read proves the skill
/// gone.
fn locator_finds_nothing(repo: &Repository, tree: &Tree, stored_dir: Option<&str>, id: &str) -> bool {
    let mut could_find = false;
    let walked = tree.walk(TreeWalkMode::PreOrder, |parent, entry| {
        if could_hold_the_skill(repo, parent, entry, stored_dir, id) {
            could_find = true;
            return TreeWalkResult::Abort;
        }
        TreeWalkResult::Ok
    });
    walked.is_ok() && !could_find
}

fn could_hold_the_skill(
    repo: &Repository,
    parent: &str,
    entry: &TreeEntry,
    stored_dir: Option<&str>,
    id: &str,
) -> bool {
    let Some(name) = entry.name() else {
        return true;
    };
    if entry.filemode() == SYMLINK_MODE {
        // Git does not record whether a link names a directory, and the
        // resolver's direct lookups follow links.
        return true;
    }
    match entry.kind() {
        Some(ObjectType::Blob) => {}
        Some(ObjectType::Commit) => return name.eq_ignore_ascii_case(id),
        _ => return false,
    }
    // Case-insensitive on purpose: on Windows and macOS the resolver's direct
    // lookups are, and over-matching only keeps the failure retryable.
    if !name.eq_ignore_ascii_case("skill.md") {
        return false;
    }
    let dir = parent.trim_end_matches('/');
    if Some(dir) == stored_dir {
        return true;
    }
    if dir.rsplit('/').next().is_some_and(|base| base.eq_ignore_ascii_case(id)) {
        return true;
    }
    could_name(repo, entry, id)
}

/// Whether a marker's front matter names `id`, or the marker cannot be read
/// and so could be the skill's own.
fn could_name(repo: &Repository, marker: &TreeEntry, id: &str) -> bool {
    let Ok(blob) = repo.find_blob(marker.id()) else {
        return true;
    };
    let Ok(content) = std::str::from_utf8(blob.content()) else {
        return true;
    };
    skill_metadata::parse_frontmatter(content).name.as_deref() == Some(id)
}

/// The resolver's search swallows listing errors, so a working tree it cannot
/// fully list may hide the skill from it now and not on the next try.
fn working_tree_is_listable(repo_dir: &Path) -> bool {
    WalkDir::new(repo_dir).into_iter().all(|entry| entry.is_ok())
}
