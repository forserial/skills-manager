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

use anyhow::Result;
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

/// The edits kept, by what each changes. An edit of a field replaces the
/// one kept before it.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct DeferredEdits {
    /// A skill's source the owner chose, by skill id.
    pub skill_sources: BTreeMap<String, SourceMeta>,
    /// A skill's source an update moved on, by skill id.
    pub fetched_updates: BTreeMap<String, FetchedUpdate>,
    /// What the owner did to the tags, in the order they did it, each
    /// numbered (sm-2eo.7 R12).
    pub tag_edits: Vec<KeptTagEdit>,
    /// The number of the last tag edit kept; the first is 1.
    pub last_tag_seq: u64,
    /// The skill records whose tags hold the tag edits up to a number, as
    /// they were written: by the file's path below the metadata folder,
    /// lowercase. None of those is laid over such a record again while it
    /// holds the tags written (sm-2eo.7 R12, R13).
    pub tag_watermarks: BTreeMap<String, TagWatermark>,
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
    /// Each preset's members, by skill id, as an earlier version kept them
    /// whole: no other member's record is the preset's, as no other was
    /// when it kept them (sm-2eo.7 R13).
    pub legacy_whole_members: BTreeMap<String, BTreeSet<String>>,
    /// Each skill's tags, whole, as an earlier version kept them, read only
    /// (sm-2eo.7 R10).
    #[serde(skip_serializing)]
    skill_tags: BTreeMap<String, Vec<String>>,
    /// Each preset's members, whole, as an earlier version kept them, read
    /// only (sm-2eo.7 R10).
    #[serde(skip_serializing)]
    preset_members: BTreeMap<String, Vec<ScenarioSkillMetaFile>>,
}

/// A tag edit, with its number: those after the one a record holds are
/// laid over it ([`DeferredEdits::tag_watermarks`]). An earlier version's
/// has none, and is numbered as it is read.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct KeptTagEdit {
    #[serde(default)]
    pub seq: u64,
    #[serde(flatten)]
    pub edit: TagEdit,
}

/// The tag edits a skill record holds: those up to `seq`, while its tags
/// are `applied_tags`, as written with them. Any other change of the record,
/// another device's of its source included, leaves them held (sm-2eo.7 R13).
/// One kept without the tags written holds none.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct TagWatermark {
    pub seq: u64,
    #[serde(default)]
    pub applied_tags: Option<Vec<String>>,
}

/// Updates that moved a skill's source on, each from where the one before
/// left it, to `to`. They hold only for a record that still names one of
/// the sources they moved on from, or `to` already: one that names another
/// holds another device's change of it, which no update saw (sm-2eo.7 R11).
/// Each is kept, so a record still naming the first, or one an earlier
/// update was laid over, moves on to `to` alike (R12).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(from = "KeptFetchedUpdate")]
pub(super) struct FetchedUpdate {
    pub accepted_from: Vec<SourceMeta>,
    pub to: SourceMeta,
}

/// A [`FetchedUpdate`] as kept, by this version or as an earlier one kept
/// it: one source it moved on from.
#[derive(Deserialize)]
struct KeptFetchedUpdate {
    #[serde(default)]
    accepted_from: Vec<SourceMeta>,
    from: Option<SourceMeta>,
    to: SourceMeta,
}

impl From<KeptFetchedUpdate> for FetchedUpdate {
    fn from(kept: KeptFetchedUpdate) -> Self {
        let accepted_from = kept.from.into_iter().chain(kept.accepted_from);
        Self { accepted_from: each_once(accepted_from), to: kept.to }
    }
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
}

impl TagEdit {
    /// Whether this edit sets skill `skill_id`'s tags whole.
    fn sets_tags_of(&self, skill_id: &str) -> bool {
        matches!(self, TagEdit::Set { skill_id: id, .. } if id == skill_id)
    }

    /// The tags `tags`, of skill `skill_id`, with this edit made to them.
    fn apply(&self, skill_id: &str, tags: &mut Vec<String>) {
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
        }
    }
}

impl DeferredEdits {
    /// The edits kept, none when there are none, an earlier version's taken
    /// in. Edits that cannot be read are an error, never taken for none.
    pub(super) fn read() -> Result<Self> {
        let mut edits: Self = super::read_record(&path())?.unwrap_or_default();
        edits.take_in_earlier_versions_edits();
        Ok(edits)
    }

    /// Keep what an earlier version kept as this version keeps it: each
    /// skill's whole tags as setting them, ahead of the tag edits kept
    /// since, all numbered in that order, and each preset's whole members
    /// as added, unless an edit of the member kept since says otherwise
    /// (sm-2eo.7 R12), and as all its members: one it took out is no longer
    /// in the list, and goes too (R13).
    fn take_in_earlier_versions_edits(&mut self) {
        let whole_tags = std::mem::take(&mut self.skill_tags);
        let unnumbered = self.tag_edits.iter().any(|kept| kept.seq == 0);
        if !whole_tags.is_empty() || unnumbered {
            let whole = whole_tags.into_iter();
            let set = whole.map(|(skill_id, tags)| TagEdit::Set { skill_id, tags });
            let since = std::mem::take(&mut self.tag_edits).into_iter().map(|kept| kept.edit);
            self.tag_watermarks.clear();
            self.last_tag_seq = 0;
            for edit in set.chain(since) {
                self.push_tag_edit(edit);
            }
        }
        for (preset, members) in std::mem::take(&mut self.preset_members) {
            if self.deleted_presets.contains(&preset) {
                continue;
            }
            let whole = members.iter().map(|member| member.skill_id.clone()).collect();
            self.legacy_whole_members.insert(preset.clone(), whole);
            for member in members {
                let skill = member.skill_id.clone();
                let removed = self.members_removed.get(&preset);
                let added = self.members_added.get(&preset);
                let edited_since = removed.is_some_and(|removed| removed.contains(&skill))
                    || added.is_some_and(|added| added.contains_key(&skill));
                if !edited_since {
                    self.members_added.entry(preset.clone()).or_default().insert(skill, member);
                }
            }
        }
    }

    /// Whether any edit is kept: the file is there.
    pub(super) fn are_kept() -> bool {
        path().exists()
    }

    /// Keep the edit `note` adds to those kept, and return them all.
    pub(super) fn keep(note: impl FnOnce(&mut Self)) -> Result<Self> {
        let mut edits = Self::read()?;
        note(&mut edits);
        super::atomic_write_json(&path(), &edits)?;
        Ok(edits)
    }

    /// Settle the edits a reindex has read: those of the skills, but the
    /// source chosen of each skill of `awaiting_records`, kept for its
    /// record, which it did not read (sm-2eo.7 R13), and those of the
    /// presets when it read `presets_read`, their records and their
    /// members': but the agent toggles of a member of a preset read whose
    /// record it did not read, which may still be on its way (R13). The
    /// file goes with the last of them. An error leaves them all kept, for
    /// the next reindex to read again.
    pub(super) fn settle(
        mut self,
        awaiting_records: &HashSet<String>,
        presets_read: Option<(&[ScenarioMetaFile], &[ScenarioSkillMetaFile])>,
    ) -> Result<()> {
        self.skill_sources.retain(|id, _| awaiting_records.contains(id));
        self.fetched_updates.clear();
        self.tag_edits.clear();
        self.tag_watermarks.clear();
        self.deleted_skills.clear();
        if let Some((presets, members)) = presets_read {
            let unread = self.toggles_of_members_unread(presets, members);
            self.clear_preset_edits();
            self.membership_toggles = unread;
        }
        if self.has_skill_edits() || self.has_preset_edits() {
            return super::atomic_write_json(&path(), &self);
        }
        super::remove_if_there(&path())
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
    /// setting of them moot; the same rename or deletion just made, of each
    /// skill it changed, is kept once.
    pub(super) fn note_tag_edit(&mut self, edit: TagEdit) {
        if let TagEdit::Set { skill_id, .. } = &edit {
            self.tag_edits.retain(|kept| !kept.edit.sets_tags_of(skill_id));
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

    /// Note that the skill record at `key` holds every tag edit kept, while
    /// its tags are `applied_tags`.
    pub(super) fn note_tags_held(&mut self, key: String, applied_tags: Vec<String>) {
        let applied_tags = Some(super::sorted_tags(&applied_tags));
        let watermark = TagWatermark { seq: self.last_tag_seq, applied_tags };
        self.tag_watermarks.insert(key, watermark);
    }

    /// The number of the last tag edit the skill record at `key`, whose
    /// tags are `tags`, holds: its watermark's, while those are the tags
    /// written with it, else none.
    pub(super) fn tags_held_by(&self, key: &str, tags: &[String]) -> u64 {
        let tags = super::sorted_tags(tags);
        match self.tag_watermarks.get(key) {
            Some(watermark) if watermark.applied_tags.as_ref() == Some(&tags) => watermark.seq,
            _ => 0,
        }
    }

    /// Note skill `skill_id` deleted: an edit of it kept before is moot.
    pub(super) fn note_skill_deleted(&mut self, skill_id: &str) {
        self.skill_sources.remove(skill_id);
        self.fetched_updates.remove(skill_id);
        self.tag_edits.retain(|kept| !kept.edit.sets_tags_of(skill_id));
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
        self.legacy_whole_members.remove(preset_id);
        self.deleted_presets.insert(preset_id.to_string());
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
        for kept in self.tag_edits.iter().filter(|kept| kept.seq > tags_held) {
            kept.edit.apply(id, &mut tags);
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
            && self.legacy_whole_members.is_empty())
    }

    fn clear_preset_edits(&mut self) {
        self.preset_upserts.clear();
        self.deleted_presets.clear();
        self.preset_order.clear();
        self.members_added.clear();
        self.members_removed.clear();
        self.member_order.clear();
        self.membership_toggles.clear();
        self.legacy_whole_members.clear();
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
    /// out stays as it is, but where an earlier version kept the preset's
    /// members whole, and a member kept keeps its agent toggles but those
    /// changed.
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
            let whole = self.legacy_whole_members.get(&member.scenario_id);
            let removed = self.members_removed.get(&member.scenario_id);
            whole.is_none_or(|whole| whole.contains(&member.skill_id))
                && !removed.is_some_and(|removed| removed.contains(&member.skill_id))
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
