//! The owner's edits made while a reindex is put off (sm-2eo.7 R10).
//!
//! While the reindex is put off, a record on disk may hold another device's
//! change the database has not read, so a metadata write leaves it as it is
//! (see `Deferral`), and the next reindex would read that record over an
//! edit the owner made meanwhile. Each such edit is kept here, beside the
//! database. The writers lay it over the record at once where there is one,
//! the reindex lays it over what it reads, and a record that arrives later,
//! a sync's or one a skill taken in from the old library waited for, gets
//! the edit too.
//!
//! Each edit is kept as what the owner did, never as the whole list it left
//! in the database: a tag renamed or deleted, a member added or taken out.
//! So what another device added that the database has not read survives it
//! (sm-2eo.7 R11). The edits of the skills go once a reindex has read the
//! skill records, those of the presets once one has read the preset records,
//! and the file with the last of them, before the reindex markers go.
//!
//! Only this version's file is read: one another version kept, or one that
//! cannot be read, is an error, and stays as it is (sm-2eo.7 R14).

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::PathBuf;

use super::{ScenarioMetaFile, ScenarioSkillMetaFile, SkillMetaFile, SourceMeta};
use crate::core::central_repo;

/// Beside the reindex markers, never inside the library: the edits are this
/// device's database's, so they are neither backed up nor synced.
const FILE: &str = ".skills-manager.deferred-edits.json";

pub(crate) fn path() -> PathBuf {
    central_repo::base_dir().join(FILE)
}

/// The version of the file this version keeps, and the only one it reads.
const SCHEMA_VERSION: u32 = 1;

/// The edits kept, by what each changes. An edit of a field replaces the
/// one kept before it.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct DeferredEdits {
    /// [`SCHEMA_VERSION`].
    schema_version: u32,
    /// A skill's source the owner chose, by skill id.
    pub skill_sources: BTreeMap<String, SourceMeta>,
    /// A skill's source an update moved on, by skill id.
    pub fetched_updates: BTreeMap<String, FetchedUpdate>,
    /// What the owner did to the tags, in the order they did it, each
    /// numbered (sm-2eo.7 R12).
    pub tag_edits: Vec<KeptTagEdit>,
    /// The number of the last tag edit kept; the first is 1.
    pub last_tag_seq: u64,
    /// What each skill's record holds of the tag edits, by skill id, in
    /// whatever file it is kept: each time one was written, the number of
    /// the last edit kept then, with the tags written. None of those is laid
    /// over a record of the skill again while it holds those tags (sm-2eo.7
    /// R12, R13); a write that failed leaves the one before it held (R14).
    pub tag_watermarks: BTreeMap<String, Vec<TagCheckpoint>>,
    /// The skills deleted.
    pub deleted_skills: BTreeSet<String>,
    /// A preset made, or its name, description or icon changed, by id.
    pub preset_upserts: BTreeMap<String, ScenarioMetaFile>,
    /// The presets deleted.
    pub deleted_presets: BTreeSet<String>,
    /// Each preset's place, by id, once the presets are put in another order.
    pub preset_order: BTreeMap<String, i32>,
    /// The members added to a preset, by preset id, then skill id.
    pub members_added: BTreeMap<String, BTreeMap<String, ScenarioSkillMetaFile>>,
    /// The members taken out of a preset, by preset id.
    pub members_removed: BTreeMap<String, BTreeSet<String>>,
    /// Each member's place, by preset id, then skill id, once a preset's
    /// members are put in another order.
    pub member_order: BTreeMap<String, BTreeMap<String, i32>>,
    /// The agent toggles changed of a preset's member: by preset id, then
    /// skill id, then agent.
    pub membership_toggles: BTreeMap<String, BTreeMap<String, BTreeMap<String, bool>>>,
    /// Ordered `preset_includes` edit operations made while a reindex is deferred:
    /// `preset_id -> ordered edit ops` (distinguishing whole-list `Set` from
    /// incremental `Add`/`Remove` so incoming siblings survive replay).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub preset_include_ops: BTreeMap<String, Vec<PresetIncludeEditOp>>,
}

/// One ordered edit to a preset's outgoing `preset_includes` edges kept while
/// reindex is deferred (`CODEX-W9-W1-17`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub(crate) enum PresetIncludeEditOp {
    Set { included_ids: Vec<String> },
    Add { included_preset_id: String },
    Remove { included_preset_id: String },
}

/// Replay ordered deferred `preset_includes` operations on top of an incoming
/// child list (preserving order and deduplicating).
pub(crate) fn apply_preset_include_ops(
    base: &[String],
    ops: &[PresetIncludeEditOp],
) -> Vec<String> {
    let mut current: Vec<String> = Vec::new();
    for id in base {
        if !current.contains(id) {
            current.push(id.clone());
        }
    }
    for op in ops {
        match op {
            PresetIncludeEditOp::Set { included_ids } => {
                current.clear();
                for id in included_ids {
                    if !current.contains(id) {
                        current.push(id.clone());
                    }
                }
            }
            PresetIncludeEditOp::Add { included_preset_id } => {
                if !current.contains(included_preset_id) {
                    current.push(included_preset_id.clone());
                }
            }
            PresetIncludeEditOp::Remove { included_preset_id } => {
                current.retain(|id| id != included_preset_id);
            }
        }
    }
    current
}

/// A tag edit, with its number: those after the one a record holds are
/// laid over it ([`DeferredEdits::tag_watermarks`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct KeptTagEdit {
    pub seq: u64,
    #[serde(flatten)]
    pub edit: TagEdit,
}

/// The tag edits a skill record holds: those up to `seq`, while its tags
/// are `applied_tags`, as written with them. Any other change of the record,
/// another device's of its source included, leaves them held (sm-2eo.7 R13).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TagCheckpoint {
    pub seq: u64,
    pub applied_tags: Vec<String>,
}

/// Updates that moved a skill's source on, each from where the one before
/// left it, to `to`. They hold only for a record that still names one of
/// the sources they moved on from, or `to` already: one that names another
/// holds another device's change of it, which no update saw (sm-2eo.7 R11).
/// Each is kept, so a record still naming the first, or one an earlier
/// update was laid over, moves on to `to` alike (R12).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FetchedUpdate {
    pub accepted_from: Vec<SourceMeta>,
    pub to: SourceMeta,
}

/// `sources`, in order, each once.
fn each_once(sources: impl IntoIterator<Item = SourceMeta>) -> Vec<SourceMeta> {
    let mut once = Vec::new();
    for source in sources {
        if !once.contains(&source) {
            once.push(source);
        }
    }
    once
}

/// What the owner did to tags.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub(super) enum TagEdit {
    /// One skill's tags set, whole.
    Set { skill_id: String, tags: Vec<String> },
    /// A tag renamed on every skill.
    Renamed { from: String, to: String },
    /// A tag deleted from every skill.
    Deleted { tag: String },
    /// One approved skill's tag renamed surgically without touching unapproved
    /// skills or overwriting extra arriving tags (`CODEX-W10-W1-3`).
    SkillRenamed {
        skill_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path_key: Option<String>,
        from: String,
        to: String,
    },
    /// One approved skill's tag deleted surgically without touching unapproved
    /// skills or overwriting extra arriving tags (`CODEX-W10-W1-3`).
    SkillDeleted {
        skill_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path_key: Option<String>,
        tag: String,
    },
}

impl TagEdit {
    /// Whether this edit targets `skill_id` specifically (either whole-set or
    /// per-skill surgical rename/delete).
    fn targets_skill_id(&self, skill_id: &str) -> bool {
        matches!(
            self,
            TagEdit::Set { skill_id: id, .. }
                | TagEdit::SkillRenamed { skill_id: id, .. }
                | TagEdit::SkillDeleted { skill_id: id, .. }
                if id == skill_id
        )
    }

    /// Whether a per-skill edit matches a record by `skill_id` or normalized
    /// `path_key` (supporting first-connect clone ID remapping on the same path).
    fn matches_skill_record(
        target_id: &str,
        target_path_key: Option<&str>,
        record_skill_id: &str,
        record_path_key: Option<&str>,
    ) -> bool {
        target_id == record_skill_id
            || target_path_key
                .zip(record_path_key)
                .is_some_and(|(a, b)| !a.is_empty() && a == b)
    }

    /// The tags `tags`, of skill `skill_id` (optionally with normalized
    /// `record_path_key`), with this edit made to them.
    pub(super) fn apply(
        &self,
        skill_id: &str,
        record_path_key: Option<&str>,
        tags: &mut Vec<String>,
    ) {
        match self {
            TagEdit::Set { skill_id: id, tags: set } if id == skill_id => *tags = set.clone(),
            TagEdit::Set { .. } => {}
            TagEdit::Renamed { from, to } => {
                if tags.contains(from) {
                    tags.retain(|tag| tag != from);
                    tags.push(to.clone());
                }
            }
            TagEdit::Deleted { tag } => tags.retain(|kept| kept != tag),
            TagEdit::SkillRenamed {
                skill_id: id,
                path_key,
                from,
                to,
            } => {
                if Self::matches_skill_record(id, path_key.as_deref(), skill_id, record_path_key)
                    && tags.contains(from)
                {
                    tags.retain(|tag| tag != from);
                    tags.push(to.clone());
                }
            }
            TagEdit::SkillDeleted {
                skill_id: id,
                path_key,
                tag,
            } => {
                if Self::matches_skill_record(id, path_key.as_deref(), skill_id, record_path_key) {
                    tags.retain(|kept| kept != tag);
                }
            }
        }
    }
}

impl DeferredEdits {
    /// The edits kept, none when there are none. Edits that cannot be read,
    /// or that another version kept, an earlier one's included, are an
    /// error, never taken for none nor for what they may mean: the file
    /// stays as it is (sm-2eo.7 R14).
    pub(super) fn read() -> Result<Self> {
        let path = path();
        let unreadable = || {
            format!(
                "the edits kept while the reindex was put off, {}, cannot be read as this \
                 version keeps them; they are left as they are",
                path.display()
            )
        };
        let Some(edits) = super::read_record::<Self>(&path).with_context(unreadable)? else {
            return Ok(Self::default());
        };
        anyhow::ensure!(
            edits.schema_version == SCHEMA_VERSION,
            "{}: it was kept by another version of Skills Manager",
            unreadable()
        );
        Ok(edits)
    }

    /// Whether any edit is kept: the file is there.
    pub(super) fn are_kept() -> bool {
        path().exists()
    }

    /// Keep the edit `note` adds to those kept, and return them all.
    pub(super) fn keep(note: impl FnOnce(&mut Self)) -> Result<Self> {
        let mut edits = Self::read()?;
        note(&mut edits);
        edits.save()?;
        Ok(edits)
    }

    /// Replace the file with these edits, as this version keeps them.
    fn save(&mut self) -> Result<()> {
        self.schema_version = SCHEMA_VERSION;
        super::atomic_write_json(&path(), self)
    }

    /// Settle the edits a reindex has read: those of the skills, but while
    /// it kept the row of a skill of `unread` without reading its record,
    /// the source chosen of it, an update of it and its tags set, kept for
    /// its record, and every tag edit of every skill, which that record may
    /// be without (sm-2eo.7 R13, R14). A set of a skill's tags whose record
    /// it read goes, though another's waits: another device's later change
    /// of them is never taken back by it, and the edits left keep their
    /// numbers, and so their order (R16). And those of the presets when it
    /// read `presets_read`, their records and their members': but the agent
    /// toggles of a member of a preset read whose record it did not read,
    /// which may still be on its way (R13). The file goes with the last of
    /// them. An error leaves them all kept, for the next reindex to read
    /// again.
    pub(super) fn settle(
        mut self,
        unread: &HashSet<String>,
        presets_read: Option<(&[ScenarioMetaFile], &[ScenarioSkillMetaFile])>,
    ) -> Result<()> {
        self.skill_sources.retain(|id, _| unread.contains(id));
        self.fetched_updates.retain(|id, _| unread.contains(id));
        self.tag_edits.retain(|kept| match &kept.edit {
            TagEdit::Set { skill_id, .. }
            | TagEdit::SkillRenamed { skill_id, .. }
            | TagEdit::SkillDeleted { skill_id, .. } => unread.contains(skill_id),
            TagEdit::Renamed { .. } | TagEdit::Deleted { .. } => !unread.is_empty(),
        });
        if unread.is_empty() {
            self.tag_watermarks.clear();
        }
        self.deleted_skills.clear();
        if let Some((presets, members)) = presets_read {
            let unread = self.toggles_of_members_unread(presets, members);
            self.clear_preset_edits();
            self.membership_toggles = unread;
        }
        if self.has_skill_edits() || self.has_preset_edits() {
            return self.save();
        }
        super::remove_if_there(&path())
    }

    /// Whether an edit of skill `skill_id` alone is kept: its source, an
    /// update of it, or its tags set/migrated.
    pub(super) fn edits_skill(&self, skill_id: &str) -> bool {
        self.skill_sources.contains_key(skill_id)
            || self.fetched_updates.contains_key(skill_id)
            || self
                .tag_edits
                .iter()
                .any(|kept| kept.edit.targets_skill_id(skill_id))
    }

    /// Whether skill `skill_id` still has a per-skill deferred edit whose
    /// record was NOT read during this reindex (accounting for `path_key`-matched
    /// per-skill tag deltas already laid over a first-connect ID-remapped record,
    /// `CODEX-W10-W1-3`).
    pub(super) fn has_unread_skill_edit(
        &self,
        skill_id: &str,
        read_ids: &HashSet<String>,
        read_path_keys: &HashSet<String>,
    ) -> bool {
        if read_ids.contains(skill_id) {
            return false;
        }
        if self.skill_sources.contains_key(skill_id) || self.fetched_updates.contains_key(skill_id) {
            return true;
        }
        self.tag_edits.iter().any(|kept| match &kept.edit {
            TagEdit::Set { skill_id: id, .. } => id == skill_id,
            TagEdit::SkillRenamed {
                skill_id: id,
                path_key,
                ..
            }
            | TagEdit::SkillDeleted {
                skill_id: id,
                path_key,
                ..
            } => {
                id == skill_id
                    && !path_key
                        .as_deref()
                        .is_some_and(|pk| !pk.is_empty() && read_path_keys.contains(pk))
            }
            TagEdit::Renamed { .. } | TagEdit::Deleted { .. } => false,
        })
    }

    /// Whether agent toggles of skill `skill_id`'s membership of preset
    /// `preset_id` are kept, of a member the owner did not add: its record,
    /// with another device's toggles, may be on its way (sm-2eo.7 R14, R15).
    pub(super) fn awaits_member_record(&self, preset_id: &str, skill_id: &str) -> bool {
        let toggled = self.membership_toggles.get(preset_id);
        let added = self.members_added.get(preset_id);
        toggled.is_some_and(|toggled| toggled.contains_key(skill_id))
            && !added.is_some_and(|added| added.contains_key(skill_id))
    }

    /// Note the owner's choice of skill `skill_id`'s source: an update kept
    /// before is moot.
    pub(super) fn note_source(&mut self, skill_id: &str, source: SourceMeta) {
        self.fetched_updates.remove(skill_id);
        self.skill_sources.insert(skill_id.to_string(), source);
    }

    /// Note an update that moved skill `skill_id`'s source on. Over a source
    /// the owner chose, it moves that on; over an update kept before, it
    /// holds where that one did, and where that one left it.
    pub(super) fn note_fetched_update(&mut self, skill_id: &str, update: FetchedUpdate) {
        if let Some(chosen) = self.skill_sources.get_mut(skill_id) {
            *chosen = update.to;
            return;
        }
        let earlier = self.fetched_updates.remove(skill_id).map(|earlier| {
            let mut moved_from = earlier.accepted_from;
            moved_from.push(earlier.to);
            moved_from
        });
        let accepted_from = each_once(earlier.into_iter().flatten().chain(update.accepted_from));
        let update = FetchedUpdate { accepted_from, to: update.to };
        self.fetched_updates.insert(skill_id.to_string(), update);
    }

    /// Note `edit` of the tags. Setting a skill's tags makes each earlier
    /// per-skill tag edit of it moot; the same edit just made is kept once.
    pub(super) fn note_tag_edit(&mut self, edit: TagEdit) {
        if let TagEdit::Set { skill_id, .. } = &edit {
            self.tag_edits
                .retain(|kept| !kept.edit.targets_skill_id(skill_id));
        }
        if self.tag_edits.last().map(|kept| &kept.edit) != Some(&edit) {
            self.push_tag_edit(edit);
        }
    }

    /// Keep `edit` after those kept, with the next number.
    fn push_tag_edit(&mut self, edit: TagEdit) {
        self.last_tag_seq += 1;
        self.tag_edits.push(KeptTagEdit { seq: self.last_tag_seq, edit });
    }

    /// Note that a record of skill `skill_id` is written holding every tag
    /// edit kept, with its tags `applied_tags`; those noted before stay, for
    /// a record whose write fails (sm-2eo.7 R14).
    pub(super) fn note_tags_held(&mut self, skill_id: String, applied_tags: Vec<String>) {
        let applied_tags = super::sorted_tags(&applied_tags);
        let checkpoint = TagCheckpoint { seq: self.last_tag_seq, applied_tags };
        let held = self.tag_watermarks.entry(skill_id).or_default();
        if !held.contains(&checkpoint) {
            held.push(checkpoint);
        }
    }

    /// The number of the last tag edit a record of skill `skill_id`, whose
    /// tags are `tags`, holds: the latest noted with those tags, else none.
    pub(super) fn tags_held_by(&self, skill_id: &str, tags: &[String]) -> u64 {
        let tags = super::sorted_tags(tags);
        let held = self.tag_watermarks.get(skill_id).into_iter().flatten();
        held.filter(|checkpoint| checkpoint.applied_tags == tags)
            .map(|checkpoint| checkpoint.seq)
            .max()
            .unwrap_or(0)
    }

    /// Note skill `skill_id` deleted: an edit of it kept before is moot.
    pub(super) fn note_skill_deleted(&mut self, skill_id: &str) {
        self.skill_sources.remove(skill_id);
        self.fetched_updates.remove(skill_id);
        self.tag_edits
            .retain(|kept| !kept.edit.targets_skill_id(skill_id));
        self.deleted_skills.insert(skill_id.to_string());
    }

    /// Note preset `preset_id` deleted: an edit of it kept before is moot.
    pub(super) fn note_preset_deleted(&mut self, preset_id: &str) {
        self.preset_upserts.remove(preset_id);
        self.preset_order.remove(preset_id);
        self.members_added.remove(preset_id);
        self.members_removed.remove(preset_id);
        self.member_order.remove(preset_id);
        self.membership_toggles.remove(preset_id);
        self.preset_include_ops.remove(preset_id);
        for ops in self.preset_include_ops.values_mut() {
            for op in ops.iter_mut() {
                if let PresetIncludeEditOp::Set { included_ids } = op {
                    included_ids.retain(|child| child != preset_id);
                }
            }
            ops.retain(|op| match op {
                PresetIncludeEditOp::Add { included_preset_id }
                | PresetIncludeEditOp::Remove { included_preset_id } => {
                    included_preset_id != preset_id
                }
                PresetIncludeEditOp::Set { .. } => true,
            });
        }
        self.preset_include_ops.retain(|_, ops| !ops.is_empty());
        self.deleted_presets.insert(preset_id.to_string());
    }

    /// Note one ordered `preset_includes` edit operation for `preset_id` while
    /// reindex is deferred. An explicit `Set` supersedes earlier ops on the same
    /// parent; `Add` and `Remove` append in chronological order.
    pub(super) fn note_preset_include_op(
        &mut self,
        preset_id: &str,
        op: PresetIncludeEditOp,
    ) {
        self.deleted_presets.remove(preset_id);
        let ops = self
            .preset_include_ops
            .entry(preset_id.to_string())
            .or_default();
        if matches!(op, PresetIncludeEditOp::Set { .. }) {
            ops.clear();
        }
        ops.push(op);
    }

    /// Note `member` added to its preset, as the database holds it.
    pub(super) fn note_member_added(&mut self, member: ScenarioSkillMetaFile) {
        let preset = member.scenario_id.clone();
        if let Some(removed) = self.members_removed.get_mut(&preset) {
            removed.remove(&member.skill_id);
        }
        let added = self.members_added.entry(preset).or_default();
        added.insert(member.skill_id.clone(), member);
    }

    /// Note skill `skill_id` taken out of preset `preset_id`: an edit of it
    /// there kept before is moot.
    pub(super) fn note_member_removed(&mut self, preset_id: &str, skill_id: &str) {
        if let Some(added) = self.members_added.get_mut(preset_id) {
            added.remove(skill_id);
        }
        if let Some(order) = self.member_order.get_mut(preset_id) {
            order.remove(skill_id);
        }
        if let Some(toggles) = self.membership_toggles.get_mut(preset_id) {
            toggles.remove(skill_id);
        }
        let removed = self.members_removed.entry(preset_id.to_string()).or_default();
        removed.insert(skill_id.to_string());
    }

    /// Lay the edits of the skill `record` is of over it: of the tag edits,
    /// those after the `tags_held` one.
    pub(super) fn lay_on_skill(&self, record: &mut SkillMetaFile, tags_held: u64) {
        let id = record.skill_id.as_str();
        if let Some(source) = self.skill_sources.get(id) {
            record.source = source.clone();
        }
        if let Some(update) = self.fetched_updates.get(id) {
            if update.accepted_from.contains(&record.source) {
                record.source = update.to.clone();
            }
        }
        if self.tag_edits.is_empty() {
            return;
        }
        let mut tags = record.tags.clone();
        let record_path_key = (!record.path_key.is_empty()).then_some(record.path_key.as_str());
        for kept in self.tag_edits.iter().filter(|kept| kept.seq > tags_held) {
            kept.edit.apply(id, record_path_key, &mut tags);
        }
        record.tags = super::sorted_tags(&tags);
    }

    /// Whether an edit of a skill is kept: a reindex has yet to read it with
    /// the skill records.
    pub(super) fn has_skill_edits(&self) -> bool {
        !(self.skill_sources.is_empty()
            && self.fetched_updates.is_empty()
            && self.tag_edits.is_empty()
            && self.deleted_skills.is_empty())
    }

    pub(super) fn has_preset_edits(&self) -> bool {
        !(self.preset_upserts.is_empty()
            && self.deleted_presets.is_empty()
            && self.preset_order.is_empty()
            && self.members_added.is_empty()
            && self.members_removed.is_empty()
            && self.member_order.is_empty()
            && self.membership_toggles.is_empty()
            && self.preset_include_ops.is_empty())
    }

    fn clear_preset_edits(&mut self) {
        self.preset_upserts.clear();
        self.deleted_presets.clear();
        self.preset_order.clear();
        self.members_added.clear();
        self.members_removed.clear();
        self.member_order.clear();
        self.membership_toggles.clear();
        self.preset_include_ops.clear();
    }

    /// The agent toggles kept of a member of one of `presets` that is not
    /// among `members`, nor taken out of it by the owner.
    fn toggles_of_members_unread(
        &self,
        presets: &[ScenarioMetaFile],
        members: &[ScenarioSkillMetaFile],
    ) -> BTreeMap<String, BTreeMap<String, BTreeMap<String, bool>>> {
        let mut toggles = self.membership_toggles.clone();
        toggles.retain(|preset, by_skill| {
            if !presets.iter().any(|read| &read.scenario_id == preset) {
                return false;
            }
            let removed = self.members_removed.get(preset);
            by_skill.retain(|skill, _| {
                let read = members.iter().any(|member| {
                    &member.scenario_id == preset && &member.skill_id == skill
                });
                !read && !removed.is_some_and(|removed| removed.contains(skill))
            });
            !by_skill.is_empty()
        });
        toggles
    }

    /// Lay the edits of the presets over the records of `presets` and of
    /// their `members`. A preset changed keeps its place unless the presets
    /// were put in another order. A member the owner neither added nor took
    /// out stays as it is, and a member kept keeps its agent toggles but
    /// those changed.
    pub(super) fn lay_on_presets(
        &self,
        presets: &mut Vec<ScenarioMetaFile>,
        members: &mut Vec<ScenarioSkillMetaFile>,
    ) {
        presets.retain(|preset| !self.deleted_presets.contains(&preset.scenario_id));
        members.retain(|member| !self.deleted_presets.contains(&member.scenario_id));
        for (id, edited) in &self.preset_upserts {
            match presets.iter_mut().find(|preset| &preset.scenario_id == id) {
                Some(preset) => {
                    preset.name = edited.name.clone();
                    preset.description = edited.description.clone();
                    preset.icon = edited.icon.clone();
                }
                None => presets.push(edited.clone()),
            }
        }
        for preset in presets.iter_mut() {
            if let Some(place) = self.preset_order.get(&preset.scenario_id) {
                preset.sort_order = *place;
            }
        }

        members.retain(|member| {
            let removed = self.members_removed.get(&member.scenario_id);
            !removed.is_some_and(|removed| removed.contains(&member.skill_id))
        });
        for added in self.members_added.values().flat_map(BTreeMap::values) {
            let is_there = members.iter().any(|member| {
                member.scenario_id == added.scenario_id && member.skill_id == added.skill_id
            });
            if !is_there {
                members.push(added.clone());
            }
        }
        for member in members.iter_mut() {
            let order = self.member_order.get(&member.scenario_id);
            if let Some(place) = order.and_then(|order| order.get(&member.skill_id)) {
                member.sort_order = *place;
            }
            let toggles = self.membership_toggles.get(&member.scenario_id);
            if let Some(tools) = toggles.and_then(|by_skill| by_skill.get(&member.skill_id)) {
                member.tools.extend(tools.clone());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{apply_preset_include_ops, DeferredEdits, PresetIncludeEditOp};

    #[test]
    fn preset_includes_edits_buffer_in_order_and_preserve_incoming_siblings() {
        let mut deferred = DeferredEdits::default();
        assert!(!deferred.has_preset_edits());
        deferred.note_preset_include_op(
            "p-a",
            PresetIncludeEditOp::Add {
                included_preset_id: "p-c".to_string(),
            },
        );
        assert!(deferred.has_preset_edits());

        // Incoming file has [p-b, p-d]; replaying incremental Add(p-c) yields [p-b, p-d, p-c].
        let replayed = apply_preset_include_ops(
            &["p-b".to_string(), "p-d".to_string()],
            deferred.preset_include_ops.get("p-a").unwrap(),
        );
        assert_eq!(replayed, ["p-b", "p-d", "p-c"]);

        // Removing p-b after adding p-c yields [p-d, p-c].
        deferred.note_preset_include_op(
            "p-a",
            PresetIncludeEditOp::Remove {
                included_preset_id: "p-b".to_string(),
            },
        );
        let replayed2 = apply_preset_include_ops(
            &["p-b".to_string(), "p-d".to_string()],
            deferred.preset_include_ops.get("p-a").unwrap(),
        );
        assert_eq!(replayed2, ["p-d", "p-c"]);

        // Deleting p-c scrubs its Add op cleanly; deleting p-a clears the entry.
        deferred.note_preset_deleted("p-c");
        let replayed3 = apply_preset_include_ops(
            &["p-b".to_string(), "p-d".to_string()],
            deferred.preset_include_ops.get("p-a").unwrap(),
        );
        assert_eq!(replayed3, ["p-d"]);

        deferred.note_preset_deleted("p-a");
        assert!(!deferred.preset_include_ops.contains_key("p-a"));
    }
}
