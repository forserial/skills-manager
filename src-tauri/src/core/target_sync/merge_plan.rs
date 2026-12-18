//! Case-sensitivity-aware and Unix-mode-aware 3-way target merge planning,
//! clean-room staging, and pre-swap manifest verification (`CODEX-W2-3`,
//! `CODEX-W2-19`).

use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use walkdir::WalkDir;

use super::safety::{
    compute_file_unix_mode, write_file_preserving_mode, DirManifest, FullInventory,
    ObservedSkillDir,
};
use super::{TargetMergeConflictDto, TargetResolutionChoice};
use crate::core::baseline::{
    folded_sha256, slash_path, BaselineFile, DeploymentTreeData, ManagedTreeEntry, GITIGNORE,
};
use crate::core::skill_update_merge::{self, ConflictKind};
use unicode_normalization::UnicodeNormalization;

#[derive(Debug, Clone)]
struct SideFile {
    path: String,
    folded_sha256: String,
    executable: bool,
    unix_mode: Option<u32>,
    bytes: Vec<u8>,
}

/// One concrete file to materialize in the clean-room merged staging tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PlannedFileWrite {
    pub(crate) path: String,
    pub(crate) bytes: Vec<u8>,
    pub(crate) executable: bool,
    pub(crate) unix_mode: Option<u32>,
}

/// One unresolved conflict identified during 3-way target merge planning.
#[derive(Debug, Clone)]
pub(crate) struct PlannedConflict {
    /// Canonical relative path reported to the caller.
    pub(crate) path: String,
    pub(crate) kind: ConflictKind,
    pub(crate) description: String,
    pub(crate) base_path: Option<String>,
    pub(crate) library_path: Option<String>,
    pub(crate) target_path: Option<String>,
    /// All path spellings represented by this conflict (for resolution matching).
    pub(crate) alias_paths: Vec<String>,
}

/// Complete 3-way merge plan built strictly from immutable observations.
#[derive(Debug, Clone)]
pub(crate) struct TargetMergePlan {
    pub(crate) writes: BTreeMap<String, PlannedFileWrite>,
    pub(crate) auto_merged_files: Vec<String>,
    pub(crate) kept_library_files: Vec<String>,
    pub(crate) took_target_files: Vec<String>,
    pub(crate) conflicts: Vec<PlannedConflict>,
}

fn collect_base_side(base_tree: &DeploymentTreeData, base_manifest: &DirManifest) -> Vec<SideFile> {
    let mut out = Vec::with_capacity(base_manifest.content.len() + base_manifest.ignores.len());
    for file in &base_manifest.content {
        if let Some(blob) = base_tree.blobs.get(&file.path) {
            out.push(SideFile {
                path: file.path.clone(),
                folded_sha256: file.sha256.clone(),
                executable: blob.executable,
                unix_mode: None,
                bytes: blob.bytes.clone(),
            });
        }
    }
    for file in &base_manifest.ignores {
        if let Some(blob) = base_tree.blobs.get(&file.path) {
            out.push(SideFile {
                path: file.path.clone(),
                folded_sha256: file.sha256.clone(),
                executable: false,
                unix_mode: None,
                bytes: blob.bytes.clone(),
            });
        }
    }
    out
}

fn collect_observed_side(obs: &ObservedSkillDir) -> Vec<SideFile> {
    let mut out =
        Vec::with_capacity(obs.managed_manifest.content.len() + obs.managed_manifest.ignores.len());
    for file in &obs.managed_manifest.content {
        if let Some(bytes) = obs.raw_files.get(&file.path) {
            out.push(SideFile {
                path: file.path.clone(),
                folded_sha256: file.sha256.clone(),
                executable: obs
                    .managed_manifest
                    .executables
                    .get(&file.path)
                    .copied()
                    .unwrap_or(false),
                unix_mode: obs.file_modes.get(&file.path).copied(),
                bytes: bytes.clone(),
            });
        }
    }
    for file in &obs.managed_manifest.ignores {
        if let Some(bytes) = obs.raw_files.get(&file.path) {
            out.push(SideFile {
                path: file.path.clone(),
                folded_sha256: file.sha256.clone(),
                executable: false,
                unix_mode: obs.file_modes.get(&file.path).copied(),
                bytes: bytes.clone(),
            });
        }
    }
    out
}

fn is_ignore_path(path: &str) -> bool {
    path == GITIGNORE || path.ends_with(&format!("/{GITIGNORE}"))
}

/// Canonical alias key for merge conflict grouping (`CODEX-W2-3`, `R2-03`).
///
/// On case-insensitive volumes (NTFS, SMB, default macOS APFS), normalizes
/// Unicode NFC/NFD canonically AND case-folds so both case variants (`Notes.md`
/// vs `notes.md`) and normalization aliases (`caf\u{00e9}.md` vs `cafe\u{0301}.md`)
/// collide into the same resolvable conflict group.
pub(crate) fn fold_merge_path(path: &str, case_insensitive: bool) -> String {
    if case_insensitive {
        let nfc: String = path.nfc().collect();
        caseless::default_case_fold_str(&nfc)
    } else if cfg!(target_os = "macos") {
        path.nfc().collect()
    } else {
        path.to_string()
    }
}

fn group_key(path: &str, case_insensitive: bool) -> String {
    fold_merge_path(path, case_insensitive)
}

/// Build an immutable [`ObservedSkillDir`] directly from the verified merge
/// plan's managed writes (`R2-10`), preserving previously-shipped files even
/// when a newly merged `.gitignore` rule now matches them while never including
/// destination-only private files.
pub(crate) fn observed_from_planned_writes(
    writes: &BTreeMap<String, PlannedFileWrite>,
    inventory: FullInventory,
) -> ObservedSkillDir {
    let mut content = Vec::new();
    let mut ignores = Vec::new();
    let mut executables = BTreeMap::new();
    let mut raw_files = BTreeMap::new();
    let mut file_modes = BTreeMap::new();

    for (path, write) in writes {
        let bf = BaselineFile {
            path: path.clone(),
            sha256: folded_sha256(&write.bytes),
        };
        if is_ignore_path(path) {
            ignores.push(bf);
        } else {
            content.push(bf);
            executables.insert(path.clone(), write.executable);
        }
        raw_files.insert(path.clone(), write.bytes.clone());
        if let Some(mode) = write.unix_mode {
            file_modes.insert(path.clone(), compute_file_unix_mode(Some(mode), write.executable));
        }
    }

    content.sort_by(|a, b| a.path.cmp(&b.path));
    ignores.sort_by(|a, b| a.path.cmp(&b.path));

    let managed_manifest = DirManifest {
        content: content.clone(),
        ignores: ignores.clone(),
        executables: executables.clone(),
    };
    let full_manifest = DirManifest {
        content,
        ignores,
        executables,
    };

    ObservedSkillDir {
        inventory,
        protected_entries: Vec::new(),
        local_only_files: Vec::new(),
        managed_manifest,
        full_manifest,
        raw_files,
        file_modes,
    }
}

/// Build direct `baselines.git` managed entries from `writes` (`R2-10`).
pub(crate) fn managed_tree_entries_from_writes(
    writes: &BTreeMap<String, PlannedFileWrite>,
) -> Vec<ManagedTreeEntry> {
    writes
        .values()
        .map(|w| ManagedTreeEntry {
            path: w.path.clone(),
            bytes: w.bytes.clone(),
            executable: !is_ignore_path(&w.path) && w.executable,
        })
        .collect()
}

/// Plan a 3-way merge between `base_tree`, `center_obs` (library), and
/// `target_obs` (target) using the publication filesystems' path semantics
/// (`case_insensitive`) and Unix executable-bit semantics (`compare_exec`).
///
/// Purely in-memory: never writes to disk and never re-reads mutable live paths.
pub(crate) fn plan_target_merge(
    base_tree: &DeploymentTreeData,
    base_manifest: &DirManifest,
    center_obs: &ObservedSkillDir,
    target_obs: &ObservedSkillDir,
    case_insensitive: bool,
    compare_exec: bool,
) -> Result<TargetMergePlan> {
    let base_files = collect_base_side(base_tree, base_manifest);
    let lib_files = collect_observed_side(center_obs);
    let tgt_files = collect_observed_side(target_obs);

    let mut base_groups: BTreeMap<String, Vec<SideFile>> = BTreeMap::new();
    let mut lib_groups: BTreeMap<String, Vec<SideFile>> = BTreeMap::new();
    let mut tgt_groups: BTreeMap<String, Vec<SideFile>> = BTreeMap::new();
    let mut all_keys: BTreeSet<String> = BTreeSet::new();

    for f in base_files {
        let key = group_key(&f.path, case_insensitive);
        all_keys.insert(key.clone());
        base_groups.entry(key).or_default().push(f);
    }
    for f in lib_files {
        let key = group_key(&f.path, case_insensitive);
        all_keys.insert(key.clone());
        lib_groups.entry(key).or_default().push(f);
    }
    for f in tgt_files {
        let key = group_key(&f.path, case_insensitive);
        all_keys.insert(key.clone());
        tgt_groups.entry(key).or_default().push(f);
    }

    let mut writes = BTreeMap::new();
    let mut auto_merged_files = Vec::new();
    let mut kept_library_files = Vec::new();
    let mut took_target_files = Vec::new();
    let mut conflicts = Vec::new();

    for key in all_keys {
        let b_list = base_groups.remove(&key).unwrap_or_default();
        let l_list = lib_groups.remove(&key).unwrap_or_default();
        let t_list = tgt_groups.remove(&key).unwrap_or_default();

        // Single side holds multiple case-colliding spellings for a case-insensitive FS.
        if l_list.len() > 1 || t_list.len() > 1 {
            let mut spellings: Vec<String> = l_list
                .iter()
                .chain(t_list.iter())
                .chain(b_list.iter())
                .map(|f| f.path.clone())
                .collect();
            spellings.sort();
            spellings.dedup();
            let canonical = l_list
                .first()
                .or_else(|| t_list.first())
                .map(|f| f.path.clone())
                .unwrap_or_else(|| key.clone());
            conflicts.push(PlannedConflict {
                path: canonical,
                kind: ConflictKind::AddedBoth,
                description: format!(
                    "case-insensitive path collision across spellings ({})",
                    spellings.join(", ")
                ),
                base_path: b_list.first().map(|f| f.path.clone()),
                library_path: l_list.first().map(|f| f.path.clone()),
                target_path: t_list.first().map(|f| f.path.clone()),
                alias_paths: spellings,
            });
            continue;
        }

        let b = b_list.into_iter().next();
        let l = l_list.into_iter().next();
        let t = t_list.into_iter().next();

        let distinct_spellings: BTreeSet<&str> = [b.as_ref(), l.as_ref(), t.as_ref()]
            .into_iter()
            .flatten()
            .map(|f| f.path.as_str())
            .collect();

        if distinct_spellings.len() <= 1 {
            plan_single_spelling(
                b,
                l,
                t,
                compare_exec,
                &mut writes,
                &mut auto_merged_files,
                &mut kept_library_files,
                &mut took_target_files,
                &mut conflicts,
            )?;
        } else {
            plan_case_alias_group(
                b,
                l,
                t,
                compare_exec,
                &mut writes,
                &mut kept_library_files,
                &mut took_target_files,
                &mut conflicts,
            );
        }
    }

    // Detect file-vs-directory collisions and parent-directory case collisions
    // across all surviving writes before preview or apply (`CODEX-W2-3`).
    detect_structural_collisions(
        &mut writes,
        &mut conflicts,
        base_tree,
        center_obs,
        target_obs,
        case_insensitive,
    );

    auto_merged_files.sort();
    kept_library_files.sort();
    took_target_files.sort();
    conflicts.sort_by(|a, b| a.path.cmp(&b.path));

    Ok(TargetMergePlan {
        writes,
        auto_merged_files,
        kept_library_files,
        took_target_files,
        conflicts,
    })
}

fn describe_target_conflict(kind: ConflictKind) -> &'static str {
    match kind {
        ConflictKind::Text => "both library and target edited the same lines",
        ConflictKind::Binary => "binary file changed in both library and target",
        ConflictKind::DeletedLocally => "deleted in library, modified in target",
        ConflictKind::DeletedUpstream => "modified in library, deleted in target",
        ConflictKind::AddedBoth => "added with different content in both library and target",
        ConflictKind::BaseGone => "base file is missing from the recorded deployment tree",
        ConflictKind::BaseUnavailable => "base file could not be loaded from the local base store",
    }
}

#[allow(clippy::too_many_arguments)]
fn plan_single_spelling(
    base: Option<SideFile>,
    lib: Option<SideFile>,
    tgt: Option<SideFile>,
    compare_exec: bool,
    writes: &mut BTreeMap<String, PlannedFileWrite>,
    auto_merged: &mut Vec<String>,
    kept_library: &mut Vec<String>,
    took_target: &mut Vec<String>,
    conflicts: &mut Vec<PlannedConflict>,
) -> Result<()> {
    let exec_diff = |a: &SideFile, b: &SideFile| -> bool {
        compare_exec && !is_ignore_path(&a.path) && a.executable != b.executable
    };

    match (base, lib, tgt) {
        (Some(b), Some(l), Some(t)) => {
            let l_unchanged = l.folded_sha256 == b.folded_sha256 && !exec_diff(&l, &b);
            let t_unchanged = t.folded_sha256 == b.folded_sha256 && !exec_diff(&t, &b);
            match (l_unchanged, t_unchanged) {
                (true, true) => {
                    writes.insert(
                        l.path.clone(),
                        PlannedFileWrite {
                            path: l.path,
                            bytes: l.bytes,
                            executable: l.executable,
                            unix_mode: l.unix_mode.or(t.unix_mode),
                        },
                    );
                }
                (true, false) => {
                    took_target.push(t.path.clone());
                    writes.insert(
                        t.path.clone(),
                        PlannedFileWrite {
                            path: t.path,
                            bytes: t.bytes,
                            executable: t.executable,
                            unix_mode: t.unix_mode.or(l.unix_mode),
                        },
                    );
                }
                (false, true) => {
                    kept_library.push(l.path.clone());
                    writes.insert(
                        l.path.clone(),
                        PlannedFileWrite {
                            path: l.path,
                            bytes: l.bytes,
                            executable: l.executable,
                            unix_mode: l.unix_mode.or(t.unix_mode),
                        },
                    );
                }
                (false, false) if l.folded_sha256 == t.folded_sha256 => {
                    // Both sides produced identical content (or both flipped exec the same way).
                    let merged_exec = if exec_diff(&l, &b) {
                        l.executable
                    } else if exec_diff(&t, &b) {
                        t.executable
                    } else {
                        l.executable
                    };
                    writes.insert(
                        l.path.clone(),
                        PlannedFileWrite {
                            path: l.path,
                            bytes: l.bytes,
                            executable: merged_exec,
                            unix_mode: l.unix_mode.or(t.unix_mode),
                        },
                    );
                }
                (false, false) => {
                    let both_text =
                        skill_update_merge::is_text(&l.bytes) && skill_update_merge::is_text(&t.bytes);
                    if !both_text {
                        conflicts.push(PlannedConflict {
                            path: l.path.clone(),
                            kind: ConflictKind::Binary,
                            description: describe_target_conflict(ConflictKind::Binary).to_string(),
                            base_path: Some(b.path),
                            library_path: Some(l.path.clone()),
                            target_path: Some(t.path),
                            alias_paths: vec![l.path],
                        });
                        return Ok(());
                    }
                    match skill_update_merge::merge_text(&b.bytes, &l.bytes, &t.bytes)? {
                        Some(merged) => {
                            let merged = if skill_update_merge::uses_crlf(&l.bytes) {
                                skill_update_merge::to_crlf(&merged)
                            } else {
                                merged
                            };
                            let merged_exec = if exec_diff(&l, &b) {
                                l.executable
                            } else if exec_diff(&t, &b) {
                                t.executable
                            } else {
                                b.executable
                            };
                            auto_merged.push(l.path.clone());
                            writes.insert(
                                l.path.clone(),
                                PlannedFileWrite {
                                    path: l.path,
                                    bytes: merged,
                                    executable: merged_exec,
                                    unix_mode: l.unix_mode.or(t.unix_mode),
                                },
                            );
                        }
                        None => {
                            conflicts.push(PlannedConflict {
                                path: l.path.clone(),
                                kind: ConflictKind::Text,
                                description: describe_target_conflict(ConflictKind::Text)
                                    .to_string(),
                                base_path: Some(b.path),
                                library_path: Some(l.path.clone()),
                                target_path: Some(t.path),
                                alias_paths: vec![l.path],
                            });
                        }
                    }
                }
            }
        }
        // Deleted in target: check BOTH content AND Unix executable bit (`CODEX-W2-19`).
        (Some(b), Some(l), None) => {
            let l_unchanged = l.folded_sha256 == b.folded_sha256 && !exec_diff(&l, &b);
            if !l_unchanged {
                let description = if l.folded_sha256 == b.folded_sha256 {
                    "executable mode changed in library, deleted in target".to_string()
                } else {
                    describe_target_conflict(ConflictKind::DeletedUpstream).to_string()
                };
                conflicts.push(PlannedConflict {
                    path: l.path.clone(),
                    kind: ConflictKind::DeletedUpstream,
                    description,
                    base_path: Some(b.path),
                    library_path: Some(l.path.clone()),
                    target_path: None,
                    alias_paths: vec![l.path],
                });
            }
        }
        // Deleted in library: check BOTH content AND Unix executable bit (`CODEX-W2-19`).
        (Some(b), None, Some(t)) => {
            let t_unchanged = t.folded_sha256 == b.folded_sha256 && !exec_diff(&t, &b);
            if !t_unchanged {
                let description = if t.folded_sha256 == b.folded_sha256 {
                    "deleted in library, executable mode changed in target".to_string()
                } else {
                    describe_target_conflict(ConflictKind::DeletedLocally).to_string()
                };
                conflicts.push(PlannedConflict {
                    path: t.path.clone(),
                    kind: ConflictKind::DeletedLocally,
                    description,
                    base_path: Some(b.path),
                    library_path: None,
                    target_path: Some(t.path.clone()),
                    alias_paths: vec![t.path],
                });
            }
        }
        (Some(_), None, None) | (None, None, None) => {}
        (None, Some(l), None) => {
            kept_library.push(l.path.clone());
            writes.insert(
                l.path.clone(),
                PlannedFileWrite {
                    path: l.path,
                    bytes: l.bytes,
                    executable: l.executable,
                    unix_mode: l.unix_mode,
                },
            );
        }
        (None, None, Some(t)) => {
            took_target.push(t.path.clone());
            writes.insert(
                t.path.clone(),
                PlannedFileWrite {
                    path: t.path,
                    bytes: t.bytes,
                    executable: t.executable,
                    unix_mode: t.unix_mode,
                },
            );
        }
        (None, Some(l), Some(t)) => {
            if l.folded_sha256 == t.folded_sha256 && !exec_diff(&l, &t) {
                writes.insert(
                    l.path.clone(),
                    PlannedFileWrite {
                        path: l.path,
                        bytes: l.bytes,
                        executable: l.executable,
                        unix_mode: l.unix_mode.or(t.unix_mode),
                    },
                );
            } else {
                conflicts.push(PlannedConflict {
                    path: l.path.clone(),
                    kind: ConflictKind::AddedBoth,
                    description: describe_target_conflict(ConflictKind::AddedBoth).to_string(),
                    base_path: None,
                    library_path: Some(l.path.clone()),
                    target_path: Some(t.path),
                    alias_paths: vec![l.path],
                });
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn plan_case_alias_group(
    base: Option<SideFile>,
    lib: Option<SideFile>,
    tgt: Option<SideFile>,
    compare_exec: bool,
    writes: &mut BTreeMap<String, PlannedFileWrite>,
    kept_library: &mut Vec<String>,
    took_target: &mut Vec<String>,
    conflicts: &mut Vec<PlannedConflict>,
) {
    let exec_diff = |a: &SideFile, b: &SideFile| -> bool {
        compare_exec && !is_ignore_path(&a.path) && a.executable != b.executable
    };

    match (base, lib, tgt) {
        (Some(b), Some(l), Some(t)) => {
            let tgt_untouched =
                t.path == b.path && t.folded_sha256 == b.folded_sha256 && !exec_diff(&t, &b);
            let lib_untouched =
                l.path == b.path && l.folded_sha256 == b.folded_sha256 && !exec_diff(&l, &b);

            // Unambiguous one-sided case-only rename (library renamed, target untouched).
            if tgt_untouched {
                kept_library.push(l.path.clone());
                writes.insert(
                    l.path.clone(),
                    PlannedFileWrite {
                        path: l.path,
                        bytes: l.bytes,
                        executable: l.executable,
                        unix_mode: l.unix_mode.or(t.unix_mode),
                    },
                );
                return;
            }
            // Unambiguous one-sided case-only rename (target renamed, library untouched).
            if lib_untouched {
                took_target.push(t.path.clone());
                writes.insert(
                    t.path.clone(),
                    PlannedFileWrite {
                        path: t.path,
                        bytes: t.bytes,
                        executable: t.executable,
                        unix_mode: t.unix_mode.or(l.unix_mode),
                    },
                );
                return;
            }
            // Both sides chose the exact same new spelling, content, and mode.
            if l.path == t.path && l.folded_sha256 == t.folded_sha256 && !exec_diff(&l, &t) {
                writes.insert(
                    l.path.clone(),
                    PlannedFileWrite {
                        path: l.path,
                        bytes: l.bytes,
                        executable: l.executable,
                        unix_mode: l.unix_mode.or(t.unix_mode),
                    },
                );
                return;
            }

            let kind = if skill_update_merge::is_text(&l.bytes)
                && skill_update_merge::is_text(&t.bytes)
            {
                ConflictKind::Text
            } else {
                ConflictKind::Binary
            };
            let mut aliases = vec![l.path.clone(), t.path.clone(), b.path.clone()];
            aliases.sort();
            aliases.dedup();
            conflicts.push(PlannedConflict {
                path: l.path.clone(),
                kind,
                description: format!(
                    "case-insensitive path collision between library {:?} and target {:?}",
                    l.path, t.path
                ),
                base_path: Some(b.path),
                library_path: Some(l.path),
                target_path: Some(t.path),
                alias_paths: aliases,
            });
        }
        // Library renamed `b.path -> l.path` while target deleted `b.path`.
        (Some(b), Some(l), None) => {
            let mut aliases = vec![l.path.clone(), b.path.clone()];
            aliases.sort();
            aliases.dedup();
            conflicts.push(PlannedConflict {
                path: l.path.clone(),
                kind: ConflictKind::DeletedUpstream,
                description: format!(
                    "renamed in library ({:?} -> {:?}), deleted in target",
                    b.path, l.path
                ),
                base_path: Some(b.path),
                library_path: Some(l.path),
                target_path: None,
                alias_paths: aliases,
            });
        }
        // Target renamed `b.path -> t.path` while library deleted `b.path`.
        (Some(b), None, Some(t)) => {
            let mut aliases = vec![t.path.clone(), b.path.clone()];
            aliases.sort();
            aliases.dedup();
            conflicts.push(PlannedConflict {
                path: t.path.clone(),
                kind: ConflictKind::DeletedLocally,
                description: format!(
                    "deleted in library, renamed in target ({:?} -> {:?})",
                    b.path, t.path
                ),
                base_path: Some(b.path),
                library_path: None,
                target_path: Some(t.path),
                alias_paths: aliases,
            });
        }
        // Independent add/add under colliding case spellings (e.g. `Notes.md` vs `notes.md`).
        (None, Some(l), Some(t)) => {
            let mut aliases = vec![l.path.clone(), t.path.clone()];
            aliases.sort();
            aliases.dedup();
            conflicts.push(PlannedConflict {
                path: l.path.clone(),
                kind: ConflictKind::AddedBoth,
                description: format!(
                    "case-insensitive path collision between library {:?} and target {:?}",
                    l.path, t.path
                ),
                base_path: None,
                library_path: Some(l.path),
                target_path: Some(t.path),
                alias_paths: aliases,
            });
        }
        // Single surviving side with a different spelling than absent peers.
        (None, Some(l), None) => {
            kept_library.push(l.path.clone());
            writes.insert(
                l.path.clone(),
                PlannedFileWrite {
                    path: l.path,
                    bytes: l.bytes,
                    executable: l.executable,
                    unix_mode: l.unix_mode,
                },
            );
        }
        (None, None, Some(t)) => {
            took_target.push(t.path.clone());
            writes.insert(
                t.path.clone(),
                PlannedFileWrite {
                    path: t.path,
                    bytes: t.bytes,
                    executable: t.executable,
                    unix_mode: t.unix_mode,
                },
            );
        }
        (Some(_), None, None) | (None, None, None) => {}
    }
}

/// Detect file-vs-directory prefix collisions (all filesystems) and parent
/// directory case-spelling collisions (case-insensitive filesystems) among
/// surviving writes, turning colliding paths into explicit conflicts.
fn detect_structural_collisions(
    writes: &mut BTreeMap<String, PlannedFileWrite>,
    conflicts: &mut Vec<PlannedConflict>,
    base_tree: &DeploymentTreeData,
    center_obs: &ObservedSkillDir,
    target_obs: &ObservedSkillDir,
    case_insensitive: bool,
) {
    let paths: Vec<String> = writes.keys().cloned().collect();
    let mut colliding_paths: BTreeSet<String> = BTreeSet::new();

    // 1. File-vs-directory collisions (`a/b` as file AND `a/b/c` under dir `a/b`).
    let mut dir_prefixes: HashMap<String, Vec<String>> = HashMap::new();
    for path in &paths {
        let segments: Vec<&str> = path.split('/').collect();
        let mut prefix = String::new();
        for seg in &segments[..segments.len().saturating_sub(1)] {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(seg);
            dir_prefixes
                .entry(group_key(&prefix, case_insensitive))
                .or_default()
                .push(path.clone());
        }
    }
    for path in &paths {
        let key = group_key(path, case_insensitive);
        if let Some(children) = dir_prefixes.get(&key) {
            colliding_paths.insert(path.clone());
            for child in children {
                colliding_paths.insert(child.clone());
            }
        }
    }

    // 2. Parent directory case-spelling collisions (`Sub/a.md` vs `sub/b.md` on CI FS).
    if case_insensitive {
        let mut dir_spellings: HashMap<String, BTreeMap<String, Vec<String>>> = HashMap::new();
        for path in &paths {
            let segments: Vec<&str> = path.split('/').collect();
            let mut prefix = String::new();
            for seg in &segments[..segments.len().saturating_sub(1)] {
                if !prefix.is_empty() {
                    prefix.push('/');
                }
                prefix.push_str(seg);
                dir_spellings
                    .entry(fold_merge_path(&prefix, true))
                    .or_default()
                    .entry(prefix.clone())
                    .or_default()
                    .push(path.clone());
            }
        }
        for spellings in dir_spellings.values() {
            if spellings.len() > 1 {
                for group_paths in spellings.values() {
                    for p in group_paths {
                        colliding_paths.insert(p.clone());
                    }
                }
            }
        }
    }

    for path in colliding_paths {
        writes.remove(&path);
        let in_base = base_tree.blobs.contains_key(&path).then(|| path.clone());
        let in_lib = center_obs.raw_files.contains_key(&path).then(|| path.clone());
        let in_tgt = target_obs.raw_files.contains_key(&path).then(|| path.clone());
        conflicts.push(PlannedConflict {
            path: path.clone(),
            kind: ConflictKind::AddedBoth,
            description: format!(
                "path {path:?} collides with a directory or differently-cased parent directory on the other side"
            ),
            base_path: in_base,
            library_path: in_lib,
            target_path: in_tgt,
            alias_paths: vec![path],
        });
    }
}

/// Apply a caller's resolution for `conflict` onto the final `writes` map,
/// removing any losing alias spelling and preserving the winning side's exact
/// spelling, bytes, and Unix executable bit (`CODEX-W2-3`, `CODEX-W2-19`).
pub(crate) fn apply_resolution_to_writes(
    conflict: &PlannedConflict,
    choice: &TargetResolutionChoice,
    center_obs: &ObservedSkillDir,
    target_obs: &ObservedSkillDir,
    writes: &mut BTreeMap<String, PlannedFileWrite>,
) -> Result<()> {
    for alias in &conflict.alias_paths {
        writes.remove(alias);
    }
    match choice {
        TargetResolutionChoice::KeepLibrary => {
            if let Some(lib_path) = conflict.library_path.as_deref() {
                if let Some(bytes) = center_obs.raw_files.get(lib_path) {
                    let executable = center_obs
                        .managed_manifest
                        .executables
                        .get(lib_path)
                        .copied()
                        .unwrap_or(false);
                    writes.insert(
                        lib_path.to_string(),
                        PlannedFileWrite {
                            path: lib_path.to_string(),
                            bytes: bytes.clone(),
                            executable,
                            unix_mode: center_obs.file_modes.get(lib_path).copied(),
                        },
                    );
                }
            }
        }
        TargetResolutionChoice::KeepTarget => {
            if let Some(tgt_path) = conflict.target_path.as_deref() {
                if let Some(bytes) = target_obs.raw_files.get(tgt_path) {
                    let executable = target_obs
                        .managed_manifest
                        .executables
                        .get(tgt_path)
                        .copied()
                        .unwrap_or(false);
                    writes.insert(
                        tgt_path.to_string(),
                        PlannedFileWrite {
                            path: tgt_path.to_string(),
                            bytes: bytes.clone(),
                            executable,
                            unix_mode: target_obs.file_modes.get(tgt_path).copied(),
                        },
                    );
                }
            }
        }
        TargetResolutionChoice::CustomContent { content } => {
            if skill_update_merge::has_conflict_markers(content.as_bytes()) {
                bail!(
                    "custom resolution for {:?} still contains conflict markers",
                    conflict.path
                );
            }
            let executable = conflict
                .library_path
                .as_deref()
                .and_then(|p| center_obs.managed_manifest.executables.get(p).copied())
                .or_else(|| {
                    conflict
                        .target_path
                        .as_deref()
                        .and_then(|p| target_obs.managed_manifest.executables.get(p).copied())
                })
                .unwrap_or(false);
            let unix_mode = conflict
                .library_path
                .as_deref()
                .and_then(|p| center_obs.file_modes.get(p).copied())
                .or_else(|| {
                    conflict
                        .target_path
                        .as_deref()
                        .and_then(|p| target_obs.file_modes.get(p).copied())
                });
            writes.insert(
                conflict.path.clone(),
                PlannedFileWrite {
                    path: conflict.path.clone(),
                    bytes: content.as_bytes().to_vec(),
                    executable,
                    unix_mode,
                },
            );
        }
    }
    Ok(())
}

/// Build the user-facing conflict DTO using the exact side-specific spellings
/// from immutable observations (`CODEX-W2-3`).
pub(crate) fn build_conflict_dto_from_observations(
    conflict: &PlannedConflict,
    base_tree: &DeploymentTreeData,
    center_obs: &ObservedSkillDir,
    target_obs: &ObservedSkillDir,
) -> TargetMergeConflictDto {
    let base_bytes = conflict
        .base_path
        .as_deref()
        .and_then(|p| base_tree.blobs.get(p))
        .map(|b| b.bytes.as_slice());
    let lib_bytes = conflict
        .library_path
        .as_deref()
        .and_then(|p| center_obs.raw_files.get(p))
        .map(Vec::as_slice);
    let tgt_bytes = conflict
        .target_path
        .as_deref()
        .and_then(|p| target_obs.raw_files.get(p))
        .map(Vec::as_slice);

    let is_binary = conflict.kind == ConflictKind::Binary
        || base_bytes.is_some_and(|b| !skill_update_merge::is_text(b))
        || lib_bytes.is_some_and(|b| !skill_update_merge::is_text(b))
        || tgt_bytes.is_some_and(|b| !skill_update_merge::is_text(b));

    let to_text = |bytes: Option<&[u8]>| -> Option<String> {
        if is_binary {
            return None;
        }
        bytes.and_then(|b| std::str::from_utf8(b).ok().map(str::to_string))
    };

    TargetMergeConflictDto {
        path: conflict.path.clone(),
        kind: conflict.kind,
        description: conflict.description.clone(),
        base_content: to_text(base_bytes),
        library_content: to_text(lib_bytes),
        target_content: to_text(tgt_bytes),
        base_present: base_bytes.is_some(),
        library_present: lib_bytes.is_some(),
        target_present: tgt_bytes.is_some(),
        is_binary,
    }
}

/// Materialize `writes` into an empty `merged_dir` and verify exact relative
/// path count, exact on-disk spellings, exact content hashes, and (on Unix)
/// exact executable bits BEFORE either swap runs (`CODEX-W2-3`).
pub(crate) fn materialize_and_verify_merged_dir(
    writes: &BTreeMap<String, PlannedFileWrite>,
    merged_dir: &Path,
) -> Result<()> {
    if merged_dir.exists() {
        bail!(
            "merged staging directory already exists: {}",
            merged_dir.display()
        );
    }
    std::fs::create_dir_all(merged_dir)
        .with_context(|| format!("failed to create {}", merged_dir.display()))?;

    for write in writes.values() {
        let dest = merged_dir.join(&write.path);
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        write_file_preserving_mode(&dest, &write.bytes, write.unix_mode, write.executable)?;
    }

    verify_staged_merged_dir(writes, merged_dir)
}

/// Walk `merged_dir` reading actual directory entries on disk and verify that
/// exact path count, spellings, raw hashes, and (on Unix) exact file modes
/// match `expected` (`CODEX-W2-3`, `R2-03`, `R2-12`).
pub(crate) fn verify_staged_merged_dir(
    expected: &BTreeMap<String, PlannedFileWrite>,
    merged_dir: &Path,
) -> Result<()> {
    let mut actual: BTreeMap<String, (String, u32)> = BTreeMap::new();
    for entry in WalkDir::new(merged_dir).min_depth(1).follow_links(false) {
        let entry = entry.with_context(|| format!("failed to verify {}", merged_dir.display()))?;
        let ft = entry.file_type();
        if ft.is_dir() {
            continue;
        }
        if !ft.is_file() {
            bail!(
                "staged merge directory contains unexpected non-file entry {}",
                entry.path().display()
            );
        }
        let rel = slash_path(entry.path().strip_prefix(merged_dir).unwrap_or(entry.path()));
        let bytes = std::fs::read(entry.path())
            .with_context(|| format!("failed to read staged file {}", entry.path().display()))?;
        let hash = hex::encode(Sha256::digest(&bytes));
        #[cfg(unix)]
        let mode = {
            use std::os::unix::fs::PermissionsExt;
            entry.metadata()?.permissions().mode() & 0o777
        };
        #[cfg(not(unix))]
        let mode = 0u32;
        actual.insert(rel, (hash, mode));
    }

    if actual.len() != expected.len() {
        bail!(
            "staged merge verification failed: expected {} file(s), found {} on disk (possible case-insensitive path collision)",
            expected.len(),
            actual.len()
        );
    }

    for (path, planned) in expected {
        let Some((actual_hash, _actual_mode)) = actual.get(path) else {
            bail!(
                "staged merge verification failed: expected exact spelling {path:?} is missing on disk"
            );
        };
        let expected_hash = hex::encode(Sha256::digest(&planned.bytes));
        if *actual_hash != expected_hash {
            bail!(
                "staged merge verification failed: staged bytes for {path:?} do not match the merge plan"
            );
        }
        #[cfg(unix)]
        {
            let expected_mode = compute_file_unix_mode(planned.unix_mode, planned.executable);
            if *_actual_mode != expected_mode {
                bail!(
                    "staged merge verification failed: staged mode {:04o} for {path:?} does not match planned mode {:04o}",
                    _actual_mode,
                    expected_mode
                );
            }
        }
    }

    Ok(())
}
