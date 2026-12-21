//! Structured `facet:value` tag parser and dry-runnable migration engine (`B-10` / `F20`).
//!
//! Tags remain stored verbatim in `skill_tags` and `.skills-manager/skills/<id>.json`
//! (`SkillMetaFile.tags`) with zero schema bump. Known persisted prefixes are
//! `domain:`, `workflow:`, and `origin:`; unprefixed tags default to `domain`
//! (`is_prefixed: false`), preserving 100% compatibility with upstream builds.

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use super::packs;
use super::skill_store::{SkillRecord, SkillStore};
use super::sync_metadata::{self, TagChange};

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
    let skills = store.get_all_skills()?;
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

        let (action_kind, to_tag, reason) = match parse_tag(&tag) {
            Some(parsed) if parsed.is_prefixed => (
                TagFacetMigrationActionKind::KeepAlreadyFaceted,
                Some(tag.clone()),
                format!("Already uses `{}` facet prefix", parsed.facet.as_str()),
            ),
            _ => {
                let lower = tag.to_ascii_lowercase();
                if is_redundant_source_tag(&lower, &skill_ids, &pack_slugs_by_skill) {
                    (
                        TagFacetMigrationActionKind::DropRedundantSource,
                        None,
                        "Duplicates the skill's derived source pack identity".to_string(),
                    )
                } else if KNOWN_WORKFLOW_TAGS.contains(&lower.as_str()) {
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

/// Apply (or dry-run) a tag facet migration plan.
///
/// When `dry_run == true`, performs zero SQLite or `.skills-manager/` writes.
/// When `dry_run == false`, acquires `RepoLock` once and executes all renames
/// and deletions atomically, deduplicating skills that already carry both the
/// old flat tag and the target faceted tag.
pub fn apply_tag_facet_migration(
    store: &SkillStore,
    actions: Option<Vec<TagFacetMigrationAction>>,
    dry_run: bool,
) -> Result<TagFacetMigrationReport> {
    let actions = match actions {
        Some(custom) => custom,
        None => plan_tag_facet_migration(store, false)?.actions,
    };

    let mut renamed_tags = 0usize;
    let mut deleted_tags = 0usize;
    let mut skipped_tags = 0usize;
    let mut applied_actions = 0usize;
    let mut affected_skills: BTreeSet<String> = BTreeSet::new();

    if dry_run {
        for item in &actions {
            match item.action {
                TagFacetMigrationActionKind::KeepAlreadyFaceted => {
                    skipped_tags += 1;
                }
                TagFacetMigrationActionKind::Rename => {
                    let target = item.to_tag.as_deref().map(str::trim).unwrap_or("");
                    if target.is_empty() || target == item.from_tag {
                        skipped_tags += 1;
                    } else {
                        renamed_tags += 1;
                        applied_actions += 1;
                        affected_skills.extend(item.affected_skill_ids.iter().cloned());
                    }
                }
                TagFacetMigrationActionKind::DropRedundantSource
                | TagFacetMigrationActionKind::DropLegacyProfile => {
                    deleted_tags += 1;
                    applied_actions += 1;
                    affected_skills.extend(item.affected_skill_ids.iter().cloned());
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
                    let Some(to) = item.to_tag.as_deref().map(str::trim).filter(|s| !s.is_empty())
                    else {
                        skipped_tags += 1;
                        continue;
                    };
                    if to == from {
                        skipped_tags += 1;
                        continue;
                    }
                    let affected = store.rename_tag(from, to)?;
                    sync_metadata::write_tag_change_unlocked(
                        store,
                        TagChange::Renamed { from, to },
                        &affected,
                    )?;
                    affected_skills.extend(affected);
                    renamed_tags += 1;
                    applied_actions += 1;
                }
                TagFacetMigrationActionKind::DropRedundantSource
                | TagFacetMigrationActionKind::DropLegacyProfile => {
                    let affected = store.delete_tag(from)?;
                    sync_metadata::write_tag_change_unlocked(
                        store,
                        TagChange::Deleted(from),
                        &affected,
                    )?;
                    affected_skills.extend(affected);
                    deleted_tags += 1;
                    applied_actions += 1;
                }
            }
        }
        Ok(())
    })?;

    Ok(TagFacetMigrationReport {
        dry_run: false,
        applied_actions,
        renamed_tags,
        deleted_tags,
        skipped_tags,
        affected_skill_ids: affected_skills.into_iter().collect(),
        actions,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::central_repo;
    use std::fs;
    use std::sync::MutexGuard;
    use tempfile::{tempdir, TempDir};

    struct TestRepo {
        _lock: MutexGuard<'static, ()>,
        _tmp: TempDir,
        store: SkillStore,
    }

    impl Drop for TestRepo {
        fn drop(&mut self) {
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
        let meta: sync_metadata::SkillMetaFile = serde_json::from_slice(&meta_raw).unwrap();
        assert_eq!(meta.tags, *after.get("s1").unwrap());
    }
}
