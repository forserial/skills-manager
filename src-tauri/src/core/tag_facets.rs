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
use super::sync_metadata::{self, SkillEdit, SkillMetaFile};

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
                bail!(
                    "Tag migration rename action for {:?} is missing a non-empty target tag",
                    item.from_tag
                );
            };
            if parse_tag(to).is_none() {
                bail!(
                    "Invalid target tag {:?} for tag migration action {:?}",
                    to,
                    item.from_tag
                );
            }
        }
    }
    Ok(())
}

/// Apply (or dry-run) a tag facet migration plan.
///
/// When `dry_run == true`, validates all target tags and returns the projected
/// report with zero SQLite or `.skills-manager/` writes.
/// When `dry_run == false`, acquires `RepoLock`, revalidates destructive drops
/// against `expected_skill_ids`, updates SQLite in one transaction, writes only
/// the affected `.skills-manager/skills/<id>.json` records, and rolls back both
/// SQLite and disk metadata atomically if any write fails (`CODEX-W10-W1-3`,
/// `CODEX-W10-W1-4`, `AGY-W10-W1-7`).
pub fn apply_tag_facet_migration(
    store: &SkillStore,
    actions: Option<Vec<TagFacetMigrationAction>>,
    dry_run: bool,
) -> Result<TagFacetMigrationReport> {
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
        curation_notes::preflight_metadata_root()?;
        let skills_meta_dir = sync_metadata::metadata_dir().join("skills");
        curation_notes::preflight_real_dir(&skills_meta_dir)?;

        let live_skills = store.get_all_skills_strict()?;
        let pack_slugs_by_skill: HashMap<String, Vec<String>> = live_skills
            .iter()
            .map(|skill| {
                let identity = packs::derive_skill_pack(skill);
                (skill.id.clone(), packs::pack_slug_candidates(&identity))
            })
            .collect();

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
                    let expected = authorized_skill_set(item);
                    let current_carriers: Vec<String> = working_tags
                        .iter()
                        .filter(|(_, tags)| tags.iter().any(|t| t == from))
                        .map(|(id, _)| id.clone())
                        .collect();

                    if current_carriers.is_empty() {
                        skipped_tags += 1;
                        continue;
                    }

                    // Revalidate under RepoLock: fail closed if an unexpected skill
                    // gained `from` since the plan was previewed (`CODEX-W10-W1-3`).
                    if !expected.is_empty() {
                        if let Some(unexpected) = current_carriers
                            .iter()
                            .find(|id| !expected.contains(id.as_str()))
                        {
                            bail!(
                                "Stale tag migration plan: destructive drop of {:?} encountered \
                                 unauthorized carrier skill {:?} not in approved plan; re-preview first",
                                from,
                                unexpected
                            );
                        }
                    }

                    // Revalidate pack-slug redundancy under RepoLock before dropping.
                    if item.action == TagFacetMigrationActionKind::DropRedundantSource {
                        let lower = from.to_ascii_lowercase();
                        if !is_redundant_source_tag(&lower, &current_carriers, &pack_slugs_by_skill)
                        {
                            bail!(
                                "Refusing to drop tag {:?}: it no longer matches the source pack \
                                 of every carrying skill",
                                from
                            );
                        }
                    }

                    for skill_id in &current_carriers {
                        if let Some(tags) = working_tags.get_mut(skill_id) {
                            tags.retain(|t| t != from);
                            affected_skill_ids.insert(skill_id.clone());
                        }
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

        // Snapshot prior SQLite rows, DeferredEdits, and affected skill metadata
        // files BEFORE mutating anything (`CODEX-W10-W1-4`).
        let deferred_path = sync_metadata::deferred_edits_path();
        let prior_deferred = snapshot_regular_file(&deferred_path)?;
        let mut prior_skill_meta: Vec<(PathBuf, Option<Vec<u8>>)> = Vec::new();
        for skill_id in &affected_list {
            let meta_path = skills_meta_dir.join(format!("{skill_id}.json"));
            let prior_bytes = snapshot_regular_file(&meta_path)?;
            if let Some(bytes) = &prior_bytes {
                // Validate existing JSON before mutating SQLite so corrupt
                // metadata fails cleanly with zero state change.
                serde_json::from_slice::<SkillMetaFile>(bytes).with_context(|| {
                    format!(
                        "Refusing tag migration: unreadable skill metadata {}",
                        meta_path.display()
                    )
                })?;
            }
            prior_skill_meta.push((meta_path, prior_bytes));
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

        // 2. Targeted O(affected) metadata writes (leaving unindexed incoming
        //    `.skills-manager/skills/<other>.json` records completely untouched!).
        let publish_res = (|| -> Result<()> {
            for skill_id in &affected_list {
                check_test_migration_write_fault(skill_id)?;
                sync_metadata::write_skill_edit_unlocked(store, skill_id, SkillEdit::Tags)?;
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

            for (path, prior) in &prior_skill_meta {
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

        // 2. Restore `s-other` and apply the plan: `s-pack` drops `paperthin`, while
        //    unindexed `incoming-remote.json` keeps its `paperthin` tag untouched!
        repo.store
            .set_tags_for_skill("s-other", &["diagrams".to_string()])
            .unwrap();
        apply_tag_facet_migration(&repo.store, Some(plan.actions), false).unwrap();
        let incoming_after: SkillMetaFile =
            serde_json::from_slice(&fs::read(&incoming_path).unwrap()).unwrap();
        assert_eq!(incoming_after.tags, vec!["paperthin".to_string()]);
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
}
