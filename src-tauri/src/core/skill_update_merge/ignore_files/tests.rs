use super::*;
use crate::core::baseline::{folded_sha256, GITIGNORE};
use std::fs;
use tempfile::{tempdir, TempDir};

/// A library copy, upstream's staged tree and the merged tree, which starts
/// as a copy of upstream's, each holding a root `.gitignore` when given.
struct Trees {
    _tmp: TempDir,
    library: std::path::PathBuf,
    upstream: std::path::PathBuf,
    merged: std::path::PathBuf,
}

impl Trees {
    fn new(library: Option<&[u8]>, upstream: Option<&[u8]>) -> Self {
        let tmp = tempdir().unwrap();
        let dirs = ["library", "upstream", "merged"].map(|name| tmp.path().join(name));
        for (dir, rules) in dirs.iter().zip([library, upstream, upstream]) {
            fs::create_dir_all(dir).unwrap();
            if let Some(rules) = rules {
                fs::write(dir.join(GITIGNORE), rules).unwrap();
            }
        }
        let [library, upstream, merged] = dirs;
        Self {
            _tmp: tmp,
            library,
            upstream,
            merged,
        }
    }

    fn merge(&self, base: Option<&str>) -> IgnoreMerge {
        let recorded = base.map(|text| {
            vec![IgnoreFile {
                path: GITIGNORE.to_string(),
                sha256: folded_sha256(text.as_bytes()),
                text: Some(text.to_string()),
            }]
        });
        merge(
            recorded.as_deref(),
            &self.library,
            &self.upstream,
            &self.merged,
        )
        .unwrap()
    }

    fn merged_rules(&self) -> Option<Vec<u8>> {
        fs::read(self.merged.join(GITIGNORE)).ok()
    }
}

fn conflict_kinds(result: &IgnoreMerge) -> Vec<ConflictKind> {
    result
        .conflicts
        .iter()
        .map(|conflict| conflict.kind)
        .collect()
}

#[test]
fn an_owners_rule_and_upstreams_change_elsewhere_merge() {
    let trees = Trees::new(
        Some(b"private.md\ndist/\n*.log\n"),
        Some(b"dist/\n*.log\nbuild/\n"),
    );

    let result = trees.merge(Some("dist/\n*.log\n"));
    assert_eq!(result.merged, vec![GITIGNORE]);
    assert!(result.conflicts.is_empty());
    assert_eq!(
        trees.merged_rules().unwrap(),
        b"private.md\ndist/\n*.log\nbuild/\n"
    );
}

#[test]
fn an_owners_edit_is_kept_while_upstream_leaves_the_file_alone() {
    let trees = Trees::new(Some(b"dist/\nprivate.md\n"), Some(b"dist/\n"));

    let result = trees.merge(Some("dist/\n"));
    assert_eq!(result.kept_local, vec![GITIGNORE]);
    assert_eq!(trees.merged_rules().unwrap(), b"dist/\nprivate.md\n");
}

#[test]
fn clashing_edits_are_a_text_conflict() {
    let trees = Trees::new(Some(b"dist/\nprivate.md\n"), Some(b"dist/\nbuild/\n"));

    let result = trees.merge(Some("dist/\n"));
    assert_eq!(conflict_kinds(&result), vec![ConflictKind::Text]);
}

#[test]
fn an_owner_who_deleted_upstreams_unchanged_file_keeps_it_deleted() {
    let trees = Trees::new(None, Some(b"dist/\n"));

    let result = trees.merge(Some("dist/\n"));
    assert!(result.conflicts.is_empty());
    assert_eq!(trees.merged_rules(), None);
}

#[test]
fn without_a_base_a_file_equal_to_upstreams_is_its_own_base() {
    let trees = Trees::new(Some(b"dist/\n"), Some(b"dist/\n"));

    let result = trees.merge(None);
    assert!(result.conflicts.is_empty() && result.kept_local.is_empty());
    assert_eq!(trees.merged_rules().unwrap(), b"dist/\n");
}

#[test]
fn without_a_base_a_file_with_every_upstream_rule_is_kept() {
    let trees = Trees::new(Some(b"# mine\r\nprivate.md\r\ndist/\r\n"), Some(b"dist/\n"));

    let result = trees.merge(None);
    assert_eq!(result.kept_local, vec![GITIGNORE]);
    assert_eq!(
        trees.merged_rules().unwrap(),
        b"# mine\r\nprivate.md\r\ndist/\r\n"
    );
}

#[test]
fn without_a_base_a_file_lacking_an_upstream_rule_conflicts() {
    let trees = Trees::new(Some(b"private.md\n"), Some(b"dist/\n"));

    let result = trees.merge(None);
    assert_eq!(conflict_kinds(&result), vec![ConflictKind::AddedBoth]);
    assert_eq!(
        trees.merged_rules().unwrap(),
        b"dist/\n",
        "upstream's until decided"
    );
}

#[test]
fn unrecorded_rules_need_a_merge_only_where_they_differ() {
    let same = Trees::new(Some(b"dist/\n"), Some(b"dist/\r\n"));
    assert!(!unrecorded_differ(None, &same.library, &same.upstream).unwrap());

    let edited = Trees::new(Some(b"dist/\nprivate.md\n"), Some(b"dist/\n"));
    assert!(unrecorded_differ(None, &edited.library, &edited.upstream).unwrap());
    assert!(!unrecorded_differ(Some(&[]), &edited.library, &edited.upstream).unwrap());
}

#[test]
fn rules_compare_in_order_without_comments_blank_lines_or_line_endings() {
    assert!(keeps_every_rule(b"a\r\n\n# note\nb\n", b"a\nb\n"));
    assert!(
        keeps_every_rule(b"x\na\ny\nb\nz\n", b"a\nb\n"),
        "added patterns only ignore more"
    );
    assert!(!keeps_every_rule(b"b\na\n", b"a\nb\n"), "reordered");
    assert!(!keeps_every_rule(b"a\n", b"a\n!a\n"));
}

/// Codex #12, AGY MINOR-6: an exception the kept file adds can take back
/// out a path the other file's rules ignore.
#[test]
fn an_added_exception_never_keeps_every_rule() {
    assert!(!keeps_every_rule(
        b"private.md\n!private.md\n",
        b"private.md\n"
    ));
    assert!(!keeps_every_rule(b"private.md\n!*.md\n", b"private.md\n"));
    assert!(!keeps_every_rule(b"!*.md\nprivate.md\n", b"private.md\n"));
    assert!(keeps_every_rule(
        b"*.md\n!keep.md\nprivate.md\n",
        b"*.md\n!keep.md\n"
    ));
    assert!(
        !keeps_every_rule(b"!keep.md\n*.md\n", b"*.md\n!keep.md\n"),
        "an exception out of its place counts as added"
    );

    assert!(exception_reaches_further(b"a\n!b\n", b"a\n"));
    assert!(!exception_reaches_further(b"a\n!b\n", b"!b\n"));
    assert!(!exception_reaches_further(b"a\nc\n", b""));
}

/// Codex #12: an exception moved past a pattern, or left without the
/// pattern after it, takes back out what that pattern ignored.
#[test]
fn an_exception_reaches_further_once_a_pattern_no_longer_follows_it() {
    let reaches = exception_reaches_further;
    assert!(reaches(
        b"private.md\n!private.md\n",
        b"!private.md\nprivate.md\n"
    ));
    assert!(reaches(b"!private.md\n", b"!private.md\nprivate.md\n"));
    assert!(!reaches(b"!a\nb\n!a\nc\n", b"!a\nb\n!a\nc\n"), "unchanged");
    assert!(
        !reaches(b"!keep.md\nx\n", b"y\n!keep.md\nx\n"),
        "dropped before it"
    );
    assert!(!reaches(
        b"!keep.md\n*.md\n",
        b"!keep.md\n!other.md\n*.md\n"
    ));
}
