//! Structured `facet:value` tag parser and dry-runnable migration engine (`B-10` / `F20`).
//!
//! Tags remain stored verbatim in `skill_tags` and `.skills-manager/skills/<id>.json`
//! (`SkillMetaFile.tags`) with zero schema bump. Known persisted prefixes are
//! `domain:`, `workflow:`, and `origin:`; unprefixed tags default to `domain`
//! (`is_prefixed: false`), preserving 100% compatibility with upstream builds.
//!
//! Safety invariants:
//! - Explicit workflow and origin tags take precedence over source-pack name
//!   matching (`CODEX-W10-W1-3`).
//! - Destructive drop actions revalidate `expected_skill_ids` under `RepoLock`
//!   so stale previews fail closed without stripping unrelated owner tags, and
//!   only affected skills' `.skills-manager/skills/<id>.json` records are touched
//!   (leaving unindexed incoming metadata records intact).
//! - All custom `Rename` targets are validated with `parse_tag` before mutating,
//!   zero-affected no-ops are counted under `skipped_tags`, and mid-batch metadata
//!   write failures roll back both SQLite and disk metadata atomically
//!   (`CODEX-W10-W1-4`, `AGY-W10-W1-7`).

use anyhow::{bail, Context, Result};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use super::curation_notes;
use super::packs;
use super::skill_store::{SkillRecord, SkillStore};
use super::sync_metadata::{self, DeferredEditsSnapshot, DeferredSkillTagDelta, SkillMetaFile};

/// Typed validation failure for caller-supplied tag facet migration actions
/// (`AGY-W10-W2-6`), enabling exact `AppError::invalid_input` mapping without
/// brittle substring heuristics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagFacetValidationError(pub String);

impl std::fmt::Display for TagFacetValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TagFacetValidationError {}

/// Typed I/O, lock, or metadata-containment failure during tag facet migration
/// (`AGY-W10-W2-6`), enabling exact `AppError::io` mapping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagFacetIoError(pub String);

impl std::fmt::Display for TagFacetIoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TagFacetIoError {}

/// Known persisted tag facet categories.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TagFacet {
    Domain,
    Workflow,
    Origin,
    Custom,
}

impl TagFacet {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Domain => "domain",
            Self::Workflow => "workflow",
            Self::Origin => "origin",
            Self::Custom => "custom",
        }
    }
}

/// Parsed representation of one persisted tag string.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedTag {
    pub raw: String,
    pub facet: TagFacet,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_facet: Option<String>,
    pub value: String,
    pub is_prefixed: bool,
}

/// Action proposed or executed for one existing flat tag during facet migration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TagFacetMigrationActionKind {
    DropRedundantSource,
    Rename,
    DropLegacyProfile,
    KeepAlreadyFaceted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagFacetMigrationAction {
    pub from_tag: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_tag: Option<String>,
    pub action: TagFacetMigrationActionKind,
    pub reason: String,
    pub affected_skill_count: usize,
    pub affected_skill_ids: Vec<String>,
    /// Exact carrier skill IDs authorized when the plan was previewed. Under
    /// `RepoLock`, destructive drops fail closed if any unexpected skill now
    /// carries `from_tag` (`CODEX-W10-W1-3`).
    #[serde(default)]
    pub expected_skill_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagFacetMigrationPlan {
    pub actions: Vec<TagFacetMigrationAction>,
    pub total_tags_inspected: usize,
    pub total_skills_affected: usize,
    pub drop_profile_tags: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagFacetMigrationReport {
    pub dry_run: bool,
    pub applied_actions: usize,
    pub renamed_tags: usize,
    pub deleted_tags: usize,
    pub skipped_tags: usize,
    pub affected_skill_ids: Vec<String>,
    pub actions: Vec<TagFacetMigrationAction>,
}

const KNOWN_WORKFLOW_TAGS: &[&str] = &[
    "no-upstream",
    "needs-port",
    "reviewed-adopted",
    "needs-review",
    "deprecated",
    "wip",
    "hold",
];

#[cfg(test)]
std::thread_local! {
    static TEST_FAIL_MIGRATION_WRITE_AT_STEP: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
    static TEST_MIGRATION_WRITE_COUNTER: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static TEST_METADATA_SCAN_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn check_test_migration_write_fault(skill_id: &str) -> Result<()> {
    let fail_at = TEST_FAIL_MIGRATION_WRITE_AT_STEP.with(std::cell::Cell::get);
    if let Some(target_step) = fail_at {
        let current = TEST_MIGRATION_WRITE_COUNTER.with(|c| {
            let next = c.get() + 1;
            c.set(next);
            next
        });
        if current == target_step {
            bail!("simulated tag migration metadata write failure at step {current} ({skill_id})");
        }
    }
    Ok(())
}

#[cfg(not(test))]
#[inline]
fn check_test_migration_write_fault(_skill_id: &str) -> Result<()> {
    Ok(())
}

fn is_valid_custom_prefix(prefix: &str) -> bool {
    let mut chars = prefix.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_lowercase() && !first.is_ascii_digit() {
        return false;
    }
    chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

/// Parse a persisted tag into its facet and value.
///
/// Rejects malformed edge cases (`""`, `":value"`, `"domain:"`, `"foo:"`).
/// Multiple colons preserve everything after the first colon in `value`
/// (`"domain:sub:topic"` -> `facet = Domain, value = "sub:topic"`).
pub fn parse_tag(raw: &str) -> Option<ParsedTag> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    if let Some((raw_prefix, raw_value)) = trimmed.split_once(':') {
        let prefix = raw_prefix.trim();
        let value = raw_value.trim();
        if prefix.is_empty() || value.is_empty() {
            return None;
        }
        let lower_prefix = prefix.to_ascii_lowercase();
        return match lower_prefix.as_str() {
            "domain" => Some(ParsedTag {
                raw: trimmed.to_string(),
                facet: TagFacet::Domain,
                custom_facet: None,
                value: value.to_string(),
                is_prefixed: true,
            }),
            "workflow" => Some(ParsedTag {
                raw: trimmed.to_string(),
                facet: TagFacet::Workflow,
                custom_facet: None,
                value: value.to_string(),
                is_prefixed: true,
            }),
            "origin" => Some(ParsedTag {
                raw: trimmed.to_string(),
                facet: TagFacet::Origin,
                custom_facet: None,
                value: value.to_string(),
                is_prefixed: true,
            }),
            _ if is_valid_custom_prefix(prefix) => Some(ParsedTag {
                raw: trimmed.to_string(),
                facet: TagFacet::Custom,
                custom_facet: Some(prefix.to_string()),
                value: value.to_string(),
                is_prefixed: true,
            }),
            _ => None,
        };
    }

    Some(ParsedTag {
        raw: trimmed.to_string(),
        facet: TagFacet::Domain,
        custom_facet: None,
        value: trimmed.to_string(),
        is_prefixed: false,
    })
}

/// Format a facet + value into its canonical persisted `facet:value` string.
pub fn format_faceted_tag(
    facet: TagFacet,
    custom_facet: Option<&str>,
    value: &str,
) -> Result<String> {
    let value = value.trim();
    if value.is_empty() {
        bail!("Facet tag value cannot be empty");
    }
    let prefix = match facet {
        TagFacet::Domain => "domain",
        TagFacet::Workflow => "workflow",
        TagFacet::Origin => "origin",
        TagFacet::Custom => {
            let custom = custom_facet.map(str::trim).unwrap_or("");
            if !is_valid_custom_prefix(custom) {
                bail!("Invalid custom facet prefix: {custom:?}");
            }
            custom
        }
    };
    Ok(format!("{prefix}:{value}"))
}

fn is_redundant_source_tag(
    tag_lower: &str,
    carrying_skill_ids: &[String],
    pack_slugs_by_skill: &HashMap<String, Vec<String>>,
) -> bool {
    if carrying_skill_ids.is_empty() {
        return false;
    }
    carrying_skill_ids.iter().all(|skill_id| {
        pack_slugs_by_skill
            .get(skill_id)
            .is_some_and(|slugs| slugs.iter().any(|slug| slug == tag_lower))
    })
}

/// Inspect existing tags in `store` and build a deterministic, non-mutating
/// migration plan from flat tags to `facet:value` tags.
pub fn plan_tag_facet_migration(
    store: &SkillStore,
    drop_profile_tags: bool,
) -> Result<TagFacetMigrationPlan> {
    let skills = store.get_all_skills_strict()?;
    let tags_map = store.get_tags_map()?;
    Ok(plan_tag_facet_migration_from_inputs(
        &skills,
        &tags_map,
        drop_profile_tags,
    ))
}

pub(crate) fn plan_tag_facet_migration_from_inputs(
    skills: &[SkillRecord],
    tags_map: &HashMap<String, Vec<String>>,
    drop_profile_tags: bool,
) -> TagFacetMigrationPlan {
    let pack_slugs_by_skill: HashMap<String, Vec<String>> = skills
        .iter()
        .map(|skill| {
            let identity = packs::derive_skill_pack(skill);
            (skill.id.clone(), packs::pack_slug_candidates(&identity))
        })
        .collect();

    let mut skills_by_tag: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (skill_id, tags) in tags_map {
        for tag in tags {
            let trimmed = tag.trim();
            if !trimmed.is_empty() {
                skills_by_tag
                    .entry(trimmed.to_string())
                    .or_default()
                    .push(skill_id.clone());
            }
        }
    }

    let mut actions = Vec::new();
    let mut all_affected_skills: HashSet<String> = HashSet::new();

    for (tag, mut skill_ids) in skills_by_tag {
        skill_ids.sort();
        skill_ids.dedup();

        // Precedence (`CODEX-W10-W1-3`):
        // 1. Already faceted (`domain:*` / `workflow:*` / `origin:*` / custom)
        // 2. Explicit workflow tags (even if a repo happens to be named `needs-port`)
        // 3. Explicit origin/provenance tags (`hermes-learned`, `profile-*`)
        // 4. Redundant source-pack tags (only when every carrying skill's pack matches)
        // 5. Remaining topic/domain tags -> `domain:<tag>`
        let (action_kind, to_tag, reason) = match parse_tag(&tag) {
            Some(parsed) if parsed.is_prefixed => (
                TagFacetMigrationActionKind::KeepAlreadyFaceted,
                Some(tag.clone()),
                format!("Already uses `{}` facet prefix", parsed.facet.as_str()),
            ),
            _ => {
                let lower = tag.to_ascii_lowercase();
                if KNOWN_WORKFLOW_TAGS.contains(&lower.as_str()) {
                    (
                        TagFacetMigrationActionKind::Rename,
                        Some(format!("workflow:{lower}")),
                        "Workflow status tag".to_string(),
                    )
                } else if lower == "hermes-learned" {
                    (
                        TagFacetMigrationActionKind::Rename,
                        Some("origin:hermes-learned".to_string()),
                        "Agent provenance tag".to_string(),
                    )
                } else if lower.starts_with("profile-") && lower.len() > "profile-".len() {
                    if drop_profile_tags {
                        (
                            TagFacetMigrationActionKind::DropLegacyProfile,
                            None,
                            "Legacy profile tag retired in favor of composable presets".to_string(),
                        )
                    } else {
                        (
                            TagFacetMigrationActionKind::Rename,
                            Some(format!("origin:{lower}")),
                            "Legacy profile provenance tag (pass drop_profile_tags to remove)"
                                .to_string(),
                        )
                    }
                } else if is_redundant_source_tag(&lower, &skill_ids, &pack_slugs_by_skill) {
                    (
                        TagFacetMigrationActionKind::DropRedundantSource,
                        None,
                        "Duplicates the skill's derived source pack identity".to_string(),
                    )
                } else {
                    (
                        TagFacetMigrationActionKind::Rename,
                        Some(format!("domain:{tag}")),
                        "Topic / domain tag".to_string(),
                    )
                }
            }
        };

        if action_kind != TagFacetMigrationActionKind::KeepAlreadyFaceted {
            for id in &skill_ids {
                all_affected_skills.insert(id.clone());
            }
        }

        actions.push(TagFacetMigrationAction {
            from_tag: tag,
            to_tag,
            action: action_kind,
            reason,
            affected_skill_count: skill_ids.len(),
            expected_skill_ids: skill_ids.clone(),
            affected_skill_ids: skill_ids,
        });
    }

    let total_tags_inspected = actions.len();
    TagFacetMigrationPlan {
        actions,
        total_tags_inspected,
        total_skills_affected: all_affected_skills.len(),
        drop_profile_tags,
    }
}

fn snapshot_regular_file(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if curation_notes::is_symlink_or_reparse(&meta) || !meta.is_file() {
                bail!(
                    "Refusing tag migration write: '{}' is a symlink, junction, or non-regular file",
                    path.display()
                );
            }
            Ok(Some(fs::read(path)?))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

fn restore_snapshot_file(path: &Path, prior: Option<&[u8]>) -> Result<()> {
    match prior {
        Some(bytes) => {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            let tmp = path.with_extension(format!("rollback.tmp.{}", uuid::Uuid::now_v7()));
            fs::write(&tmp, bytes)?;
            fs::rename(&tmp, path)?;
            Ok(())
        }
        None => match fs::symlink_metadata(path) {
            Ok(meta) if !curation_notes::is_symlink_or_reparse(&meta) && meta.is_file() => {
                fs::remove_file(path)?;
                Ok(())
            }
            Ok(_) => bail!(
                "Refusing rollback removal of non-regular file {}",
                path.display()
            ),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err.into()),
        },
    }
}

fn authorized_skill_set(item: &TagFacetMigrationAction) -> HashSet<&str> {
    let source = if !item.expected_skill_ids.is_empty() {
        &item.expected_skill_ids
    } else {
        &item.affected_skill_ids
    };
    source.iter().map(String::as_str).collect()
}

fn validate_action_targets(actions: &[TagFacetMigrationAction]) -> Result<()> {
    for item in actions {
        if item.action == TagFacetMigrationActionKind::Rename {
            let Some(to) = item.to_tag.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
                return Err(TagFacetValidationError(format!(
                    "Tag migration rename action for {:?} is missing a non-empty target tag",
                    item.from_tag
                ))
                .into());
            };
            if parse_tag(to).is_none() {
                return Err(TagFacetValidationError(format!(
                    "Invalid target tag {:?} for tag migration action {:?}",
                    to, item.from_tag
                ))
                .into());
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone)]
enum SkillTagDelta {
    Rename { from: String, to: String },
    Remove { tag: String },
}

struct IndexedSkillMetaFile {
    path: PathBuf,
    raw_bytes: Vec<u8>,
    meta: SkillMetaFile,
}

#[derive(Default)]
struct SkillMetadataIndex {
    files_by_skill_id: HashMap<String, Vec<IndexedSkillMetaFile>>,
    disk_carriers_by_tag: HashMap<String, BTreeSet<String>>,
    /// Lowercase filenames of ALL entries present in `.skills-manager/skills/`
    /// (valid JSON, unreadable JSON, non-JSON, etc.) so newly allocated files
    /// never overwrite a foreign-owned canonical filename (`CODEX-W10-W1-4`).
    occupied_names_lower: HashSet<String>,
    /// Lowercase filenames of unreadable `.json` files in `.skills-manager/skills/`.
    unreadable_names_lower: HashSet<String>,
    unreadable_files: Vec<(PathBuf, String)>,
}

fn scan_skill_metadata_dir_once(skills_meta_dir: &Path) -> Result<SkillMetadataIndex> {
    #[cfg(test)]
    TEST_METADATA_SCAN_COUNT.with(|c| c.set(c.get() + 1));

    let mut index = SkillMetadataIndex::default();
    let entries = match fs::read_dir(skills_meta_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(index),
        Err(err) => {
            return Err(err).with_context(|| {
                format!(
                    "Failed to scan skill metadata directory {}",
                    skills_meta_dir.display()
                )
            });
        }
    };

    let mut json_paths: Vec<PathBuf> = Vec::new();
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        if let Some(name) = path.file_name().map(|n| n.to_string_lossy().to_ascii_lowercase()) {
            index.occupied_names_lower.insert(name);
        }
        if path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
        {
            json_paths.push(path);
        }
    }
    json_paths.sort();

    for path in json_paths {
        let meta_fs = fs::symlink_metadata(&path)
            .with_context(|| format!("Failed to inspect {}", path.display()))?;
        if curation_notes::is_symlink_or_reparse(&meta_fs) || !meta_fs.is_file() {
            bail!(
                "Refusing tag migration: '{}' is a symlink, junction, or non-regular file",
                path.display()
            );
        }
        let raw_bytes = fs::read(&path)
            .with_context(|| format!("Failed to read skill metadata {}", path.display()))?;
        match serde_json::from_slice::<SkillMetaFile>(&raw_bytes) {
            Ok(meta) => {
                for tag in &meta.tags {
                    index
                        .disk_carriers_by_tag
                        .entry(tag.clone())
                        .or_default()
                        .insert(meta.skill_id.clone());
                }
                index
                    .files_by_skill_id
                    .entry(meta.skill_id.clone())
                    .or_default()
                    .push(IndexedSkillMetaFile {
                        path,
                        raw_bytes,
                        meta,
                    });
            }
            Err(err) => {
                if let Some(name) = path.file_name().map(|n| n.to_string_lossy().to_ascii_lowercase())
                {
                    index.unreadable_names_lower.insert(name);
                }
                index.unreadable_files.push((path, err.to_string()));
            }
        }
    }

    Ok(index)
}

/// Allocate a free destination path inside `.skills-manager/skills/` for a skill
/// with no existing portable record, honoring `sync_metadata::RecordFiles`
/// collision semantics (`<id>.json`, then `<id>-1.json`, `<id>-2.json`, ...)
/// so a foreign-owned or occupied canonical filename is NEVER overwritten or
/// unlinked on rollback (`CODEX-W10-W1-4`).
fn allocate_free_skill_meta_path(
    skills_meta_dir: &Path,
    skill_id: &str,
    occupied_lower: &mut HashSet<String>,
    unreadable_lower: &HashSet<String>,
) -> Result<PathBuf> {
    let canonical_name = format!("{skill_id}.json");
    let canonical_lower = canonical_name.to_ascii_lowercase();
    if unreadable_lower.contains(&canonical_lower) {
        bail!(
            "Refusing tag migration: canonical metadata file {} is unreadable and may still be arriving",
            skills_meta_dir.join(&canonical_name).display()
        );
    }

    let mut suffix: usize = 0;
    loop {
        let candidate_name = if suffix == 0 {
            canonical_name.clone()
        } else {
            format!("{skill_id}-{suffix}.json")
        };
        let candidate_lower = candidate_name.to_ascii_lowercase();
        let candidate_path = skills_meta_dir.join(&candidate_name);

        if occupied_lower.contains(&candidate_lower) {
            suffix += 1;
            continue;
        }
        match fs::symlink_metadata(&candidate_path) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                occupied_lower.insert(candidate_lower);
                return Ok(candidate_path);
            }
            Ok(_) => {
                occupied_lower.insert(candidate_lower);
                suffix += 1;
            }
            Err(err) => {
                return Err(err).with_context(|| {
                    format!(
                        "Failed to verify free metadata destination {}",
                        candidate_path.display()
                    )
                });
            }
        }
    }
}

fn apply_tag_deltas(existing_tags: &[String], deltas: &[SkillTagDelta]) -> Vec<String> {
    let mut updated = existing_tags.to_vec();
    for delta in deltas {
        match delta {
            SkillTagDelta::Rename { from, to } => {
                if updated.iter().any(|t| t == from) {
                    updated.retain(|t| t != from);
                    if !updated.iter().any(|t| t == to) {
                        updated.push(to.clone());
                    }
                }
            }
            SkillTagDelta::Remove { tag } => {
                updated.retain(|t| t != tag);
            }
        }
    }
    updated.sort();
    updated.dedup();
    updated
}

/// Plan and apply tag facet migration inside a single `RepoLock` critical
/// section so plan and apply cannot race (`sm-9ts.2`).
pub fn plan_and_apply_tag_facet_migration(
    store: &SkillStore,
    drop_profile_tags: bool,
) -> Result<TagFacetMigrationReport> {
    let locked: Result<TagFacetMigrationReport> =
        sync_metadata::with_repo_lock("migrate tag facets", || {
            let plan = plan_tag_facet_migration(store, drop_profile_tags)?;
            validate_action_targets(&plan.actions)?;
            apply_tag_facet_migration_locked(store, plan.actions)
        })
        .map_err(|err| {
            if err.chain().any(|c| {
                c.is::<TagFacetValidationError>()
                    || c.is::<TagFacetIoError>()
                    || c.is::<rusqlite::Error>()
                    || c.is::<std::io::Error>()
            }) {
                err
            } else {
                TagFacetIoError(format!("{err:#}")).into()
            }
        });
    locked
}

/// Apply (or dry-run) a tag facet migration plan.
///
/// When `dry_run == true`, validates all target tags and returns the projected
/// report with zero SQLite or `.skills-manager/` writes.
/// When `dry_run == false`, acquires `RepoLock`, indexes `.skills-manager/skills/*.json`
/// in a single upfront pass, requires positive carrier authorization for every
/// destructive drop across SQLite and disk metadata, applies surgical per-skill
/// tag deltas (preserving unindexed incoming tags on existing files), and rolls
/// back SQLite + all touched files (including non-canonical `<id>-1.json` copies)
/// atomically if any write fails (`CODEX-W10-W1-3`, `CODEX-W10-W1-4`, `AGY-W10-W1-7`).
pub fn apply_tag_facet_migration(
    store: &SkillStore,
    actions: Option<Vec<TagFacetMigrationAction>>,
    dry_run: bool,
) -> Result<TagFacetMigrationReport> {
    if !dry_run && actions.is_none() {
        return plan_and_apply_tag_facet_migration(store, false);
    }

    let actions = match actions {
        Some(custom) => custom,
        None => plan_tag_facet_migration(store, false)?.actions,
    };

    validate_action_targets(&actions)?;

    if dry_run {
        let mut renamed_tags = 0usize;
        let mut deleted_tags = 0usize;
        let mut skipped_tags = 0usize;
        let mut applied_actions = 0usize;
        let mut affected_skills: BTreeSet<String> = BTreeSet::new();

        for item in &actions {
            let carriers = authorized_skill_set(item);
            if carriers.is_empty() {
                skipped_tags += 1;
                continue;
            }
            match item.action {
                TagFacetMigrationActionKind::KeepAlreadyFaceted => {
                    skipped_tags += 1;
                }
                TagFacetMigrationActionKind::Rename => {
                    let target = item.to_tag.as_deref().map(str::trim).unwrap_or("");
                    if target.is_empty() || target == item.from_tag.trim() {
                        skipped_tags += 1;
                    } else {
                        renamed_tags += 1;
                        applied_actions += 1;
                        affected_skills.extend(carriers.into_iter().map(str::to_string));
                    }
                }
                TagFacetMigrationActionKind::DropRedundantSource
                | TagFacetMigrationActionKind::DropLegacyProfile => {
                    deleted_tags += 1;
                    applied_actions += 1;
                    affected_skills.extend(carriers.into_iter().map(str::to_string));
                }
            }
        }
        return Ok(TagFacetMigrationReport {
            dry_run: true,
            applied_actions,
            renamed_tags,
            deleted_tags,
            skipped_tags,
            affected_skill_ids: affected_skills.into_iter().collect(),
            actions,
        });
    }

    sync_metadata::with_repo_lock("migrate tag facets", || {
        apply_tag_facet_migration_locked(store, actions)
    })
    .map_err(|err| {
        if err.chain().any(|c| {
            c.is::<TagFacetValidationError>()
                || c.is::<TagFacetIoError>()
                || c.is::<rusqlite::Error>()
                || c.is::<std::io::Error>()
        }) {
            err
        } else {
            TagFacetIoError(format!("{err:#}")).into()
        }
    })
}

fn apply_tag_facet_migration_locked(
    store: &SkillStore,
    actions: Vec<TagFacetMigrationAction>,
) -> Result<TagFacetMigrationReport> {
    curation_notes::preflight_metadata_root()
        .map_err(|err| TagFacetIoError(format!("{err:#}")))?;
    let skills_meta_dir = sync_metadata::metadata_dir().join("skills");
    curation_notes::preflight_real_dir(&skills_meta_dir)
        .map_err(|err| TagFacetIoError(format!("{err:#}")))?;

        let live_skills = store.get_all_skills_strict()?;
        let skills_by_id: HashMap<String, &SkillRecord> =
            live_skills.iter().map(|s| (s.id.clone(), s)).collect();
        let pack_slugs_by_skill: HashMap<String, Vec<String>> = live_skills
            .iter()
            .map(|skill| {
                let identity = packs::derive_skill_pack(skill);
                (skill.id.clone(), packs::pack_slug_candidates(&identity))
            })
            .collect();

        // Single upfront scan of `.skills-manager/skills/*.json` used for drop
        // authorization, collision-safe allocation, multi-file snapshots, and
        // direct O(affected) writes (`A7`, `C4`).
        let mut meta_index = scan_skill_metadata_dir_once(&skills_meta_dir)?;

        let original_tags_map = store.get_tags_map()?;
        let mut working_tags: BTreeMap<String, Vec<String>> = original_tags_map
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();

        let mut renamed_tags = 0usize;
        let mut deleted_tags = 0usize;
        let mut skipped_tags = 0usize;
        let mut applied_actions = 0usize;
        let mut affected_skill_ids: BTreeSet<String> = BTreeSet::new();
        let mut deltas_by_skill: BTreeMap<String, Vec<SkillTagDelta>> = BTreeMap::new();

        for item in &actions {
            let from = item.from_tag.trim();
            if from.is_empty() {
                skipped_tags += 1;
                continue;
            }
            match item.action {
                TagFacetMigrationActionKind::KeepAlreadyFaceted => {
                    skipped_tags += 1;
                }
                TagFacetMigrationActionKind::Rename => {
                    let to = item.to_tag.as_deref().map(str::trim).unwrap_or("");
                    if to.is_empty() || to == from {
                        skipped_tags += 1;
                        continue;
                    }
                    let mut action_affected = 0usize;
                    for (skill_id, tags) in working_tags.iter_mut() {
                        if tags.iter().any(|t| t == from) {
                            tags.retain(|t| t != from);
                            if !tags.iter().any(|t| t == to) {
                                tags.push(to.to_string());
                            }
                            tags.sort();
                            tags.dedup();
                            affected_skill_ids.insert(skill_id.clone());
                            deltas_by_skill
                                .entry(skill_id.clone())
                                .or_default()
                                .push(SkillTagDelta::Rename {
                                    from: from.to_string(),
                                    to: to.to_string(),
                                });
                            action_affected += 1;
                        }
                    }
                    if action_affected == 0 {
                        skipped_tags += 1;
                    } else {
                        renamed_tags += 1;
                        applied_actions += 1;
                    }
                }
                TagFacetMigrationActionKind::DropRedundantSource
                | TagFacetMigrationActionKind::DropLegacyProfile => {
                    if let Some((bad_path, reason)) = meta_index.unreadable_files.first() {
                        return Err(TagFacetIoError(format!(
                            "Refusing destructive tag drop of {:?}: unreadable portable skill \
                             metadata {} ({reason})",
                            from,
                            bad_path.display()
                        ))
                        .into());
                    }

                    let expected = authorized_skill_set(item);
                    let mut all_carriers: BTreeSet<String> = working_tags
                        .iter()
                        .filter(|(_, tags)| tags.iter().any(|t| t == from))
                        .map(|(id, _)| id.clone())
                        .collect();
                    if let Some(disk_ids) = meta_index.disk_carriers_by_tag.get(from) {
                        all_carriers.extend(disk_ids.iter().cloned());
                    }

                    if all_carriers.is_empty() {
                        skipped_tags += 1;
                        continue;
                    }

                    // Positive drop authorization (`CODEX-W10-W1-3`): empty
                    // `expected_skill_ids` NEVER disables authorization when any
                    // SQLite or portable disk carrier holds `from`.
                    if expected.is_empty() {
                        return Err(TagFacetValidationError(format!(
                            "Refusing destructive drop of {:?}: migration action lists no \
                             authorized carrier skills; re-preview first",
                            from
                        ))
                        .into());
                    }
                    if let Some(unexpected) = all_carriers
                        .iter()
                        .find(|id| !expected.contains(id.as_str()))
                    {
                        return Err(TagFacetValidationError(format!(
                            "Stale tag migration plan: destructive drop of {:?} encountered \
                             unauthorized carrier skill {:?} not in approved plan; re-preview first",
                            from, unexpected
                        ))
                        .into());
                    }

                    // Revalidate pack-slug redundancy under RepoLock across all
                    // SQLite + disk carriers before dropping.
                    if item.action == TagFacetMigrationActionKind::DropRedundantSource {
                        let lower = from.to_ascii_lowercase();
                        let carrier_vec: Vec<String> = all_carriers.iter().cloned().collect();
                        if !is_redundant_source_tag(&lower, &carrier_vec, &pack_slugs_by_skill) {
                            return Err(TagFacetValidationError(format!(
                                "Refusing to drop tag {:?}: it no longer matches the source pack \
                                 of every carrying skill",
                                from
                            ))
                            .into());
                        }
                    }

                    for skill_id in &all_carriers {
                        if let Some(tags) = working_tags.get_mut(skill_id) {
                            tags.retain(|t| t != from);
                        }
                        affected_skill_ids.insert(skill_id.clone());
                        deltas_by_skill
                            .entry(skill_id.clone())
                            .or_default()
                            .push(SkillTagDelta::Remove {
                                tag: from.to_string(),
                            });
                    }
                    deleted_tags += 1;
                    applied_actions += 1;
                }
            }
        }

        if affected_skill_ids.is_empty() {
            return Ok(TagFacetMigrationReport {
                dry_run: false,
                applied_actions: 0,
                renamed_tags: 0,
                deleted_tags: 0,
                skipped_tags,
                affected_skill_ids: Vec::new(),
                actions,
            });
        }

        let affected_list: Vec<String> = affected_skill_ids.iter().cloned().collect();

        // Fail closed before mutating SQLite if any unreadable metadata file
        // occupies an affected skill's canonical filename.
        for (bad_path, reason) in &meta_index.unreadable_files {
            if let Some(stem) = bad_path.file_stem().and_then(|s| s.to_str()) {
                if affected_skill_ids.contains(stem) {
                    bail!(
                        "Refusing tag migration: unreadable skill metadata {} ({reason})",
                        bad_path.display()
                    );
                }
            }
        }

        // Build complete write plan & multi-file rollback journal from the
        // single upfront metadata index BEFORE mutating SQLite (`C3`, `C4`, `A7`).
        let is_deferred = sync_metadata::is_tag_publish_deferred();
        let deferred_snapshot = if is_deferred {
            Some(DeferredEditsSnapshot::read()?)
        } else {
            None
        };
        let deferred_path = sync_metadata::deferred_edits_path();
        let prior_deferred = snapshot_regular_file(&deferred_path)?;

        let mut rollback_snapshots: Vec<(PathBuf, Option<Vec<u8>>)> = Vec::new();
        let mut planned_writes: Vec<(String, PathBuf, SkillMetaFile)> = Vec::new();
        let mut needs_schema_file = false;

        for skill_id in &affected_list {
            let deltas = deltas_by_skill
                .get(skill_id)
                .map(Vec::as_slice)
                .unwrap_or(&[]);

            if let Some(existing_entries) = meta_index.files_by_skill_id.get(skill_id) {
                // Apply surgical tag deltas to EVERY file holding this skill's
                // metadata (canonical `<id>.json` + duplicates like `<id>-1.json`),
                // preserving any extra unindexed incoming tags on disk (`C3`, `C4`).
                // In deferred mode, fold all outstanding prior `DeferredEdits`
                // starting after each record's existing checkpoint FIRST so
                // advancing the checkpoint to the latest sequence can never skip
                // or resurrect an earlier queued deletion (`CODEX-W10-W1-3`).
                for entry in existing_entries {
                    let base_meta = match &deferred_snapshot {
                        Some(snapshot) => snapshot.lay_on_skill_meta(&entry.meta),
                        None => entry.meta.clone(),
                    };
                    let updated_tags = apply_tag_deltas(&base_meta.tags, deltas);
                    let updated_meta = SkillMetaFile {
                        tags: updated_tags,
                        ..base_meta
                    };
                    if updated_meta != entry.meta {
                        rollback_snapshots
                            .push((entry.path.clone(), Some(entry.raw_bytes.clone())));
                        planned_writes.push((
                            skill_id.clone(),
                            entry.path.clone(),
                            updated_meta,
                        ));
                    }
                }
            } else if !is_deferred {
                if let Some(skill) = skills_by_id.get(skill_id) {
                    let tags = working_tags
                        .get(skill_id)
                        .map(Vec::as_slice)
                        .unwrap_or(&[]);
                    let fresh_meta = sync_metadata::build_new_skill_meta(skill, tags)?;
                    let dest_path = allocate_free_skill_meta_path(
                        &skills_meta_dir,
                        skill_id,
                        &mut meta_index.occupied_names_lower,
                        &meta_index.unreadable_names_lower,
                    )?;
                    rollback_snapshots.push((dest_path.clone(), None));
                    planned_writes.push((skill_id.clone(), dest_path, fresh_meta));
                    needs_schema_file = true;
                }
            }
        }

        // Snapshot `.skills-manager/schema.json` before mutating SQLite or disk
        // whenever a fresh record write will publish `schema.json` (`CODEX-W10-W1-4`).
        if needs_schema_file && !is_deferred {
            let schema_path = sync_metadata::metadata_dir().join("schema.json");
            let prior_schema = snapshot_regular_file(&schema_path)?;
            rollback_snapshots.push((schema_path, prior_schema));
        }

        // 1. Atomic SQLite update across all affected skills.
        store.in_write_transaction(|conn| {
            for skill_id in &affected_list {
                conn.execute(
                    "DELETE FROM skill_tags WHERE skill_id = ?1",
                    params![skill_id],
                )?;
                if let Some(tags) = working_tags.get(skill_id) {
                    for tag in tags {
                        conn.execute(
                            "INSERT OR IGNORE INTO skill_tags (skill_id, tag) VALUES (?1, ?2)",
                            params![skill_id, tag],
                        )?;
                    }
                }
            }
            Ok(())
        })?;

        // 2. Direct O(affected) metadata writes with zero extra directory scans.
        let publish_res = (|| -> Result<()> {
            if needs_schema_file && !is_deferred {
                sync_metadata::ensure_schema_file_unlocked()?;
            }
            for (skill_id, path, updated_meta) in &planned_writes {
                check_test_migration_write_fault(skill_id)?;
                sync_metadata::atomic_write_json(path, updated_meta)?;
            }
            if is_deferred {
                // Record strictly per-skill surgical deltas (keyed by skill_id +
                // path_key) so deferred replay NEVER strips tags from an
                // unapproved skill arriving later and preserves extra incoming
                // tags on approved skills (`CODEX-W10-W1-3`).
                let mut deferred_deltas: Vec<DeferredSkillTagDelta> = Vec::new();
                for skill_id in &affected_list {
                    let path_key = skills_by_id
                        .get(skill_id)
                        .and_then(|skill| sync_metadata::skill_path_key_for_skill(skill))
                        .or_else(|| {
                            meta_index
                                .files_by_skill_id
                                .get(skill_id)
                                .and_then(|entries| entries.first())
                                .map(|entry| entry.meta.path_key.clone())
                                .filter(|pk| !pk.is_empty())
                        });
                    for delta in deltas_by_skill
                        .get(skill_id)
                        .map(Vec::as_slice)
                        .unwrap_or(&[])
                    {
                        match delta {
                            SkillTagDelta::Rename { from, to } => {
                                deferred_deltas.push(DeferredSkillTagDelta::Renamed {
                                    skill_id: skill_id.clone(),
                                    path_key: path_key.clone(),
                                    from: from.clone(),
                                    to: to.clone(),
                                });
                            }
                            SkillTagDelta::Remove { tag } => {
                                deferred_deltas.push(DeferredSkillTagDelta::Deleted {
                                    skill_id: skill_id.clone(),
                                    path_key: path_key.clone(),
                                    tag: tag.clone(),
                                });
                            }
                        }
                    }
                }
                let held_records: Vec<(String, Vec<String>)> = planned_writes
                    .iter()
                    .map(|(skill_id, _, meta)| (skill_id.clone(), meta.tags.clone()))
                    .collect();
                sync_metadata::note_deferred_skill_tag_deltas_unlocked(
                    &deferred_deltas,
                    &held_records,
                )?;
            }
            Ok(())
        })();

        if let Err(pub_err) = publish_res {
            let mut rollback_errs: Vec<String> = Vec::new();

            if let Err(err) = store.in_write_transaction(|conn| {
                for skill_id in &affected_list {
                    conn.execute(
                        "DELETE FROM skill_tags WHERE skill_id = ?1",
                        params![skill_id],
                    )?;
                    if let Some(prior_tags) = original_tags_map.get(skill_id) {
                        for tag in prior_tags {
                            conn.execute(
                                "INSERT OR IGNORE INTO skill_tags (skill_id, tag) VALUES (?1, ?2)",
                                params![skill_id, tag],
                            )?;
                        }
                    }
                }
                Ok(())
            }) {
                rollback_errs.push(format!("sqlite rollback failed: {err:#}"));
            }

            for (path, prior) in &rollback_snapshots {
                if let Err(err) = restore_snapshot_file(path, prior.as_deref()) {
                    rollback_errs.push(format!("restore {} failed: {err:#}", path.display()));
                }
            }
            if let Err(err) = restore_snapshot_file(&deferred_path, prior_deferred.as_deref()) {
                rollback_errs.push(format!("deferred edits restore failed: {err:#}"));
            }

            if !rollback_errs.is_empty() {
                return Err(anyhow::anyhow!(
                    "{pub_err:#}; rollback errors: {}",
                    rollback_errs.join("; ")
                ));
            }
            return Err(pub_err);
        }

        Ok(TagFacetMigrationReport {
            dry_run: false,
            applied_actions,
            renamed_tags,
            deleted_tags,
            skipped_tags,
            affected_skill_ids: affected_list,
            actions,
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::central_repo;
    use std::sync::MutexGuard;
    use tempfile::{tempdir, TempDir};

    struct TestRepo {
        _lock: MutexGuard<'static, ()>,
        _tmp: TempDir,
        store: SkillStore,
    }

    impl Drop for TestRepo {
        fn drop(&mut self) {
            TEST_FAIL_MIGRATION_WRITE_AT_STEP.with(|c| c.set(None));
            TEST_MIGRATION_WRITE_COUNTER.with(|c| c.set(0));
            TEST_METADATA_SCAN_COUNT.with(|c| c.set(0));
            central_repo::set_test_base_dir_override(None);
        }
    }

    fn test_repo() -> TestRepo {
        let lock = central_repo::test_base_dir_lock();
        let tmp = tempdir().unwrap();
        let base = tmp.path().join("repo");
        central_repo::set_test_base_dir_override(Some(base.clone()));
        fs::create_dir_all(central_repo::skills_dir()).unwrap();
        let store = SkillStore::new(&base.join("test.db")).unwrap();
        TestRepo {
            _lock: lock,
            _tmp: tmp,
            store,
        }
    }

    fn insert_git_skill(store: &SkillStore, id: &str, repo_url: &str, tags: &[&str]) {
        let dir = central_repo::skills_dir().join(id);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("SKILL.md"), "---\nname: x\n---\n").unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        store
            .insert_skill(&SkillRecord {
                id: id.to_string(),
                name: id.to_string(),
                description: None,
                source_type: "git".to_string(),
                source_ref: Some(repo_url.to_string()),
                source_ref_resolved: None,
                source_subpath: None,
                source_branch: None,
                source_revision: None,
                remote_revision: None,
                central_path: dir.to_string_lossy().to_string(),
                content_hash: None,
                enabled: true,
                created_at: now,
                updated_at: now,
                status: "ok".to_string(),
                update_status: "unknown".to_string(),
                last_checked_at: None,
                last_check_error: None,
            })
            .unwrap();
        let owned: Vec<String> = tags.iter().map(|t| t.to_string()).collect();
        store.set_tags_for_skill(id, &owned).unwrap();
    }

    #[test]
    fn parse_tag_handles_known_custom_unprefixed_multi_colon_and_invalid_edge_cases() {
        let plain = parse_tag("acumatica").unwrap();
        assert_eq!(plain.facet, TagFacet::Domain);
        assert_eq!(plain.value, "acumatica");
        assert!(!plain.is_prefixed);

        let multi = parse_tag("domain:sub:topic").unwrap();
        assert_eq!(multi.facet, TagFacet::Domain);
        assert_eq!(multi.value, "sub:topic");
        assert!(multi.is_prefixed);

        let wf = parse_tag("workflow:needs-port").unwrap();
        assert_eq!(wf.facet, TagFacet::Workflow);
        assert_eq!(wf.value, "needs-port");

        let origin = parse_tag("origin:hermes-learned").unwrap();
        assert_eq!(origin.facet, TagFacet::Origin);
        assert_eq!(origin.value, "hermes-learned");

        let custom = parse_tag("team_id:core-eng").unwrap();
        assert_eq!(custom.facet, TagFacet::Custom);
        assert_eq!(custom.custom_facet.as_deref(), Some("team_id"));
        assert_eq!(custom.value, "core-eng");

        for invalid in ["", "   ", ":value", "domain:", "workflow:   ", "bad prefix:val"] {
            assert!(parse_tag(invalid).is_none(), "{invalid:?}");
        }
    }

    #[test]
    fn migration_classifies_all_buckets_dry_runs_cleanly_and_deduplicates_on_apply() {
        let repo = test_repo();
        insert_git_skill(
            &repo.store,
            "s1",
            "https://github.com/warpdotdev/common-skills.git",
            &[
                "warp-common-skills",
                "needs-port",
                "hermes-learned",
                "profile-dev",
                "acumatica",
                "domain:acumatica",
                "workflow:hold",
            ],
        );
        insert_git_skill(
            &repo.store,
            "s2",
            "https://github.com/lilmgenius/paperthin.git",
            &["paperthin", "diagrams"],
        );
        sync_metadata::write_all_from_db(&repo.store).unwrap();

        let plan_keep_profiles = plan_tag_facet_migration(&repo.store, false).unwrap();
        let find_action = |plan: &TagFacetMigrationPlan, tag: &str| {
            plan.actions
                .iter()
                .find(|a| a.from_tag == tag)
                .cloned()
                .unwrap()
        };
        assert_eq!(
            find_action(&plan_keep_profiles, "warp-common-skills").action,
            TagFacetMigrationActionKind::DropRedundantSource
        );
        assert_eq!(
            find_action(&plan_keep_profiles, "paperthin").action,
            TagFacetMigrationActionKind::DropRedundantSource
        );
        assert_eq!(
            find_action(&plan_keep_profiles, "needs-port").to_tag.as_deref(),
            Some("workflow:needs-port")
        );
        assert_eq!(
            find_action(&plan_keep_profiles, "hermes-learned").to_tag.as_deref(),
            Some("origin:hermes-learned")
        );
        assert_eq!(
            find_action(&plan_keep_profiles, "profile-dev").to_tag.as_deref(),
            Some("origin:profile-dev")
        );
        assert_eq!(
            find_action(&plan_keep_profiles, "acumatica").to_tag.as_deref(),
            Some("domain:acumatica")
        );
        assert_eq!(
            find_action(&plan_keep_profiles, "workflow:hold").action,
            TagFacetMigrationActionKind::KeepAlreadyFaceted
        );

        let plan_drop_profiles = plan_tag_facet_migration(&repo.store, true).unwrap();
        assert_eq!(
            find_action(&plan_drop_profiles, "profile-dev").action,
            TagFacetMigrationActionKind::DropLegacyProfile
        );

        // Dry run mutates nothing in SQLite or metadata.
        let before_tags = repo.store.get_tags_map().unwrap();
        let dry_report = apply_tag_facet_migration(&repo.store, None, true).unwrap();
        assert!(dry_report.dry_run);
        assert_eq!(repo.store.get_tags_map().unwrap(), before_tags);

        // Apply mutates SQLite and metadata atomically, deduplicating `acumatica` + `domain:acumatica`.
        let report = apply_tag_facet_migration(&repo.store, None, false).unwrap();
        assert!(!report.dry_run);
        assert_eq!(report.deleted_tags, 2);
        assert_eq!(report.renamed_tags, 5);

        let after = repo.store.get_tags_map().unwrap();
        assert_eq!(
            after.get("s1").unwrap(),
            &vec![
                "domain:acumatica".to_string(),
                "origin:hermes-learned".to_string(),
                "origin:profile-dev".to_string(),
                "workflow:hold".to_string(),
                "workflow:needs-port".to_string(),
            ]
        );
        assert_eq!(after.get("s2").unwrap(), &vec!["domain:diagrams".to_string()]);

        // Verify `.skills-manager/skills/s1.json` also reflects migrated tags.
        let meta_raw = fs::read(sync_metadata::metadata_dir().join("skills/s1.json")).unwrap();
        let meta: SkillMetaFile = serde_json::from_slice(&meta_raw).unwrap();
        assert_eq!(meta.tags, *after.get("s1").unwrap());
    }

    #[test]
    fn workflow_precedence_beats_repo_name_and_stale_drop_or_incoming_metadata_is_protected() {
        let repo = test_repo();
        // Repo literally named `needs-port`: explicit workflow tag MUST win over source-drop.
        insert_git_skill(
            &repo.store,
            "s-wf",
            "https://github.com/acme/needs-port.git",
            &["needs-port"],
        );
        insert_git_skill(
            &repo.store,
            "s-pack",
            "https://github.com/lilmgenius/paperthin.git",
            &["paperthin"],
        );
        insert_git_skill(
            &repo.store,
            "s-other",
            "https://github.com/other/unrelated.git",
            &["diagrams"],
        );
        sync_metadata::write_all_from_db(&repo.store).unwrap();

        // Place an unindexed incoming `.skills-manager/skills/incoming-remote.json` carrying `paperthin`.
        let incoming_path = sync_metadata::metadata_dir().join("skills/incoming-remote.json");
        let s_pack_raw = fs::read(sync_metadata::metadata_dir().join("skills/s-pack.json")).unwrap();
        let mut incoming_meta: SkillMetaFile = serde_json::from_slice(&s_pack_raw).unwrap();
        incoming_meta.skill_id = "incoming-remote".to_string();
        incoming_meta.path = "incoming-remote".to_string();
        incoming_meta.tags = vec!["paperthin".to_string()];
        sync_metadata::atomic_write_json(&incoming_path, &incoming_meta).unwrap();

        let plan = plan_tag_facet_migration(&repo.store, false).unwrap();
        let wf_action = plan.actions.iter().find(|a| a.from_tag == "needs-port").unwrap();
        assert_eq!(wf_action.action, TagFacetMigrationActionKind::Rename);
        assert_eq!(wf_action.to_tag.as_deref(), Some("workflow:needs-port"));

        // 1. Stale preview test: attach `paperthin` to unrelated `s-other` AFTER preview.
        repo.store
            .set_tags_for_skill("s-other", &["diagrams".to_string(), "paperthin".to_string()])
            .unwrap();
        let stale_err = apply_tag_facet_migration(&repo.store, Some(plan.actions.clone()), false)
            .unwrap_err();
        assert!(
            format!("{stale_err:#}").contains("Stale tag migration plan"),
            "{stale_err:#}"
        );
        // Nothing was mutated on failure.
        assert!(repo.store.get_tags_map().unwrap()["s-other"].contains(&"paperthin".to_string()));

        // 2. Restore `s-other`: unindexed `incoming-remote.json` still carries
        //    `paperthin` on disk, so dropping `paperthin` MUST fail closed rather
        //    than diverging or silently dropping an unindexed carrier (`CODEX-W10-W1-3`).
        repo.store
            .set_tags_for_skill("s-other", &["diagrams".to_string()])
            .unwrap();
        let disk_carrier_err =
            apply_tag_facet_migration(&repo.store, Some(plan.actions.clone()), false).unwrap_err();
        assert!(
            format!("{disk_carrier_err:#}").contains("incoming-remote"),
            "{disk_carrier_err:#}"
        );
        let incoming_after_refusal: SkillMetaFile =
            serde_json::from_slice(&fs::read(&incoming_path).unwrap()).unwrap();
        assert_eq!(incoming_after_refusal.tags, vec!["paperthin".to_string()]);

        // 3. When `incoming-remote.json` carries a non-dropped tag (`remote-only`),
        //    migrating the indexed skills succeeds and leaves `incoming-remote.json` untouched.
        incoming_meta.tags = vec!["remote-only".to_string()];
        sync_metadata::atomic_write_json(&incoming_path, &incoming_meta).unwrap();
        apply_tag_facet_migration(&repo.store, Some(plan.actions), false).unwrap();
        let incoming_after: SkillMetaFile =
            serde_json::from_slice(&fs::read(&incoming_path).unwrap()).unwrap();
        assert_eq!(incoming_after.tags, vec!["remote-only".to_string()]);
    }

    #[test]
    fn requires_positive_drop_authorization_preserves_incoming_tags_and_rolls_back_duplicate_files() {
        let repo = test_repo();
        insert_git_skill(
            &repo.store,
            "s1",
            "https://github.com/lilmgenius/paperthin.git",
            &["paperthin", "alpha", "profile-dev"],
        );
        insert_git_skill(
            &repo.store,
            "s2",
            "https://github.com/acme/two.git",
            &["beta"],
        );
        insert_git_skill(&repo.store, "s3", "https://github.com/acme/three.git", &["gamma"]);
        insert_git_skill(&repo.store, "s4", "https://github.com/acme/four.git", &["delta"]);
        insert_git_skill(&repo.store, "s5", "https://github.com/acme/five.git", &["epsilon"]);
        sync_metadata::write_all_from_db(&repo.store).unwrap();

        // 1. Empty `expected_skill_ids` and `affected_skill_ids` on destructive drops
        //    MUST fail closed without mutating SQLite or disk (`CODEX-W10-W1-3`).
        for (tag, kind) in [
            ("paperthin", TagFacetMigrationActionKind::DropRedundantSource),
            ("profile-dev", TagFacetMigrationActionKind::DropLegacyProfile),
        ] {
            let empty_auth = vec![TagFacetMigrationAction {
                from_tag: tag.to_string(),
                to_tag: None,
                action: kind,
                reason: "empty auth".to_string(),
                affected_skill_count: 0,
                affected_skill_ids: Vec::new(),
                expected_skill_ids: Vec::new(),
            }];
            let err = apply_tag_facet_migration(&repo.store, Some(empty_auth), false).unwrap_err();
            assert!(
                format!("{err:#}").contains("no authorized carrier skills"),
                "{tag}: {err:#}"
            );
        }
        assert!(repo.store.get_tags_map().unwrap()["s1"].contains(&"paperthin".to_string()));
        assert!(repo.store.get_tags_map().unwrap()["s1"].contains(&"profile-dev".to_string()));

        // 2. Add an extra unindexed incoming tag to `s1.json` AND create a duplicate
        //    non-canonical metadata file `s1-1.json` for `s1` (`CODEX-W10-W1-3`, `CODEX-W10-W1-4`).
        let s1_path = sync_metadata::metadata_dir().join("skills/s1.json");
        let s1_dup_path = sync_metadata::metadata_dir().join("skills/s1-1.json");
        let mut s1_meta: SkillMetaFile =
            serde_json::from_slice(&fs::read(&s1_path).unwrap()).unwrap();
        s1_meta.tags.push("incoming:extra".to_string());
        s1_meta.tags.sort();
        sync_metadata::atomic_write_json(&s1_path, &s1_meta).unwrap();
        sync_metadata::atomic_write_json(&s1_dup_path, &s1_meta).unwrap();

        let before_s1_bytes = fs::read(&s1_path).unwrap();
        let before_s1_dup_bytes = fs::read(&s1_dup_path).unwrap();
        let before_db = repo.store.get_tags_map().unwrap();

        let plan = plan_tag_facet_migration(&repo.store, true).unwrap();

        // 3. Inject mid-batch failure at step 3 (after both `s1.json` and `s1-1.json`
        //    have been written, failing on `s2.json`): BOTH `s1.json` and `s1-1.json`
        //    must roll back byte-for-byte alongside SQLite (`CODEX-W10-W1-4`).
        TEST_MIGRATION_WRITE_COUNTER.with(|c| c.set(0));
        TEST_FAIL_MIGRATION_WRITE_AT_STEP.with(|c| c.set(Some(3)));
        let err =
            apply_tag_facet_migration(&repo.store, Some(plan.actions.clone()), false).unwrap_err();
        assert!(format!("{err:#}").contains("simulated tag migration"), "{err:#}");
        TEST_FAIL_MIGRATION_WRITE_AT_STEP.with(|c| c.set(None));

        assert_eq!(repo.store.get_tags_map().unwrap(), before_db);
        assert_eq!(fs::read(&s1_path).unwrap(), before_s1_bytes);
        assert_eq!(fs::read(&s1_dup_path).unwrap(), before_s1_dup_bytes);

        // 4. Clean run across all 5 skills performs exactly ONE metadata directory scan (`AGY-W10-W1-7`),
        //    migrates both `s1.json` and `s1-1.json`, AND preserves `"incoming:extra"` on disk (`CODEX-W10-W1-3`).
        TEST_METADATA_SCAN_COUNT.with(|c| c.set(0));
        let report = apply_tag_facet_migration(&repo.store, Some(plan.actions), false).unwrap();
        assert_eq!(
            TEST_METADATA_SCAN_COUNT.with(std::cell::Cell::get),
            1,
            "migrating 5 skills must scan .skills-manager/skills/ exactly once"
        );
        assert_eq!(report.affected_skill_ids.len(), 5);

        let expected_s1_disk = vec!["domain:alpha".to_string(), "incoming:extra".to_string()];
        let s1_after: SkillMetaFile =
            serde_json::from_slice(&fs::read(&s1_path).unwrap()).unwrap();
        let s1_dup_after: SkillMetaFile =
            serde_json::from_slice(&fs::read(&s1_dup_path).unwrap()).unwrap();
        assert_eq!(s1_after.tags, expected_s1_disk);
        assert_eq!(s1_dup_after.tags, expected_s1_disk);
        assert_eq!(
            repo.store.get_tags_map().unwrap()["s1"],
            vec!["domain:alpha".to_string()]
        );
    }

    #[test]
    fn rejects_invalid_custom_target_counts_noops_as_skipped_and_rolls_back_mid_batch_failure() {
        let repo = test_repo();
        insert_git_skill(
            &repo.store,
            "s1",
            "https://github.com/acme/one.git",
            &["alpha"],
        );
        insert_git_skill(
            &repo.store,
            "s2",
            "https://github.com/acme/two.git",
            &["beta"],
        );
        sync_metadata::write_all_from_db(&repo.store).unwrap();

        // 1. Malformed custom `to_tag` fails before mutating anything.
        let bad_action = vec![TagFacetMigrationAction {
            from_tag: "alpha".to_string(),
            to_tag: Some("domain:".to_string()),
            action: TagFacetMigrationActionKind::Rename,
            reason: "bad".to_string(),
            affected_skill_count: 1,
            affected_skill_ids: vec!["s1".to_string()],
            expected_skill_ids: vec!["s1".to_string()],
        }];
        assert!(apply_tag_facet_migration(&repo.store, Some(bad_action), false).is_err());

        // 2. Non-existent tag counts as skipped (0 applied, 0 renamed).
        let noop_action = vec![TagFacetMigrationAction {
            from_tag: "ghost-tag".to_string(),
            to_tag: Some("domain:ghost-tag".to_string()),
            action: TagFacetMigrationActionKind::Rename,
            reason: "noop".to_string(),
            affected_skill_count: 1,
            affected_skill_ids: vec!["s1".to_string()],
            expected_skill_ids: vec!["s1".to_string()],
        }];
        let noop_report = apply_tag_facet_migration(&repo.store, Some(noop_action), false).unwrap();
        assert_eq!(noop_report.applied_actions, 0);
        assert_eq!(noop_report.renamed_tags, 0);
        assert_eq!(noop_report.skipped_tags, 1);

        // 3. Mid-batch metadata write failure on skill #2 rolls back BOTH SQLite and skill #1's disk file.
        let before_s1_bytes = fs::read(sync_metadata::metadata_dir().join("skills/s1.json")).unwrap();
        let before_s2_bytes = fs::read(sync_metadata::metadata_dir().join("skills/s2.json")).unwrap();
        let before_db = repo.store.get_tags_map().unwrap();

        let plan = plan_tag_facet_migration(&repo.store, false).unwrap();
        TEST_MIGRATION_WRITE_COUNTER.with(|c| c.set(0));
        TEST_FAIL_MIGRATION_WRITE_AT_STEP.with(|c| c.set(Some(2)));

        let err = apply_tag_facet_migration(&repo.store, Some(plan.actions.clone()), false)
            .unwrap_err();
        assert!(format!("{err:#}").contains("simulated tag migration"), "{err:#}");

        TEST_FAIL_MIGRATION_WRITE_AT_STEP.with(|c| c.set(None));
        assert_eq!(repo.store.get_tags_map().unwrap(), before_db);
        assert_eq!(
            fs::read(sync_metadata::metadata_dir().join("skills/s1.json")).unwrap(),
            before_s1_bytes
        );
        assert_eq!(
            fs::read(sync_metadata::metadata_dir().join("skills/s2.json")).unwrap(),
            before_s2_bytes
        );

        // 4. Retrying once writable succeeds cleanly for both skills.
        let retry = apply_tag_facet_migration(&repo.store, Some(plan.actions), false).unwrap();
        assert_eq!(retry.renamed_tags, 2);
        let after = repo.store.get_tags_map().unwrap();
        assert_eq!(after["s1"], vec!["domain:alpha".to_string()]);
        assert_eq!(after["s2"], vec!["domain:beta".to_string()]);
    }

    #[test]
    fn deferred_migration_scopes_deltas_per_skill_across_replay_and_id_remapping() {
        let repo = test_repo();
        // Approved skill A carries redundant source tag `paperthin` and domain tag `alpha`.
        insert_git_skill(
            &repo.store,
            "skill-a",
            "https://github.com/lilmgenius/paperthin.git",
            &["paperthin", "alpha"],
        );
        // Enter deferred mode (simulating pre-first-connect / pending sync).
        crate::core::reindex_guard::record_reindex_deferred("awaiting first connect");

        let plan = plan_tag_facet_migration(&repo.store, false).unwrap();
        let report = apply_tag_facet_migration(&repo.store, Some(plan.actions), false).unwrap();
        assert_eq!(report.deleted_tags, 1);
        assert_eq!(report.renamed_tags, 1);
        assert_eq!(
            repo.store.get_tags_map().unwrap()["skill-a"],
            vec!["domain:alpha".to_string()]
        );

        // Now simulate incoming remote snapshot arriving from another device:
        // 1) Unapproved skill B arrives on disk carrying `paperthin` + `alpha`.
        // 2) Approved skill A arrives with a remapped remote ID (`skill-a-remote`)
        //    at the same folder (`path = "skill-a"`) carrying `paperthin`, `alpha`,
        //    AND a brand-new incoming tag `"incoming:extra"`.
        let skills_root = central_repo::skills_dir();
        let skill_b_dir = skills_root.join("skill-b");
        fs::create_dir_all(&skill_b_dir).unwrap();
        fs::write(skill_b_dir.join("SKILL.md"), "---\nname: skill-b\n---\n").unwrap();

        let skills_meta_dir = sync_metadata::metadata_dir().join("skills");
        fs::create_dir_all(&skills_meta_dir).unwrap();
        sync_metadata::with_repo_lock("seed incoming snapshot", || {
            sync_metadata::ensure_schema_file_unlocked()
        })
        .unwrap();

        let local_a = repo.store.get_skill_by_id("skill-a").unwrap().unwrap();
        let mut incoming_a = sync_metadata::build_new_skill_meta(
            &local_a,
            &[
                "paperthin".to_string(),
                "alpha".to_string(),
                "incoming:extra".to_string(),
            ],
        )
        .unwrap();
        incoming_a.skill_id = "skill-a-remote".to_string();
        sync_metadata::atomic_write_json(&skills_meta_dir.join("skill-a-remote.json"), &incoming_a)
            .unwrap();

        let mut incoming_b = incoming_a.clone();
        incoming_b.skill_id = "skill-b".to_string();
        incoming_b.name = Some("skill-b".to_string());
        incoming_b.path = "skill-b".to_string();
        incoming_b.path_key = sync_metadata::path_key("skill-b");
        incoming_b.tags = vec!["alpha".to_string(), "paperthin".to_string()];
        sync_metadata::atomic_write_json(&skills_meta_dir.join("skill-b.json"), &incoming_b)
            .unwrap();

        // Replay deferred edits through full reindex (`CODEX-W10-W1-3`).
        sync_metadata::reindex_from_metadata(&repo.store).unwrap();

        let tags_after = repo.store.get_tags_map().unwrap();
        // Approved skill A (even after first-connect ID remap to `skill-a-remote`)
        // dropped `paperthin`, renamed `alpha` -> `domain:alpha`, AND kept `"incoming:extra"`.
        assert_eq!(
            tags_after.get("skill-a-remote").unwrap(),
            &vec!["domain:alpha".to_string(), "incoming:extra".to_string()]
        );
        // Unapproved arriving skill B MUST retain both `paperthin` and `alpha`!
        assert_eq!(
            tags_after.get("skill-b").unwrap(),
            &vec!["alpha".to_string(), "paperthin".to_string()]
        );
    }

    #[test]
    fn deferred_migration_folds_prior_queued_deletions_before_advancing_checkpoint() {
        let repo = test_repo();
        // 1. Seed approved skill A with `obsolete`, `alpha`, and redundant `paperthin`,
        //    then enter deferred mode and delete `obsolete` through the real global
        //    tag-change path so SQLite drops `obsolete` and `DeferredEdits` holds
        //    `TagEdit::Deleted { tag: "obsolete" }` at seq 1 (`CODEX-W10-W1-3`).
        insert_git_skill(
            &repo.store,
            "skill-a",
            "https://github.com/lilmgenius/paperthin.git",
            &["obsolete", "alpha", "paperthin"],
        );
        crate::core::reindex_guard::record_reindex_deferred("awaiting reindex");

        repo.store
            .set_tags_for_skill(
                "skill-a",
                &["alpha".to_string(), "paperthin".to_string()],
            )
            .unwrap();
        sync_metadata::with_repo_lock("queue prior delete_tag", || {
            sync_metadata::write_tag_change_unlocked(
                &repo.store,
                sync_metadata::TagChange::Deleted("obsolete"),
                &["skill-a".to_string()],
            )
        })
        .unwrap();

        // 2. Before reindex runs, a stale portable record for A arrives on disk still
        //    carrying `obsolete`, `alpha`, `paperthin`, and an extra `"incoming:extra"`,
        //    alongside an unapproved incoming skill B carrying `alpha` and `keep-b`.
        let skills_root = central_repo::skills_dir();
        let skill_b_dir = skills_root.join("skill-b");
        fs::create_dir_all(&skill_b_dir).unwrap();
        fs::write(skill_b_dir.join("SKILL.md"), "---\nname: skill-b\n---\n").unwrap();

        let skills_meta_dir = sync_metadata::metadata_dir().join("skills");
        fs::create_dir_all(&skills_meta_dir).unwrap();
        sync_metadata::with_repo_lock("seed schema for stale incoming records", || {
            sync_metadata::ensure_schema_file_unlocked()
        })
        .unwrap();

        let local_a = repo.store.get_skill_by_id("skill-a").unwrap().unwrap();
        let stale_a = sync_metadata::build_new_skill_meta(
            &local_a,
            &[
                "obsolete".to_string(),
                "alpha".to_string(),
                "paperthin".to_string(),
                "incoming:extra".to_string(),
            ],
        )
        .unwrap();
        sync_metadata::atomic_write_json(&skills_meta_dir.join("skill-a.json"), &stale_a).unwrap();

        let mut incoming_b = stale_a.clone();
        incoming_b.skill_id = "skill-b".to_string();
        incoming_b.name = Some("skill-b".to_string());
        incoming_b.path = "skill-b".to_string();
        incoming_b.path_key = sync_metadata::path_key("skill-b");
        incoming_b.tags = vec!["alpha".to_string(), "keep-b".to_string()];
        sync_metadata::atomic_write_json(&skills_meta_dir.join("skill-b.json"), &incoming_b)
            .unwrap();

        // 3. Run scoped tag facet migration on A (renaming `alpha` -> `domain:alpha`
        //    and dropping redundant `paperthin` on A only). Also verify rollback
        //    restores both `skill-a.json` and `DeferredEdits` cleanly on write fault.
        let plan = plan_tag_facet_migration(&repo.store, false).unwrap();
        let before_a_bytes = fs::read(skills_meta_dir.join("skill-a.json")).unwrap();
        let before_deferred_bytes = fs::read(sync_metadata::deferred_edits_path()).unwrap();
        TEST_MIGRATION_WRITE_COUNTER.with(|c| c.set(0));
        TEST_FAIL_MIGRATION_WRITE_AT_STEP.with(|c| c.set(Some(1)));
        assert!(
            apply_tag_facet_migration(&repo.store, Some(plan.actions.clone()), false).is_err()
        );
        TEST_FAIL_MIGRATION_WRITE_AT_STEP.with(|c| c.set(None));
        assert_eq!(fs::read(skills_meta_dir.join("skill-a.json")).unwrap(), before_a_bytes);
        assert_eq!(
            fs::read(sync_metadata::deferred_edits_path()).unwrap(),
            before_deferred_bytes
        );

        let report = apply_tag_facet_migration(&repo.store, Some(plan.actions), false).unwrap();
        assert_eq!(report.renamed_tags, 1);
        assert_eq!(report.deleted_tags, 1);

        // The updated on-disk file for A must ALREADY have folded the prior
        // `obsolete` deletion before advancing its checkpoint!
        let written_a: SkillMetaFile =
            serde_json::from_slice(&fs::read(skills_meta_dir.join("skill-a.json")).unwrap())
                .unwrap();
        assert_eq!(
            written_a.tags,
            vec!["domain:alpha".to_string(), "incoming:extra".to_string()]
        );

        // 4. Full reindex: A loses `obsolete` and `paperthin`, gains `domain:alpha`,
        //    retains `"incoming:extra"`, and unapproved B keeps `alpha` + `keep-b`!
        sync_metadata::reindex_from_metadata(&repo.store).unwrap();
        let tags_after = repo.store.get_tags_map().unwrap();
        assert_eq!(
            tags_after.get("skill-a").unwrap(),
            &vec!["domain:alpha".to_string(), "incoming:extra".to_string()]
        );
        assert_eq!(
            tags_after.get("skill-b").unwrap(),
            &vec!["alpha".to_string(), "keep-b".to_string()]
        );
    }

    #[test]
    fn fresh_record_allocation_preserves_foreign_canonical_file_and_journals_schema_json() {
        // Sub-case 1: `schema.json` initially absent, foreign record occupies `skill-b.json`.
        {
            let repo = test_repo();
            insert_git_skill(
                &repo.store,
                "skill-a",
                "https://github.com/acme/a.git",
                &["domain:keep"],
            );
            insert_git_skill(
                &repo.store,
                "skill-b",
                "https://github.com/acme/b.git",
                &["beta"],
            );
            insert_git_skill(
                &repo.store,
                "skill-c",
                "https://github.com/acme/c.git",
                &["gamma"],
            );

            let meta_dir = sync_metadata::metadata_dir();
            let skills_meta_dir = meta_dir.join("skills");
            let schema_path = meta_dir.join("schema.json");
            fs::create_dir_all(&skills_meta_dir).unwrap();

            // Place skill A's valid portable record at `skills/skill-b.json` (foreign-owned
            // canonical filename for `skill-b`, which has no portable record of its own!).
            let rec_a = repo.store.get_skill_by_id("skill-a").unwrap().unwrap();
            let meta_a = sync_metadata::build_new_skill_meta(&rec_a, &["domain:keep".to_string()])
                .unwrap();
            let foreign_canonical = skills_meta_dir.join("skill-b.json");
            sync_metadata::atomic_write_json(&foreign_canonical, &meta_a).unwrap();
            let foreign_bytes = fs::read(&foreign_canonical).unwrap();
            assert!(!schema_path.exists());

            let plan = plan_tag_facet_migration(&repo.store, false).unwrap();

            // 1a. Interrupted migration failing on skill-c (step 2, after writing skill-b-1.json
            //     and schema.json): `skill-b.json` (A) MUST remain intact byte-for-byte,
            //     `skill-b-1.json` MUST be unlinked, and `schema.json` MUST return to absent!
            TEST_MIGRATION_WRITE_COUNTER.with(|c| c.set(0));
            TEST_FAIL_MIGRATION_WRITE_AT_STEP.with(|c| c.set(Some(2)));
            assert!(
                apply_tag_facet_migration(&repo.store, Some(plan.actions.clone()), false).is_err()
            );
            TEST_FAIL_MIGRATION_WRITE_AT_STEP.with(|c| c.set(None));

            assert_eq!(fs::read(&foreign_canonical).unwrap(), foreign_bytes);
            assert!(!skills_meta_dir.join("skill-b-1.json").exists());
            assert!(!skills_meta_dir.join("skill-c.json").exists());
            assert!(
                !schema_path.exists(),
                "rollback must remove newly created schema.json when it was previously absent"
            );

            // 1b. Successful migration: `skill-b.json` (A) is preserved byte-for-byte,
            //     `skill-b` is allocated to `skill-b-1.json`, and `schema.json` is written!
            let report = apply_tag_facet_migration(&repo.store, Some(plan.actions), false).unwrap();
            assert_eq!(report.renamed_tags, 2);
            assert_eq!(fs::read(&foreign_canonical).unwrap(), foreign_bytes);
            let b_meta: SkillMetaFile =
                serde_json::from_slice(&fs::read(skills_meta_dir.join("skill-b-1.json")).unwrap())
                    .unwrap();
            assert_eq!(b_meta.skill_id, "skill-b");
            assert_eq!(b_meta.tags, vec!["domain:beta".to_string()]);
            assert!(schema_path.exists());
        }

        // Sub-case 2: `schema.json` initially populated with prior custom bytes -> rollback
        // restores exact prior `schema.json` bytes AND preserves foreign `skill-b.json`!
        {
            let repo = test_repo();
            insert_git_skill(
                &repo.store,
                "skill-a",
                "https://github.com/acme/a.git",
                &["domain:keep"],
            );
            insert_git_skill(
                &repo.store,
                "skill-b",
                "https://github.com/acme/b.git",
                &["beta"],
            );
            insert_git_skill(
                &repo.store,
                "skill-c",
                "https://github.com/acme/c.git",
                &["gamma"],
            );

            let meta_dir = sync_metadata::metadata_dir();
            let skills_meta_dir = meta_dir.join("skills");
            let schema_path = meta_dir.join("schema.json");
            fs::create_dir_all(&skills_meta_dir).unwrap();

            let prior_schema_bytes = b"{\"schema_version\":1,\"app_min_version\":\"1.9.0\",\"created_by\":\"prior-device\"}\n".to_vec();
            fs::write(&schema_path, &prior_schema_bytes).unwrap();

            let rec_a = repo.store.get_skill_by_id("skill-a").unwrap().unwrap();
            let meta_a = sync_metadata::build_new_skill_meta(&rec_a, &["domain:keep".to_string()])
                .unwrap();
            let foreign_canonical = skills_meta_dir.join("skill-b.json");
            sync_metadata::atomic_write_json(&foreign_canonical, &meta_a).unwrap();
            let foreign_bytes = fs::read(&foreign_canonical).unwrap();

            let plan = plan_tag_facet_migration(&repo.store, false).unwrap();
            TEST_MIGRATION_WRITE_COUNTER.with(|c| c.set(0));
            TEST_FAIL_MIGRATION_WRITE_AT_STEP.with(|c| c.set(Some(2)));
            assert!(apply_tag_facet_migration(&repo.store, Some(plan.actions), false).is_err());
            TEST_FAIL_MIGRATION_WRITE_AT_STEP.with(|c| c.set(None));

            assert_eq!(fs::read(&foreign_canonical).unwrap(), foreign_bytes);
            assert!(!skills_meta_dir.join("skill-b-1.json").exists());
            assert_eq!(
                fs::read(&schema_path).unwrap(),
                prior_schema_bytes,
                "rollback must restore pre-existing schema.json byte-for-byte"
            );
        }
    }
}
