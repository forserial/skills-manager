//! The owner's edits made while a reindex is put off (sm-2eo.7 R10).
//!
//! While the reindex is put off, a record on disk may hold another device's
//! change the database has not read, so a metadata write leaves it as it is
//! (see `Deferral`), and the next reindex would read that record over an
//! edit the owner made meanwhile. Each such edit is kept here, beside the
//! database. The writers lay it over the record at once where there is one,
//! the reindex lays it over what it reads, and it goes once a reindex has
//! read the metadata. A record that arrives later, a sync's or one a skill
//! taken in from the old library waited for, gets the edit too.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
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
    /// A skill's source, by skill id.
    pub skill_sources: BTreeMap<String, SourceMeta>,
    /// A skill's tags, by skill id.
    pub skill_tags: BTreeMap<String, Vec<String>>,
    /// The skills deleted.
    pub deleted_skills: BTreeSet<String>,
    /// A preset made, or its name, description or icon changed, by id.
    pub preset_upserts: BTreeMap<String, ScenarioMetaFile>,
    /// The presets deleted.
    pub deleted_presets: BTreeSet<String>,
    /// Each preset's place, by id, once the presets are put in another order.
    pub preset_order: BTreeMap<String, i32>,
    /// A preset's members, in their order, once skills are added to it,
    /// taken out of it or put in another order, by preset id.
    pub preset_members: BTreeMap<String, Vec<ScenarioSkillMetaFile>>,
    /// The agent toggles changed of a preset's member: by preset id, then
    /// skill id, then agent.
    pub membership_toggles: BTreeMap<String, BTreeMap<String, BTreeMap<String, bool>>>,
}

impl DeferredEdits {
    /// The edits kept, none when there are none. Edits that cannot be read
    /// are an error, never taken for none.
    pub(super) fn read() -> Result<Self> {
        Ok(super::read_record(&path())?.unwrap_or_default())
    }

    /// Keep the edit `note` adds to those kept, and return them all.
    pub(super) fn keep(note: impl FnOnce(&mut Self)) -> Result<Self> {
        let mut edits = Self::read()?;
        note(&mut edits);
        super::atomic_write_json(&path(), &edits)?;
        Ok(edits)
    }

    /// Note skill `skill_id` deleted: an edit of it kept before is moot.
    pub(super) fn note_skill_deleted(&mut self, skill_id: &str) {
        self.skill_sources.remove(skill_id);
        self.skill_tags.remove(skill_id);
        self.deleted_skills.insert(skill_id.to_string());
    }

    /// Note preset `preset_id` deleted: an edit of it kept before is moot.
    pub(super) fn note_preset_deleted(&mut self, preset_id: &str) {
        self.preset_upserts.remove(preset_id);
        self.preset_order.remove(preset_id);
        self.preset_members.remove(preset_id);
        self.membership_toggles.remove(preset_id);
        self.deleted_presets.insert(preset_id.to_string());
    }

    /// Lay the edits of the skill `record` is of over it.
    pub(super) fn lay_on_skill(&self, record: &mut SkillMetaFile) {
        if let Some(source) = self.skill_sources.get(&record.skill_id) {
            record.source = source.clone();
        }
        if let Some(tags) = self.skill_tags.get(&record.skill_id) {
            record.tags = tags.clone();
        }
    }

    pub(super) fn has_preset_edits(&self) -> bool {
        !(self.preset_upserts.is_empty()
            && self.deleted_presets.is_empty()
            && self.preset_order.is_empty()
            && self.preset_members.is_empty()
            && self.membership_toggles.is_empty())
    }

    /// Lay the edits of the presets over the records of `presets` and of
    /// their `members`. A preset changed keeps its place unless the presets
    /// were put in another order; a member kept keeps its agent toggles but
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
        for (id, wanted) in &self.preset_members {
            let is_wanted = |member: &ScenarioSkillMetaFile| {
                wanted.iter().any(|it| it.skill_id == member.skill_id)
            };
            members.retain(|member| &member.scenario_id != id || is_wanted(member));
            for want in wanted {
                let kept = members
                    .iter_mut()
                    .find(|member| &member.scenario_id == id && member.skill_id == want.skill_id);
                match kept {
                    Some(member) => member.sort_order = want.sort_order,
                    None => members.push(want.clone()),
                }
            }
        }
        for (id, skills) in &self.membership_toggles {
            for (skill_id, tools) in skills {
                let kept = members
                    .iter_mut()
                    .find(|member| &member.scenario_id == id && &member.skill_id == skill_id);
                if let Some(member) = kept {
                    member.tools.extend(tools.clone());
                }
            }
        }
    }
}
