use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::hash::Hash;
use std::io::Write;
use std::path::{Path, PathBuf};
use unicode_normalization::UnicodeNormalization;
use walkdir::WalkDir;

use super::central_repo;
use super::repo_lock::RepoLock;
use super::skill_metadata;
use super::skill_store::{ScenarioRecord, SkillRecord, SkillStore};

mod deferred_edits;

use deferred_edits::{DeferredEdits, FetchedUpdate, TagEdit};
pub(crate) use deferred_edits::{
    apply_preset_include_ops, path as deferred_edits_path, PresetIncludeEditOp,
};

const SCHEMA_VERSION: u32 = 1;
const APP_MIN_VERSION: &str = "2.0.0";

#[derive(Debug, Serialize, Deserialize)]
pub struct SchemaFile {
    pub schema_version: u32,
    pub app_min_version: String,
    pub created_by: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SourceMeta {
    #[serde(rename = "type")]
    pub source_type: String,
    #[serde(rename = "ref")]
    pub ref_: Option<String>,
    pub subpath: Option<String>,
    pub branch: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SkillMetaFile {
    pub schema_version: u32,
    pub skill_id: String,
    /// The name the skill was installed under, kept only where it is not
    /// the one a reindex infers from the folder: its SKILL.md's name, else
    /// the folder's. Records written before names were kept have none
    /// (9d54a1c).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub path: String,
    pub path_key: String,
    pub enabled: bool,
    pub tags: Vec<String>,
    pub source: SourceMeta,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScenarioMetaFile {
    pub schema_version: u32,
    pub scenario_id: String,
    pub name: String,
    pub description: Option<String>,
    pub icon: Option<String>,
    pub sort_order: i32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScenarioSkillMetaFile {
    pub schema_version: u32,
    pub scenario_id: String,
    pub skill_id: String,
    pub sort_order: i32,
    pub tools: BTreeMap<String, bool>,
}

impl SkillMetaFile {
    /// The name the record keeps for its skill, if any (9d54a1c).
    pub(crate) fn installed_name(&self) -> Option<&str> {
        self.name.as_deref().filter(|name| !name.trim().is_empty())
    }
}

/// The name of the skill in `dir` when nothing else names it: its SKILL.md's
/// (`parsed_name`), else its folder's.
fn name_from_folder(dir: &Path, parsed_name: Option<String>) -> String {
    parsed_name
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| {
            dir.file_name()
                .map(|name| name.to_string_lossy().to_string())
                .unwrap_or_else(|| "unknown-skill".to_string())
        })
}

/// Reindex refused: the metadata lists no skills while the central repo has
/// skill directories (applying it would empty the library). Typed so startup
/// can tell it apart from other failures.
#[derive(Debug)]
pub struct EmptySkillMetadata;

impl std::fmt::Display for EmptySkillMetadata {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "sync metadata contains no skills, but the central repository contains skill directories",
        )
    }
}

impl std::error::Error for EmptySkillMetadata {}

pub fn metadata_dir() -> PathBuf {
    central_repo::skills_dir().join(".skills-manager")
}

/// Whether any part of the sync snapshot is there: one synced ahead of the
/// rest counts too, the members of the presets alone included (sm-2eo.7
/// R10). This device's own files beside it (`fork-*`) are no part of it.
pub fn metadata_exists() -> bool {
    ["schema.json", "skills", "scenarios", "scenario-skills"]
        .iter()
        .any(|part| metadata_dir().join(part).exists())
}

/// Whether `.skills-manager` holds any part of a sync snapshot: a part
/// [`metadata_exists`] reads, or `presets` or `tags.json`, which other
/// versions of the app keep. A library with none of them was backed up
/// before metadata existed; this device's own files there (`fork-*`, its
/// identity) say nothing of that (sm-1pg.3 A6).
pub(crate) fn has_metadata_artifact() -> bool {
    metadata_exists()
        || ["presets", "tags.json"]
            .iter()
            .any(|part| metadata_dir().join(part).exists())
}

pub fn has_complete_skill_snapshot() -> bool {
    metadata_dir().join("schema.json").is_file() && metadata_dir().join("skills").is_dir()
}

/// An error unless the skills snapshot is whole: a reindex never reads part
/// of one, nor does a start open the library on it. The snapshot of a
/// library with no skills is completed here: Git keeps no empty folder, so
/// its clone has the schema without `skills/` (sm-1pg.3 A6).
pub(crate) fn ensure_complete_skill_snapshot() -> Result<()> {
    if has_complete_skill_snapshot() {
        return Ok(());
    }
    if is_snapshot_of_no_skills()? {
        fs::create_dir_all(metadata_dir().join("skills"))?;
        return Ok(());
    }
    bail!("incomplete sync metadata snapshot: missing schema.json or skills directory");
}

/// Whether the snapshot is one of no skills that Git left without its empty
/// `skills/` folder: a valid schema file, no `skills/` entry at all, nothing
/// in the library that could be a skill (any folder or link, a dangling one
/// included) and no preset membership record. Anything else is part of a
/// snapshot, which fails closed.
fn is_snapshot_of_no_skills() -> Result<bool> {
    let meta = metadata_dir();
    match fs::symlink_metadata(meta.join("skills")) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        _ => return Ok(false),
    }
    if !has_valid_schema_file(&meta.join("schema.json")) {
        return Ok(false);
    }
    Ok(!library_has_skill_entry(&central_repo::skills_dir())?
        && !has_membership_record(&meta.join("scenario-skills"))?)
}

/// Whether `path` is a regular file holding a schema this app reads.
fn has_valid_schema_file(path: &Path) -> bool {
    let is_regular_file = fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_file());
    is_regular_file
        && fs::read_to_string(path)
            .ok()
            .and_then(|raw| serde_json::from_str::<SchemaFile>(&raw).ok())
            .is_some_and(|schema| schema.schema_version <= SCHEMA_VERSION)
}

/// Whether the library root holds anything but files beside the repository
/// and the metadata: every skill is a folder, or a link to one.
fn library_has_skill_entry(root: &Path) -> Result<bool> {
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if matches!(entry.file_name().to_str(), Some(".git" | ".skills-manager")) {
            continue;
        }
        if !entry.file_type()?.is_file() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether the membership folder holds anything but empty folders.
fn has_membership_record(root: &Path) -> Result<bool> {
    match fs::symlink_metadata(root) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err.into()),
        Ok(meta) if !meta.file_type().is_dir() => return Ok(true),
        Ok(_) => {}
    }
    for entry in WalkDir::new(root).min_depth(1) {
        if !entry?.file_type().is_dir() {
            return Ok(true);
        }
    }
    Ok(false)
}

#[allow(dead_code)]
pub fn write_all_from_db(store: &SkillStore) -> Result<()> {
    // Foreground wait: this runs at startup and from CLI preset/enable
    // commands, which must succeed (startup aborts on error), not skip.
    let _lock = RepoLock::acquire_foreground("write sync metadata")?;
    write_all_from_db_unlocked(store)
}

/// Runs `f` while holding the central-repo lock. Callers are user-initiated
/// operations (set tags, delete, preset edits, imports), so we wait out
/// transient contention with background work instead of failing fast.
pub(crate) fn with_repo_lock<T, F>(operation: &str, f: F) -> Result<T>
where
    F: FnOnce() -> Result<T>,
{
    let _lock = RepoLock::acquire_foreground(operation)?;
    f()
}

pub(crate) fn write_all_from_db_unlocked(store: &SkillStore) -> Result<()> {
    if let Some(deferral) = Deferral::now()? {
        return write_while_deferred(store, deferral);
    }
    // Before a folder is made, which would complete part of a snapshot.
    let kept = DeferredEdits::read()?;
    let presets_rewrite = full_write_of_presets(&kept);
    let skills_rewrite = full_write_of_skills(&kept);
    fs::create_dir_all(metadata_dir().join("skills"))?;
    write_schema()?;
    let skill_files = write_skill_records_from_db(store, skills_rewrite, &kept)?;
    let deletions_allowed = super::reindex_guard::deletions_allowed();
    let preset_files = match presets_rewrite {
        Some(rewrite) => {
            fs::create_dir_all(metadata_dir().join("scenarios"))?;
            fs::create_dir_all(metadata_dir().join("scenario-skills"))?;
            let written = write_scenario_records_from_db(store, rewrite, &kept)?;
            if rewrite == Rewrite::Allowed {
                super::preset_composition::write_all_preset_includes_files_unlocked(
                    store,
                    deletions_allowed,
                )?;
            }
            // Only a whole write leaves records of the presets to go.
            (rewrite == Rewrite::Allowed).then_some(written)
        }
        None => None,
    };
    // sm-69q.18: after a failed reindex the database is behind the disk, and
    // what it does not know is not stale (see reindex_guard).
    if deletions_allowed {
        let skill_files = (skills_rewrite == Rewrite::Allowed).then_some(&skill_files);
        remove_stale_records(skill_files, preset_files.as_ref())?;
        super::fork_files::sweep_orphans_unlocked(store)?;
        if preset_files.is_some() {
            super::preset_composition::sweep_orphan_preset_includes_unlocked(store)?;
            super::curation_notes::sweep_orphan_preset_notes_unlocked(store)?;
        }
    }
    Ok(())
}

/// How a full metadata write writes the preset records: whole, unless the
/// owner's preset edits are kept, which a reindex has yet to read with the
/// preset records. Until then a record may hold what the database has not
/// read, as while a reindex is put off: only a record of none is added,
/// into a whole presets snapshot alone, and none is deleted (sm-2eo.7
/// R12). `None` writes none.
fn full_write_of_presets(kept: &DeferredEdits) -> Option<Rewrite> {
    if !kept.has_preset_edits() {
        return Some(Rewrite::Allowed);
    }
    metadata_has_complete_scenario_snapshot().then_some(Rewrite::KeepExisting)
}

/// How a full metadata write writes the skill records: whole, unless the
/// owner's skill edits are kept, which a reindex has yet to read with the
/// skill records. Until then a record may hold what the database has not
/// read, another device's change of a field the owner did not edit: only a
/// record of none is added, and none is deleted (sm-2eo.7 R13).
fn full_write_of_skills(kept: &DeferredEdits) -> Rewrite {
    match kept.has_skill_edits() {
        true => Rewrite::KeepExisting,
        false => Rewrite::Allowed,
    }
}

/// Rewrite one preset member's file, which holds its per-agent toggles, for
/// callers that change only that member's `tools_changed`.
/// `write_all_from_db_unlocked` fsyncs every metadata file, too slow for
/// commands that run once per (skill, agent) pair. Without a complete
/// scenario snapshot the reindex leaves memberships to the database, so
/// there is nothing to keep in step. While a reindex is put off, or has yet
/// to read the edits kept (R12), the file may hold another device's toggles
/// not read yet: only those changed here are written over it (sm-2eo.7 R9),
/// in the file it is kept in (R11), never another member's (R12), and they
/// are kept with the deferred edits, for a snapshot that arrives later too
/// (R10). A member with no file the owner did not add is not given one then:
/// its record, with another device's toggles, may be on its way, and one
/// made here would be read in its place (R14).
pub(crate) fn write_scenario_skill_unlocked(
    store: &SkillStore,
    scenario_id: &str,
    skill_id: &str,
    tools_changed: &[String],
) -> Result<()> {
    let keeps_edits = super::reindex_guard::is_reindex_deferred() || DeferredEdits::are_kept();
    if !keeps_edits && !metadata_has_complete_scenario_snapshot() {
        return Ok(());
    }
    let skill_ids = store.get_skill_ids_for_scenario(scenario_id)?;
    let Some(index) = skill_ids.iter().position(|id| id == skill_id) else {
        return Ok(());
    };
    let tools = store
        .get_scenario_skill_tool_toggles(scenario_id, skill_id)?
        .into_iter()
        .map(|toggle| (toggle.tool, toggle.enabled))
        .collect::<BTreeMap<_, _>>();
    let changed: BTreeMap<String, bool> = tools_changed
        .iter()
        .filter_map(|tool| tools.get(tool).map(|enabled| (tool.clone(), *enabled)))
        .collect();
    let mut added_here = false;
    if keeps_edits {
        let edits = DeferredEdits::keep(|edits| {
            let presets = &mut edits.membership_toggles;
            let member = presets.entry(scenario_id.to_string()).or_default();
            member.entry(skill_id.to_string()).or_default().extend(changed.clone());
        })?;
        let added = edits.members_added.get(scenario_id);
        added_here = added.is_some_and(|added| added.contains_key(skill_id));
    }
    if !metadata_has_complete_scenario_snapshot() {
        return Ok(());
    }
    let has_file = !membership_records_where(|member| {
        member.scenario_id == scenario_id && member.skill_id == skill_id
    })
    .is_empty();
    if keeps_edits && !has_file && !added_here {
        return Ok(());
    }
    // A file named for it that cannot be read may be its record arriving:
    // the change kept waits for it, and one not kept is refused (sm-2eo.7
    // R16).
    let Some(path) = membership_file(scenario_id, skill_id) else {
        if !keeps_edits {
            bail!(
                "the record of {skill_id} in preset {scenario_id} is not written: the file \
                 named for it cannot be read"
            );
        }
        return Ok(());
    };
    let unread = match keeps_edits {
        true => read_record::<ScenarioSkillMetaFile>(&path)?,
        false => None,
    };
    let member = match unread {
        Some(mut kept) => {
            kept.tools.extend(changed);
            kept
        }
        None => ScenarioSkillMetaFile {
            schema_version: SCHEMA_VERSION,
            scenario_id: scenario_id.to_string(),
            skill_id: skill_id.to_string(),
            sort_order: index as i32,
            tools,
        },
    };
    atomic_write_json(&path, &member)
}

/// A change the owner made to the presets, as [`write_preset_edit_unlocked`]
/// writes it.
pub(crate) enum PresetEdit<'a> {
    /// A preset made, or its name, description or icon changed.
    Preset(&'a str),
    /// The presets put in another order.
    Order,
    /// A preset deleted.
    Deleted(&'a str),
    /// Skills added to a preset, or taken out of it.
    Members(&'a str, &'a [String]),
    /// A preset's skills put in another order.
    MemberOrder(&'a str),
}

/// Write the metadata after the owner changed the presets as `edit` says.
/// While a reindex is put off, a record may hold another device's change not
/// read yet: only what the owner changed is written over it, in the file it
/// is kept in, and what they deleted is deleted, so the reindex reads their
/// change (sm-2eo.7 R9, R11). The change is kept with the deferred edits
/// too, even while the presets snapshot is only part there: the reindex lays
/// it over the snapshot once it is whole (R10), and until it has, a later
/// change is kept too, and written as one made while the reindex is put off
/// (R11, R12): the full write before it keeps the records there.
pub(crate) fn write_preset_edit_unlocked(store: &SkillStore, edit: PresetEdit<'_>) -> Result<()> {
    write_all_from_db_unlocked(store)?;
    if !super::reindex_guard::is_reindex_deferred() && !DeferredEdits::are_kept() {
        return Ok(());
    }
    keep_preset_edit(store, &edit)?;
    if !metadata_has_complete_scenario_snapshot() {
        return Ok(());
    }
    match edit {
        PresetEdit::Preset(id) => {
            let Some(preset) = store.get_all_scenarios()?.into_iter().find(|it| it.id == id) else {
                return Ok(());
            };
            // The edit kept waits for a record arriving (sm-2eo.7 R16).
            let Some(path) = scenario_file(id) else {
                return Ok(());
            };
            let unread = read_record::<ScenarioMetaFile>(&path)?;
            let sort_order = unread.map_or(preset.sort_order, |kept| kept.sort_order);
            atomic_write_json(&path, &scenario_meta(&ScenarioRecord { sort_order, ..preset }))
        }
        PresetEdit::Order => {
            for preset in store.get_all_scenarios()? {
                let Some(path) = scenario_file(&preset.id) else {
                    continue;
                };
                if let Some(kept) = read_record::<ScenarioMetaFile>(&path)? {
                    let sort_order = preset.sort_order;
                    atomic_write_json(&path, &ScenarioMetaFile { sort_order, ..kept })?;
                }
            }
            Ok(())
        }
        PresetEdit::Deleted(id) => {
            remove_records_of_preset(id)?;
            super::preset_composition::on_preset_deleted_files_unlocked(id)?;
            super::curation_notes::on_preset_deleted_curation_note_unlocked(id)
        }
        // A skill added has its record from the write above, unless one is
        // there already.
        PresetEdit::Members(id, skills) => {
            let members = store.get_skill_ids_for_scenario(id)?;
            for skill in skills.iter().filter(|skill| !members.contains(skill)) {
                let records = membership_records_where(|member| {
                    member.scenario_id == id && &member.skill_id == skill
                });
                for (path, _) in records {
                    remove_if_there(&path)?;
                }
            }
            Ok(())
        }
        PresetEdit::MemberOrder(id) => {
            for (index, skill) in store.get_skill_ids_for_scenario(id)?.iter().enumerate() {
                let Some(path) = membership_file(id, skill) else {
                    continue;
                };
                if let Some(kept) = read_record::<ScenarioSkillMetaFile>(&path)? {
                    let sort_order = index as i32;
                    atomic_write_json(&path, &ScenarioSkillMetaFile { sort_order, ..kept })?;
                }
            }
            Ok(())
        }
    }
}

/// Keep the owner's preset `edit` with the deferred edits, as the database
/// holds what it changed: of the members, only those it added, took out or
/// put in another place, so a member another device added that the database
/// has not read stays (sm-2eo.7 R11).
fn keep_preset_edit(store: &SkillStore, edit: &PresetEdit<'_>) -> Result<()> {
    match *edit {
        PresetEdit::Preset(id) => {
            let Some(preset) = store.get_all_scenarios()?.into_iter().find(|it| it.id == id) else {
                return Ok(());
            };
            DeferredEdits::keep(|edits| {
                edits.deleted_presets.remove(id);
                edits.preset_upserts.insert(id.to_string(), scenario_meta(&preset));
            })?;
        }
        PresetEdit::Order => {
            let places = store.get_all_scenarios()?.into_iter();
            let order = places.map(|preset| (preset.id, preset.sort_order)).collect();
            DeferredEdits::keep(|edits| edits.preset_order = order)?;
        }
        PresetEdit::Deleted(id) => {
            DeferredEdits::keep(|edits| edits.note_preset_deleted(id))?;
        }
        PresetEdit::Members(id, skills) => {
            let members = member_records(store, id)?;
            DeferredEdits::keep(|edits| {
                for skill in skills {
                    match members.iter().find(|member| &member.skill_id == skill) {
                        Some(member) => edits.note_member_added(member.clone()),
                        None => edits.note_member_removed(id, skill),
                    }
                }
            })?;
        }
        PresetEdit::MemberOrder(id) => {
            let members = member_records(store, id)?.into_iter();
            let order = members.map(|member| (member.skill_id, member.sort_order)).collect();
            DeferredEdits::keep(|edits| {
                edits.member_order.insert(id.to_string(), order);
            })?;
        }
    }
    Ok(())
}

/// Persist one preset's outgoing `preset_includes` edit to
/// `.skills-manager/fork-preset-includes.<preset_id>.json`, or buffer the
/// ordered operation in `DeferredEdits` while reindex is deferred (or retained
/// edits exist) so incoming sibling includes on disk are never overwritten
/// before reindex replays over them (`AGY-W9-W1-4`, `CODEX-W9-W1-17`).
/// Caller holds `RepoLock`.
pub(crate) fn write_preset_includes_edit_unlocked(
    store: &SkillStore,
    preset_id: &str,
    edit_op: PresetIncludeEditOp,
) -> Result<()> {
    write_preset_includes_edits_unlocked(store, preset_id, vec![edit_op])
}

/// Persist one preset's ordered batch of `preset_includes` edits to
/// `.skills-manager/fork-preset-includes.<preset_id>.json`, or buffer every
/// ordered operation atomically in `DeferredEdits` while reindex is deferred
/// (or retained edits exist) so incoming sibling includes on disk are never
/// overwritten before reindex replays over them (`AGY-W9-W1-4`,
/// `CODEX-W9-W1-17`, `CODEX-W9-W2-1`).
/// Caller holds `RepoLock`.
pub(crate) fn write_preset_includes_edits_unlocked(
    store: &SkillStore,
    preset_id: &str,
    edit_ops: Vec<PresetIncludeEditOp>,
) -> Result<()> {
    let keeps_edits = super::reindex_guard::is_reindex_deferred() || DeferredEdits::are_kept();
    if keeps_edits {
        DeferredEdits::keep(|edits| {
            for op in edit_ops {
                edits.note_preset_include_op(preset_id, op);
            }
        })?;
        return Ok(());
    }
    super::preset_composition::write_preset_includes_file_unlocked(store, preset_id)
}

/// Remove each record of preset `id` and of its members, in whatever file
/// it is kept (sm-2eo.7 R11), and its members' folder, if that is left
/// empty.
fn remove_records_of_preset(id: &str) -> Result<()> {
    let scenarios = metadata_dir().join("scenarios");
    let presets = records_where::<ScenarioMetaFile>(&scenarios, 1, |preset| {
        preset.scenario_id == id
    });
    let members = membership_records_where(|member| member.scenario_id == id);
    let paths = presets.into_iter().map(|(path, _)| path);
    for path in paths.chain(members.into_iter().map(|(path, _)| path)) {
        remove_if_there(&path)?;
    }
    // Only once empty: a file there may hold another preset's member
    // (sm-2eo.7 R12).
    let _ = fs::remove_dir(metadata_dir().join("scenario-skills").join(id));
    Ok(())
}

/// Each record of the JSON files `depth` below `dir` that `is_it` picks,
/// with the path of its file. A file that cannot be read holds none here:
/// the reindex reports it.
fn records_where<T: for<'de> Deserialize<'de>>(
    dir: &Path,
    depth: usize,
    is_it: impl Fn(&T) -> bool,
) -> Vec<(PathBuf, T)> {
    WalkDir::new(dir)
        .min_depth(depth)
        .max_depth(depth)
        .into_iter()
        .flatten()
        .filter(|entry| entry.file_type().is_file() && is_json(entry.path()))
        .filter_map(|entry| {
            let record = read_record::<T>(entry.path()).ok().flatten()?;
            is_it(&record).then(|| (entry.into_path(), record))
        })
        .collect()
}

/// The membership records `is_it` picks, each with the path of its file.
fn membership_records_where(
    is_it: impl Fn(&ScenarioSkillMetaFile) -> bool,
) -> Vec<(PathBuf, ScenarioSkillMetaFile)> {
    records_where(&metadata_dir().join("scenario-skills"), 2, is_it)
}

/// The file the record of `key` is kept in: `named`, the file named for
/// it, when that holds it, else as [`RecordFiles::file_for`] finds it
/// `depth` below `dir`, `None` where that finds none. A change is written
/// there, never to a second file beside it (sm-2eo.7 R11), nor over
/// another's record (R12), nor beside a record still arriving (R16).
fn record_file<T: for<'de> Deserialize<'de>, K: Eq + Hash>(
    named: PathBuf,
    dir: &Path,
    depth: usize,
    key: K,
    key_of: impl Fn(T) -> K,
) -> Option<PathBuf> {
    if read_record::<T>(&named).ok().flatten().is_some_and(|record| key_of(record) == key) {
        return Some(named);
    }
    RecordFiles::read(dir, depth, key_of).file_for(key, named)
}

/// The file skill `id`'s record is kept in, as [`record_file`] finds it.
fn skill_file(id: &str) -> Option<PathBuf> {
    let dir = metadata_dir().join("skills");
    let key_of = |meta: SkillMetaFile| meta.skill_id;
    record_file(skill_record_path(id), &dir, 1, id.to_string(), key_of)
}

/// The file preset `id`'s record is kept in, as [`record_file`] finds it.
fn scenario_file(id: &str) -> Option<PathBuf> {
    let dir = metadata_dir().join("scenarios");
    let key_of = |meta: ScenarioMetaFile| meta.scenario_id;
    record_file(scenario_record_path(id), &dir, 1, id.to_string(), key_of)
}

/// The file the record of skill `skill_id`'s membership of preset
/// `scenario_id` is kept in, as [`record_file`] finds it.
fn membership_file(scenario_id: &str, skill_id: &str) -> Option<PathBuf> {
    let dir = metadata_dir().join("scenario-skills");
    let named = membership_record_path(scenario_id, skill_id);
    let key = (scenario_id.to_string(), skill_id.to_string());
    record_file(named, &dir, 2, key, member_key)
}

/// What a membership record is the record of: its preset and its skill.
fn member_key(member: ScenarioSkillMetaFile) -> (String, String) {
    (member.scenario_id, member.skill_id)
}

/// The files records are kept in, `depth` below a folder, by the key of the
/// record each holds, with the names of those files.
struct RecordFiles<K> {
    kept_in: HashMap<K, PathBuf>,
    /// The names of what is there, lowercase: a name that differs in case
    /// alone is the same file on some volumes.
    taken: HashSet<String>,
    /// The names, as `taken` has them, of the JSON files whose record could
    /// not be read.
    unreadable: HashSet<String>,
}

impl<K: Eq + Hash> RecordFiles<K> {
    /// The records `depth` below `dir`, each by `key_of`; a file whose
    /// record cannot be read holds none here, but keeps its name: it may be
    /// a record still arriving, never to be written over (sm-2eo.7 R13). Of
    /// two files holding records of one key, the first is the one it is
    /// kept in.
    fn read<T: for<'de> Deserialize<'de>>(
        dir: &Path,
        depth: usize,
        key_of: impl Fn(T) -> K,
    ) -> Self {
        let mut files =
            Self { kept_in: HashMap::new(), taken: HashSet::new(), unreadable: HashSet::new() };
        let entries = WalkDir::new(dir).min_depth(depth).max_depth(depth).into_iter();
        for entry in entries.flatten() {
            let name = name_key(entry.path());
            files.taken.insert(name.clone());
            if !entry.file_type().is_file() || !is_json(entry.path()) {
                continue;
            }
            match read_record::<T>(entry.path()) {
                Ok(Some(record)) => {
                    files.kept_in.entry(key_of(record)).or_insert(entry.into_path());
                }
                Ok(None) => {}
                Err(_) => {
                    files.unreadable.insert(name);
                }
            }
        }
        files
    }

    /// The files a full write keeps the records of `kept_in` in, and those
    /// it could not read ([`WrittenRecords`]).
    fn written(self, kept_in: HashMap<K, PathBuf>) -> WrittenRecords<K> {
        WrittenRecords { kept_in, unreadable: self.unreadable }
    }

    /// Whether a record of `key` is kept in a file there.
    fn holds(&self, key: &K) -> bool {
        self.kept_in.contains_key(key)
    }

    /// The file the record of `key` is kept in. One kept in none goes to
    /// `named`, the file named for it, unless another record is kept there,
    /// as another device may have synced it: then to the first name beside
    /// it no record is kept in, `<id>-1.json` on (sm-2eo.7 R12). `None`
    /// while `named` could not be read: it may be the record of `key` still
    /// arriving, which one made beside it would be read with (R16).
    fn file_for(&mut self, key: K, named: PathBuf) -> Option<PathBuf> {
        if let Some(path) = self.kept_in.get(&key) {
            return Some(path.clone());
        }
        if self.unreadable.contains(&name_key(&named)) {
            return None;
        }
        let path = free_file(named, &self.taken);
        self.taken.insert(name_key(&path));
        self.kept_in.insert(key, path.clone());
        Some(path)
    }
}

/// `named`, or, with its name in `taken` or something there, the first
/// `<stem>-<n>.json` beside it free of both.
fn free_file(named: PathBuf, taken: &HashSet<String>) -> PathBuf {
    let stem = named.file_stem().unwrap_or_default().to_string_lossy().into_owned();
    let mut path = named.clone();
    let mut n = 0;
    while taken.contains(&name_key(&path)) || central_repo::is_taken(&path) {
        n += 1;
        path = named.with_file_name(format!("{stem}-{n}.json"));
    }
    path
}

/// `path`, lowercase, to compare file names as a volume that ignores case
/// does.
fn name_key(path: &Path) -> String {
    path.to_string_lossy().to_lowercase()
}

/// Whether `path` names a JSON file, as the volume names it: `FOO.JSON` is
/// one too (sm-2eo.7 R11).
fn is_json(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
}

/// Remove the file at `path`, if one is there.
fn remove_if_there(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err.into()),
        _ => Ok(()),
    }
}

/// The record at `path`, `None` when there is none; one that cannot be read
/// is an error.
fn read_record<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<Option<T>> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).with_context(|| format!("failed to read {}", path.display())),
    };
    let record = serde_json::from_slice(&bytes)
        .with_context(|| format!("invalid metadata file {}", path.display()))?;
    Ok(Some(record))
}

#[allow(dead_code)]
pub fn reindex_from_metadata(store: &SkillStore) -> Result<()> {
    // Foreground wait: runs at process startup (GUI and every CLI invocation),
    // which aborts on error — better to wait out transient contention than fail.
    let _lock = RepoLock::acquire_foreground("reindex sync metadata")?;
    reindex_from_metadata_unlocked(store)
}

pub(crate) fn reindex_from_metadata_unlocked(store: &SkillStore) -> Result<()> {
    let result = reindex_from_metadata_once(store);
    super::reindex_guard::record_reindex_outcome(&result);
    if result.is_ok() {
        // sm-2eo.3: a pull can bring what makes an automatic hold stale.
        super::auto_round_state::revalidate_holds_unlocked(store);
    }
    result
}

fn reindex_from_metadata_once(store: &SkillStore) -> Result<()> {
    super::reindex_guard::ensure_old_library_in()?;
    if !metadata_exists() {
        // The edits kept stay, for the snapshot that arrives (sm-2eo.7 R11).
        return Ok(());
    }
    ensure_complete_skill_snapshot()?;
    write_awaited_skill_records(store)?;

    // sm-2eo.7 R10: what the owner changed while the reindex was put off is
    // laid over what is read, and written back with it.
    let edits = DeferredEdits::read()?;
    let skills = read_skill_files_with_edits(&edits)?;
    if skills.is_empty() && central_repo_has_valid_skill_dirs()? {
        return Err(EmptySkillMetadata.into());
    }
    ensure_unique_path_keys(&skills)?;

    let has_complete_scenario_snapshot = metadata_has_complete_scenario_snapshot();
    let (scenarios, memberships) = match has_complete_scenario_snapshot {
        true => read_presets_with_edits(&edits)?,
        false => (Vec::new(), Vec::new()),
    };
    let now = chrono::Utc::now().timestamp_millis();
    let skills_root = central_repo::skills_dir();

    let metadata_ids: HashSet<String> = skills.iter().map(|m| m.skill_id.clone()).collect();
    let metadata_path_keys: HashSet<String> = skills
        .iter()
        .map(|m| m.path_key.clone())
        .filter(|pk| !pk.is_empty())
        .collect();

    // sm-69q.22: everything is read and hashed before the first write, and
    // the writes are one transaction, so a failure leaves the database as it
    // was. (Only rows of metadata ids are looked up here.)
    let existing_by_id: HashMap<String, SkillRecord> = store
        .get_all_skills()?
        .into_iter()
        .map(|skill| (skill.id.clone(), skill))
        .collect();
    let outside: HashSet<String> = existing_by_id
        .values()
        .filter(|skill| is_outside_skills_root(&skill.central_path))
        .map(|skill| skill.id.clone())
        .collect();
    // sm-2eo.7 R9: never reached while the old library is being taken in,
    // as the guard above refuses; should it be, a skill taken in that waits
    // for its record keeps its row and its folder. Which skills wait is read
    // before anything is written: what cannot be read is an error (R14).
    let awaiting = central_repo::try_skills_awaiting_sync_records()?;
    let awaited = AwaitedRows::of(&awaiting, &existing_by_id);
    // sm-2eo.7 R13: a skill whose source the owner chose, or an update moved
    // on, or whose tags they set, while its record was away keeps its row,
    // and that edit, until the record is read, wherever its folder is
    // meanwhile (R14, R15). Per-skill tag deltas matched by `path_key` onto a
    // first-connect ID-remapped record are already read and settled cleanly.
    let edits_awaiting_records: HashSet<String> = existing_by_id
        .keys()
        .filter(|id| edits.has_unread_skill_edit(id, &metadata_ids, &metadata_path_keys))
        .cloned()
        .collect();
    // The rows kept without their records read, or, below, their folders
    // found: the edits of them stay.
    let mut unread: HashSet<String> = existing_by_id
        .keys()
        .filter(|id| !metadata_ids.contains(*id))
        .filter(|id| awaiting.contains(*id) || edits_awaiting_records.contains(*id))
        .cloned()
        .collect();

    // Hashing reads every file of every skill, and this runs at each launch and
    // each CLI command: a library holding one 13k-file skill took 90 s on
    // Windows (#623). Reuse the hash a skill's unchanged stamp was recorded with.
    // A stamp only counts while its hash is still the record's, so a hash some
    // other path wrote since (install, update) is never paired with a stale one.
    let stamps = store.get_content_stamps().unwrap_or_else(|err| {
        log::warn!("reindex: content stamps unreadable, hashing every skill: {err:#}");
        HashMap::new()
    });

    // Per metadata record: its row, tags and content stamp, or None to drop it.
    let mut rows = Vec::new();
    for meta in skills {
        if outside.contains(&meta.skill_id) {
            continue;
        }
        // sm-69q.22: a dangling link or a case-only difference is not a
        // missing folder.
        let skill_dir = match super::reindex_guard::locate_skill_dir(&skills_root, &meta.path) {
            super::reindex_guard::SkillDir::Found(dir) => dir,
            super::reindex_guard::SkillDir::Unreachable(link) => {
                awaited.ensure_kept(&meta.skill_id, &link)?;
                let previous = existing_by_id.get(&meta.skill_id);
                let record = super::reindex_guard::unreachable_record(&meta, &link, previous, now);
                rows.push((meta.skill_id, Some((record, meta.tags, None))));
                continue;
            }
            super::reindex_guard::SkillDir::Gone => {
                // sm-2eo.7 R16: a record here before its folder keeps the row
                // of a skill that waits, or that the owner edited, as it is,
                // and the edits of it, until the folder arrives.
                let keeps_row =
                    awaiting.contains(&meta.skill_id) || edits.edits_skill(&meta.skill_id);
                if !keeps_row {
                    rows.push((meta.skill_id, None));
                } else if existing_by_id.contains_key(&meta.skill_id) {
                    unread.insert(meta.skill_id);
                }
                continue;
            }
        };
        awaited.ensure_kept(&meta.skill_id, &skill_dir)?;

        let parsed = skill_metadata::parse_skill_md(&skill_dir);
        let previous = existing_by_id.get(&meta.skill_id);
        // The name the record keeps (9d54a1c). A record written before names
        // were kept has none: this device's row keeps the name it was
        // installed under, while its folder has not moved, however its path
        // is spelled (sm-1pg.3 A3). A folder a snapshot moved is named by
        // what it holds.
        let name = meta
            .installed_name()
            .map(str::to_string)
            .or_else(|| {
                previous
                    .filter(|prev| is_same_skill_folder(Path::new(&prev.central_path), &skill_dir))
                    .map(|prev| prev.name.clone())
                    .filter(|name| !name.trim().is_empty())
            })
            .unwrap_or_else(|| name_from_folder(&skill_dir, parsed.name));
        let central_path = skill_dir.to_string_lossy().to_string();

        let cached = previous
            .and_then(|prev| prev.content_hash.as_deref())
            .and_then(|hash| {
                stamps
                    .get(&meta.skill_id)
                    .filter(|(_, stamped)| stamped == hash)
            })
            .map(|(stamp, hash)| (stamp.as_str(), hash.as_str()));
        let hashed = super::content_hash::hash_directory_reusing(&skill_dir, cached);
        let new_hash = Some(hashed.hash.clone());
        let updated_at = match previous {
            Some(prev) if prev.content_hash == new_hash => prev.updated_at,
            _ => now,
        };

        let record = with_device_source(
            SkillRecord {
                id: meta.skill_id.clone(),
                name,
                description: parsed.description,
                source_type: meta.source.source_type.clone(),
                source_ref: None,
                source_ref_resolved: None,
                source_subpath: meta.source.subpath.clone(),
                source_branch: meta.source.branch.clone(),
                source_revision: None,
                remote_revision: None,
                central_path,
                content_hash: new_hash,
                enabled: meta.enabled,
                created_at: previous.map(|s| s.created_at).unwrap_or(now),
                updated_at,
                status: "ok".to_string(),
                update_status: "unknown".to_string(),
                last_checked_at: None,
                last_check_error: None,
            },
            &meta,
            previous,
        );
        let stamp = hashed.stamp.map(|stamp| (stamp, hashed.hash));
        rows.push((meta.skill_id, Some((record, meta.tags, stamp))));
    }

    let pending_clone_remaps = super::clone_metadata_carry::read_pending_clone_id_remaps()?;
    let transaction = super::reindex_guard::ReindexTransaction::begin(store)?;
    // Every row that goes, goes first: a folder it named is free for a row
    // rewritten below (sm-2eo.7 R14).
    let gone: HashSet<&str> = rows
        .iter()
        .filter(|(_, row)| row.is_none())
        .map(|(skill_id, _)| skill_id.as_str())
        .collect();
    // Preserve device-local `target_preset_exclusions` strictly for confirmed
    // first-connect clone skill ID remaps recorded by `clone_metadata_carry`
    // (`CODEX-W9-W1-20` + Repair-Delta #2), never inferring remaps during
    // ordinary remote pulls.
    let surviving_skill_ids: HashSet<&str> = rows
        .iter()
        .filter(|(_, row)| row.is_some())
        .map(|(skill_id, _)| skill_id.as_str())
        .collect();
    let skill_id_remaps: HashMap<String, String> = pending_clone_remaps
        .skill_id_remaps
        .iter()
        .filter(|(old_id, new_id)| {
            old_id != new_id && surviving_skill_ids.contains(new_id.as_str())
        })
        .map(|(old_id, new_id)| (old_id.clone(), new_id.clone()))
        .collect();
    let remapped_exclusions = if skill_id_remaps.is_empty() {
        Vec::new()
    } else {
        super::preset_bindings::capture_remapped_target_exclusions_in_tx(store, &skill_id_remaps)?
    };
    for existing in store.get_all_skills()? {
        let kept = outside.contains(&existing.id)
            || awaiting.contains(&existing.id)
            || edits_awaiting_records.contains(&existing.id);
        let unlisted = !metadata_ids.contains(&existing.id) && !kept;
        if unlisted || gone.contains(existing.id.as_str()) {
            store.delete_skill(&existing.id)?;
        }
    }

    // Each row rewritten below is parked on a placeholder first, so path
    // reassignments between skills (renames or merge collision reshuffles)
    // cannot trip the UNIQUE constraint mid-loop. A row kept as it is keeps
    // its path, as one waiting for its record does (sm-2eo.7 R13).
    let rewritten: HashSet<&str> = rows
        .iter()
        .filter(|(_, row)| row.is_some())
        .map(|(skill_id, _)| skill_id.as_str())
        .collect();
    let kept_as_they_are: HashSet<String> = existing_by_id
        .keys()
        .filter(|skill_id| !rewritten.contains(skill_id.as_str()))
        .cloned()
        .collect();
    store.park_central_paths_for_reindex(&kept_as_they_are)?;

    for (skill_id, row) in rows {
        let Some((record, tags, stamp)) = row else {
            continue;
        };
        store.upsert_skill(&record)?;
        store.set_tags_for_skill(&skill_id, &tags)?;
        // After the row, so a stamp is never stored ahead of the hash it vouches
        // for. A cache that could not be written costs a re-read next launch.
        if let Some((stamp, hash)) = &stamp {
            if let Err(err) = store.set_content_stamp(&skill_id, stamp, hash) {
                log::warn!("reindex: cannot record content stamp for {skill_id}: {err:#}");
            }
        }
    }
    if !remapped_exclusions.is_empty() {
        super::preset_bindings::restore_remapped_target_exclusions_in_tx(
            store,
            &remapped_exclusions,
        )?;
    }

    let mut includes_post_commit_plan = None;
    if has_complete_scenario_snapshot {
        // Preserve device-local `target_preset_bindings` strictly for confirmed
        // first-connect clone preset ID remaps recorded by `clone_metadata_carry`
        // (`CODEX-W9-W1-20` + Repair-Delta #2), never transferring bindings by
        // display name on ordinary remote pulls where a preset was deleted and
        // recreated under the same name.
        let surviving_ids: HashSet<&str> = scenarios
            .iter()
            .map(|s| s.scenario_id.as_str())
            .collect();
        let preset_id_remaps: HashMap<String, String> = pending_clone_remaps
            .preset_id_remaps
            .iter()
            .filter(|(old_id, new_id)| {
                old_id != new_id && surviving_ids.contains(new_id.as_str())
            })
            .map(|(old_id, new_id)| (old_id.clone(), new_id.clone()))
            .collect();
        let remapped_bindings = if preset_id_remaps.is_empty() {
            Vec::new()
        } else {
            super::preset_bindings::capture_remapped_target_bindings_in_tx(
                store,
                &preset_id_remaps,
            )?
        };

        store.replace_scenarios_from_metadata(&scenarios)?;
        store.replace_scenario_memberships_from_metadata(&memberships)?;
        if !remapped_bindings.is_empty() {
            super::preset_bindings::restore_remapped_target_bindings_in_tx(
                store,
                &remapped_bindings,
            )?;
        }
        let valid_scenario_ids: HashSet<String> = scenarios
            .iter()
            .map(|scenario| scenario.scenario_id.clone())
            .collect();
        let plan = super::preset_composition::reindex_preset_includes_into_db_unlocked(
            store,
            &valid_scenario_ids,
            &edits.preset_include_ops,
            &edits.deleted_presets,
        )?;
        includes_post_commit_plan = Some(plan);
    }
    transaction.commit()?;
    if !pending_clone_remaps.is_empty() {
        super::clone_metadata_carry::consume_pending_clone_id_remaps(
            has_complete_scenario_snapshot,
        )?;
    }
    // Post-commit disk synchronization for deferred `preset_includes` replays
    // and preset deletion tombstones runs strictly AFTER SQLite commits and
    // BEFORE `DeferredEdits::settle` removes the tombstones (`AGY-W9-W1-4`, `CODEX-W9-W1-10`).
    if let Some(plan) = includes_post_commit_plan.as_ref() {
        super::preset_composition::flush_preset_includes_after_reindex_unlocked(plan)?;
    }
    // sm-2eo.7 R11: only the edits it read go, and before the markers do;
    // an edit it could not settle stays, and so do the markers. Settled as
    // they are kept now, with what the records written above hold of the
    // tag edits, which an edit kept for an unread record still needs (R15).
    let presets_read = (scenarios.as_slice(), memberships.as_slice());
    let presets_read = has_complete_scenario_snapshot.then_some(presets_read);
    DeferredEdits::read()
        .and_then(|kept| kept.settle(&unread, presets_read))
        .context("the edits kept while the reindex was put off cannot be settled")
}

/// The skills taken in from the old library that wait for their records,
/// each with its row: a record read moves none of them, nor gives another
/// skill one's folder (sm-2eo.7 R9, R14).
struct AwaitedRows<'a> {
    awaiting: &'a BTreeSet<String>,
    rows: Vec<&'a SkillRecord>,
}

impl<'a> AwaitedRows<'a> {
    fn of(
        awaiting: &'a BTreeSet<String>,
        existing_by_id: &'a HashMap<String, SkillRecord>,
    ) -> Self {
        let rows = existing_by_id.values().filter(|row| awaiting.contains(&row.id)).collect();
        Self { awaiting, rows }
    }

    /// An error where the record of `skill_id`, naming `folder`, would move
    /// one of them: it names one's folder for another skill, or another
    /// folder for one, a link to one offline included. Whose that folder is
    /// is the owner's to settle (sm-2eo.7 R14, R15).
    fn ensure_kept(&self, skill_id: &str, folder: &Path) -> Result<()> {
        let names_folder_of =
            |row: &SkillRecord| is_same_folder(folder, Path::new(&row.central_path));
        if !self.awaiting.contains(skill_id) {
            if self.rows.iter().any(|row| names_folder_of(row)) {
                bail!(
                    "the record of {skill_id} names the folder {} of a skill taken in from the old \
                     library",
                    folder.display()
                );
            }
            return Ok(());
        }
        let Some(row) = self.rows.iter().find(|row| row.id == skill_id) else {
            return Ok(());
        };
        if !names_folder_of(row) {
            bail!(
                "the record of {skill_id}, a skill taken in from the old library that waits for \
                 its record, names the folder {}, not {}; settle which is its",
                folder.display(),
                row.central_path
            );
        }
        Ok(())
    }
}

/// Write the record of each skill taken in from the old library that waits
/// for one, a snapshot being here now ([`write_missing_skill_records`]), and
/// forget those settled: else the reindex reads the snapshot without them,
/// and a skill's folder would wait for its record no more (sm-2eo.7 R13).
/// One that cannot be written waits for the next start, as before; an error
/// when which skills wait cannot be read (R14).
fn write_awaited_skill_records(store: &SkillStore) -> Result<()> {
    let awaiting: Vec<String> = central_repo::try_skills_awaiting_sync_records()?.into_iter().collect();
    if awaiting.is_empty() {
        return Ok(());
    }
    let settled = write_missing_skill_records_unlocked(store, &awaiting)
        .and_then(|settled| central_repo::awaited_sync_records_settled(&settled));
    if let Err(err) = settled {
        log::warn!(
            "reindex: the records of the skills taken in from the old library wait for the next \
             start ({err:#})"
        );
    }
    Ok(())
}

#[allow(dead_code)]
pub fn ensure_skill_metadata(store: &SkillStore, skill_id: &str) -> Result<()> {
    // Foreground wait: the CLI `tag` commands flush metadata here after a DB
    // write; they should ride out contention rather than fail fast.
    let _lock = RepoLock::acquire_foreground("write skill metadata")?;
    ensure_skill_metadata_unlocked(store, skill_id)
}

/// Write `skill_id`'s record whole, from the database, in the file it is
/// kept in, never to a second file beside it (sm-2eo.7 R11). While a reindex
/// is put off, only as [`Deferral::may_write_whole`] allows (R9): an edit of
/// a skill that has a record is laid over it by [`note_skill_edit_unlocked`]
/// (R10).
pub(crate) fn ensure_skill_metadata_unlocked(store: &SkillStore, skill_id: &str) -> Result<()> {
    let skill = store
        .get_skill_by_id(skill_id)?
        .ok_or_else(|| anyhow!("skill not found: {skill_id}"))?;
    match Deferral::now()? {
        None => write_schema()?,
        Some(deferral) if !deferral.may_write_whole(&skill)? => return Ok(()),
        Some(_) => {}
    }
    let file = skill_file(skill_id).with_context(|| {
        format!(
            "the record of {skill_id} is not written: the file named for it cannot be read, and \
             may be its record arriving"
        )
    })?;
    let tags = store.get_tags_map()?.remove(skill_id).unwrap_or_default();
    write_skill_record(&file, &skill_meta(&skill, &tags, Some(&file))?)
}

/// What the owner changed of one skill, as [`note_skill_edit_unlocked`]
/// keeps it.
#[derive(Clone, Copy)]
pub(crate) enum SkillEdit<'a> {
    /// Its source, as the owner chose it: its type, address, subpath or
    /// branch.
    Source,
    /// Its source, as an update fetched from `before`'s moved it on: it
    /// holds only for a record that still names that one, never over
    /// another device's change of it (sm-2eo.7 R11).
    FetchedUpdate { before: &'a SkillRecord },
    /// Its tags, set whole.
    Tags,
    /// The skill deleted.
    Deleted,
}

/// Write the metadata after the owner changed skill `skill_id` as `edit`
/// says, then note the edit ([`note_skill_edit_unlocked`]). A set of its
/// tags writes them only ([`write_tags_edit`]); any other edit rewrites the
/// metadata.
pub(crate) fn write_skill_edit_unlocked(
    store: &SkillStore,
    skill_id: &str,
    edit: SkillEdit<'_>,
) -> Result<()> {
    // Before the write, which makes the record (sm-2eo.7 R12).
    let on_its_way = record_on_its_way(skill_id);
    match tag_edit(store, skill_id, edit)? {
        Some(tag_edit) => write_tags_edit(store, skill_id, &tag_edit)?,
        None => write_all_from_db_unlocked(store)?,
    }
    note_skill_edit(store, skill_id, edit, on_its_way)
}

/// The edit of the tags `edit` of skill `skill_id` is: a set of them whole
/// as the database holds them. `None` for an edit of anything else.
fn tag_edit(store: &SkillStore, skill_id: &str, edit: SkillEdit<'_>) -> Result<Option<TagEdit>> {
    if !matches!(edit, SkillEdit::Tags) {
        return Ok(None);
    }
    let tags = sorted_tags(&store.get_tags_map()?.remove(skill_id).unwrap_or_default());
    Ok(Some(TagEdit::Set { skill_id: skill_id.to_string(), tags }))
}

/// Make `edit`, a set of skill `skill_id`'s tags, to the tags each record of
/// the skill there holds, that field alone: a record may hold what the
/// database has not read, another device's change of its source (sm-2eo.7
/// R14). Only a skill with none gets its record whole
/// ([`ensure_skill_metadata_unlocked`]). Nothing while a reindex is put
/// off, or edits are kept: the edit is noted then, and laid over each
/// record of the skill ([`note_skill_edit`]).
fn write_tags_edit(store: &SkillStore, skill_id: &str, edit: &TagEdit) -> Result<()> {
    if super::reindex_guard::is_reindex_deferred() || DeferredEdits::are_kept() {
        return Ok(());
    }
    let skills = metadata_dir().join("skills");
    let records = records_where(&skills, 1, |meta: &SkillMetaFile| meta.skill_id == skill_id);
    if records.is_empty() {
        return ensure_skill_metadata_unlocked(store, skill_id);
    }
    for (path, meta) in records {
        write_tags_edited(&path, meta, edit)?;
    }
    Ok(())
}

/// Make `edit` to the tags of `meta`, the skill record at `path`, and write
/// it back if that changed them.
fn write_tags_edited(path: &Path, meta: SkillMetaFile, edit: &TagEdit) -> Result<()> {
    let mut tags = meta.tags.clone();
    let record_path_key = (!meta.path_key.is_empty()).then_some(meta.path_key.as_str());
    edit.apply(&meta.skill_id, record_path_key, &mut tags);
    let tags = sorted_tags(&tags);
    if tags == meta.tags {
        return Ok(());
    }
    atomic_write_json(path, &SkillMetaFile { tags, ..meta })
}

/// A tag the owner changed on every skill, as [`write_tag_change_unlocked`]
/// writes it.
#[derive(Clone, Copy)]
pub(crate) enum TagChange<'a> {
    /// A tag renamed: kept as the rename it is, never as the tags it left
    /// (sm-2eo.7 R11).
    Renamed { from: &'a str, to: &'a str },
    /// A tag deleted.
    Deleted(&'a str),
}

impl TagChange<'_> {
    /// The change, as the deferred edits keep it.
    fn tag_edit(self) -> TagEdit {
        match self {
            Self::Renamed { from, to } => {
                TagEdit::Renamed { from: from.to_string(), to: to.to_string() }
            }
            Self::Deleted(tag) => TagEdit::Deleted { tag: tag.to_string() },
        }
    }
}

/// Write the metadata after the owner changed a tag on every skill as
/// `change` says, `affected` being the skills whose tags the database
/// changed. The change is made to the tags of every record there, that
/// field alone, whichever skill it is the record of: one may hold the tag
/// where the database does not, another device's not read yet, or one a
/// write that failed left, which a retry, with no skill left to change in
/// the database, writes still (sm-2eo.7 R16). A skill of `affected` with
/// no record gets its record whole ([`ensure_skill_metadata_unlocked`]).
/// While a reindex is put off, or edits are kept, the change is kept with
/// the deferred edits instead: it is laid over the records of `affected`
/// at once, and over every record the reindex reads (R10, R11).
pub(crate) fn write_tag_change_unlocked(
    store: &SkillStore,
    change: TagChange<'_>,
    affected: &[String],
) -> Result<()> {
    let edit = change.tag_edit();
    if super::reindex_guard::is_reindex_deferred() || DeferredEdits::are_kept() {
        let edits = DeferredEdits::keep(|edits| edits.note_tag_edit(edit))?;
        for skill_id in affected {
            lay_edits_on_records_of(skill_id, &edits)?;
        }
        return Ok(());
    }
    let skills = metadata_dir().join("skills");
    let records = records_where(&skills, 1, |_: &SkillMetaFile| true);
    for skill_id in affected {
        if !records.iter().any(|(_, meta)| &meta.skill_id == skill_id) {
            ensure_skill_metadata_unlocked(store, skill_id)?;
        }
    }
    for (path, meta) in records {
        write_tags_edited(&path, meta, &edit)?;
    }
    Ok(())
}

/// Whether portable tag metadata writes are currently deferred (reindex deferred
/// or deferred edits active).
pub(crate) fn is_tag_publish_deferred() -> bool {
    super::reindex_guard::is_reindex_deferred() || DeferredEdits::are_kept()
}

/// Opaque read-only snapshot of queued `DeferredEdits` for laying outstanding
/// edits onto existing portable skill records before advancing checkpoints
/// (`CODEX-W10-W1-3`).
pub(crate) struct DeferredEditsSnapshot(DeferredEdits);

impl DeferredEditsSnapshot {
    /// Read the current `DeferredEdits` file (failing closed if corrupt or from
    /// an unsupported schema version).
    pub(crate) fn read() -> Result<Self> {
        Ok(Self(DeferredEdits::read()?))
    }

    /// Fold all outstanding applicable `DeferredEdits` onto `meta` starting
    /// after `meta`'s existing tag checkpoint, matching [`lay_edits`] verbatim.
    pub(crate) fn lay_on_skill_meta(&self, meta: &SkillMetaFile) -> SkillMetaFile {
        let tags_held = self.0.tags_held_by(&meta.skill_id, &meta.tags);
        let mut laid = meta.clone();
        self.0.lay_on_skill(&mut laid, tags_held);
        laid
    }
}

/// Build a fresh `SkillMetaFile` from SQLite state for a skill with no existing
/// portable metadata file on disk (`CODEX-W10-W1-3`, `AGY-W10-W1-7`).
pub(crate) fn build_new_skill_meta(skill: &SkillRecord, tags: &[String]) -> Result<SkillMetaFile> {
    skill_meta(skill, tags, None)
}

/// Ensure `.skills-manager/schema.json` exists. Caller holds `RepoLock`.
pub(crate) fn ensure_schema_file_unlocked() -> Result<()> {
    write_schema()
}

/// Normalized portable `path_key` for `skill`, if its central path sits inside
/// the library skills directory (used to preserve per-skill deferred tag deltas
/// across first-connect ID remapping on the same folder, `CODEX-W10-W1-3`).
pub(crate) fn skill_path_key_for_skill(skill: &SkillRecord) -> Option<String> {
    relative_skill_path(&skill.central_path)
        .ok()
        .map(|rel| path_key(&rel))
}

/// One per-skill surgical tag delta queued in `DeferredEdits` during a deferred
/// tag facet migration (`CODEX-W10-W1-3`).
pub(crate) enum DeferredSkillTagDelta {
    Renamed {
        skill_id: String,
        path_key: Option<String>,
        from: String,
        to: String,
    },
    Deleted {
        skill_id: String,
        path_key: Option<String>,
        tag: String,
    },
}

/// Record a batch of per-skill surgical tag deltas into `DeferredEdits` in one
/// save (never broadening destructive drops or renames to unapproved skills that
/// arrive later, `CODEX-W10-W1-3`), and optionally record watermarks for local
/// portable files already updated in place.
pub(crate) fn note_deferred_skill_tag_deltas_unlocked(
    deltas: &[DeferredSkillTagDelta],
    held_records: &[(String, Vec<String>)],
) -> Result<()> {
    if deltas.is_empty() && held_records.is_empty() {
        return Ok(());
    }
    DeferredEdits::keep(|edits| {
        for delta in deltas {
            let tag_edit = match delta {
                DeferredSkillTagDelta::Renamed {
                    skill_id,
                    path_key,
                    from,
                    to,
                } => TagEdit::SkillRenamed {
                    skill_id: skill_id.clone(),
                    path_key: path_key.clone(),
                    from: from.clone(),
                    to: to.clone(),
                },
                DeferredSkillTagDelta::Deleted {
                    skill_id,
                    path_key,
                    tag,
                } => TagEdit::SkillDeleted {
                    skill_id: skill_id.clone(),
                    path_key: path_key.clone(),
                    tag: tag.clone(),
                },
            };
            edits.note_tag_edit(tag_edit);
        }
        for (skill_id, applied_tags) in held_records {
            edits.note_tags_held(skill_id.clone(), applied_tags.clone());
        }
    })?;
    Ok(())
}

/// Keep the owner's `edit` of skill `skill_id` while a reindex is put off,
/// after the metadata write that follows it: a record may then hold another
/// device's change not read yet, which the write leaves as it is, and the
/// next reindex would take the edit back. The edit is kept with the deferred
/// edits, which the reindex lays over what it reads, and is laid over each
/// record of the skill at once, field by field, in the file the record is
/// kept in. A deleted skill's record goes at the reindex (sm-2eo.7 R10).
/// Until a reindex has settled the edits kept before, a new one is kept
/// too, so it is never taken back by an older one (R11). So is a change of
/// its source while its record may be on its way: one arriving would give
/// the source back (R12).
pub(crate) fn note_skill_edit_unlocked(
    store: &SkillStore,
    skill_id: &str,
    edit: SkillEdit<'_>,
) -> Result<()> {
    note_skill_edit(store, skill_id, edit, record_on_its_way(skill_id))
}

/// Write skill `skill_id`'s source, as the database holds it, over each
/// record of the skill there, that field alone: a record may hold what the
/// database has not read, another device's tags, which a whole write would
/// take back (sm-2eo.7 R13). With none there to read, as while the whole
/// snapshot is away, and while edits are kept, the source is kept with the
/// deferred edits too, for the reindex to lay over the record it reads.
pub(crate) fn write_source_edit_unlocked(store: &SkillStore, skill_id: &str) -> Result<()> {
    let skills = metadata_dir().join("skills");
    let records = records_where(&skills, 1, |meta: &SkillMetaFile| meta.skill_id == skill_id);
    let keeps_edits = super::reindex_guard::is_reindex_deferred() || DeferredEdits::are_kept();
    if records.is_empty() || keeps_edits {
        // Kept as for a record on its way.
        return note_skill_edit(store, skill_id, SkillEdit::Source, true);
    }
    let skill = store
        .get_skill_by_id(skill_id)?
        .ok_or_else(|| anyhow!("skill not found: {skill_id}"))?;
    let source = source_meta(&skill);
    for (path, meta) in records {
        atomic_write_json(&path, &SkillMetaFile { source: source.clone(), ..meta })?;
    }
    Ok(())
}

/// [`note_skill_edit_unlocked`], `on_its_way` saying whether the record of
/// `skill_id` was on its way when the owner changed it.
fn note_skill_edit(
    store: &SkillStore,
    skill_id: &str,
    edit: SkillEdit<'_>,
    on_its_way: bool,
) -> Result<()> {
    let source_on_its_way = on_its_way && matches!(edit, SkillEdit::Source);
    let keeps_edits = super::reindex_guard::is_reindex_deferred() || DeferredEdits::are_kept();
    if !keeps_edits && !source_on_its_way {
        return Ok(());
    }
    let skill_source = || -> Result<SourceMeta> {
        let skill = store
            .get_skill_by_id(skill_id)?
            .ok_or_else(|| anyhow!("skill not found: {skill_id}"))?;
        Ok(source_meta(&skill))
    };
    let edits = match edit {
        SkillEdit::Source => {
            let source = skill_source()?;
            DeferredEdits::keep(|edits| edits.note_source(skill_id, source))?
        }
        SkillEdit::FetchedUpdate { before } => {
            let (from, to) = (source_meta(before), skill_source()?);
            if from == to {
                return Ok(());
            }
            let update = FetchedUpdate { accepted_from: vec![from], to };
            DeferredEdits::keep(|edits| edits.note_fetched_update(skill_id, update))?
        }
        SkillEdit::Tags => {
            let tags = sorted_tags(&store.get_tags_map()?.remove(skill_id).unwrap_or_default());
            let set = TagEdit::Set { skill_id: skill_id.to_string(), tags };
            DeferredEdits::keep(|edits| edits.note_tag_edit(set))?
        }
        SkillEdit::Deleted => {
            DeferredEdits::keep(|edits| edits.note_skill_deleted(skill_id))?;
            return Ok(());
        }
    };
    lay_edits_on_records_of(skill_id, &edits)
}

/// Lay the deferred `edits` over each record of skill `skill_id` there, in
/// the file it is kept in. A record that cannot be read is left to the
/// reindex, which lays them over it once it can read it.
fn lay_edits_on_records_of(skill_id: &str, edits: &DeferredEdits) -> Result<()> {
    let Ok(entries) = fs::read_dir(metadata_dir().join("skills")) else {
        return Ok(());
    };
    let mut laid = Vec::new();
    for path in entries.flatten().map(|entry| entry.path()) {
        if !is_json(&path) {
            continue;
        }
        match read_record::<SkillMetaFile>(&path) {
            Ok(Some(meta)) if meta.skill_id == skill_id => laid.push(lay_edits(path, meta, edits)),
            Ok(_) => {}
            Err(err) => log::warn!(
                "metadata write: {err:#}; the reindex lays the edit of {skill_id} over it"
            ),
        }
    }
    write_laid_records(&laid)
}

/// Whether the record of `skill_id` may be on its way: a sync snapshot is
/// here, or arriving, without it in any file.
fn record_on_its_way(skill_id: &str) -> bool {
    if !snapshot_here_or_arriving() {
        return false;
    }
    let held = skill_file(skill_id)
        .and_then(|file| read_record::<SkillMetaFile>(&file).ok().flatten());
    !held.is_some_and(|meta| meta.skill_id == skill_id)
}

/// The source type the synced record of `skill_id` declares: what the next
/// reindex gives the skill. `None` when there is no metadata to reindex, or
/// no record of the skill in it, in whatever file it is kept (sm-2eo.7 R10).
pub(crate) fn recorded_source_type(skill_id: &str) -> Result<Option<String>> {
    if !metadata_exists() {
        return Ok(None);
    }
    let records = read_json_files_named::<SkillMetaFile>(metadata_dir().join("skills"))?;
    let record = records.into_iter().find(|(_, meta)| meta.skill_id == skill_id);
    Ok(record.map(|(_, meta)| meta.source.source_type))
}

pub fn cleanup_temporary_files() -> Result<()> {
    let root = metadata_dir();
    if !root.exists() {
        return Ok(());
    }
    for entry in WalkDir::new(root).into_iter().flatten() {
        if entry.file_type().is_file() {
            let name = entry.file_name().to_string_lossy();
            if name.contains(".tmp.") {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
    Ok(())
}

fn write_schema() -> Result<()> {
    let schema = SchemaFile {
        schema_version: SCHEMA_VERSION,
        app_min_version: APP_MIN_VERSION.to_string(),
        created_by: "skills-manager".to_string(),
    };
    atomic_write_json(&metadata_dir().join("schema.json"), &schema)
}

fn ensure_metadata_dirs() -> Result<()> {
    fs::create_dir_all(metadata_dir().join("skills"))?;
    fs::create_dir_all(metadata_dir().join("scenarios"))?;
    fs::create_dir_all(metadata_dir().join("scenario-skills"))?;
    Ok(())
}

// Scenario files are only ever written together with all of their
// memberships (write_scenario_records_from_db), so scenarios/ alone marks a
// complete snapshot. scenario-skills/ cannot be required: Git drops it once
// the last membership in the library is removed (#553).
fn metadata_has_complete_scenario_snapshot() -> bool {
    metadata_dir().join("schema.json").is_file() && metadata_dir().join("scenarios").is_dir()
}

/// Whether a metadata write replaces a record already there.
#[derive(Clone, Copy, PartialEq)]
enum Rewrite {
    Allowed,
    KeepExisting,
}

impl Rewrite {
    /// Whether a record may be written to `file`, the one it is kept in or,
    /// kept in none, would be: `held` says whether one is (sm-2eo.7 R11).
    fn may_write(self, file: &Path, held: bool) -> bool {
        self == Rewrite::Allowed || !(held || file.exists())
    }
}

pub(crate) fn skill_record_path(id: &str) -> PathBuf {
    metadata_dir().join("skills").join(format!("{id}.json"))
}

/// Write the record of each skill the database has, from it, each in the
/// file it is kept in (sm-2eo.7 R12), as `rewrite` allows (R13). A skill the
/// `kept` edits change has none made while records are kept: its own may be
/// on its way, and one made here would be read in its place, the edit
/// settled with it (R14), nor has one whose file named for it could not be
/// read: that may be its record arriving (R16). Returns the file of each
/// skill's record, that of a skill still outside the skills folder as it
/// is, and the files it could not read (R15).
fn write_skill_records_from_db(
    store: &SkillStore,
    rewrite: Rewrite,
    kept_edits: &DeferredEdits,
) -> Result<WrittenRecords<String>> {
    let key_of = |meta: SkillMetaFile| meta.skill_id;
    let mut files = RecordFiles::read(&metadata_dir().join("skills"), 1, key_of);
    let mut tags = store.get_tags_map()?;
    let mut kept = HashMap::new();
    let mut written = Vec::new();
    for skill in store.get_all_skills()? {
        if is_outside_skills_root(&skill.central_path) {
            if let Some(path) = files.kept_in.get(&skill.id) {
                kept.insert(skill.id.clone(), path.clone());
            }
            continue;
        }
        let held = files.holds(&skill.id);
        let Some(path) = files.file_for(skill.id.clone(), skill_record_path(&skill.id)) else {
            continue;
        };
        let waits_for_its_own = rewrite == Rewrite::KeepExisting && kept_edits.edits_skill(&skill.id);
        if rewrite.may_write(&path, held) && !waits_for_its_own {
            let meta =
                skill_meta(&skill, &tags.remove(&skill.id).unwrap_or_default(), Some(&path))?;
            written.push((path.clone(), meta));
        }
        kept.insert(skill.id, path);
    }
    note_tags_applied(written.iter().map(|(_, meta)| meta))?;
    for (path, meta) in &written {
        atomic_write_json(path, meta)?;
    }
    Ok(files.written(kept))
}

/// The files a full write keeps records in, by the key of each record, and
/// the names ([`name_key`]) of those whose record it could not read: one
/// may be a record still arriving, and is none of the write's to remove,
/// whatever it holds by the time the stale records go (sm-2eo.7 R15).
struct WrittenRecords<K> {
    kept_in: HashMap<K, PathBuf>,
    unreadable: HashSet<String>,
}

/// What a metadata write may add while a reindex is put off. A record may
/// hold what the database has not read yet, an edit included: none is
/// replaced or deleted, no snapshot is completed or made beside part of one,
/// and no skill gets a record while it waits for its own, or while another
/// skill's record names its folder or is kept in its file (sm-2eo.7 R8, R9).
struct Deferral {
    /// No metadata is there and the old library is all in: the write may make
    /// the whole snapshot, as one would without a reindex put off.
    fresh: bool,
    /// The skill records there, while skill records may be added: the skills
    /// snapshot is whole, or `fresh`, and each record in it can be read.
    skill_records: Option<SkillRecords>,
    /// Preset records may be added: the presets snapshot is whole, or `fresh`.
    presets_open: bool,
    /// See [`central_repo::try_skills_awaiting_sync_records`].
    awaiting: BTreeSet<String>,
}

impl Deferral {
    /// The deferral in force; `None` while no reindex is put off. An error
    /// when which skills wait for their records cannot be read (sm-2eo.7
    /// R14).
    fn now() -> Result<Option<Self>> {
        if !super::reindex_guard::is_reindex_deferred() {
            return Ok(None);
        }
        let fresh = !metadata_exists() && !central_repo::legacy_adoption_unfinished();
        let skill_records = match fresh || has_complete_skill_snapshot() {
            true => SkillRecords::read()
                .map_err(|err| log::warn!("metadata write: a skill record cannot be read: {err:#}"))
                .ok(),
            false => None,
        };
        Ok(Some(Self {
            fresh,
            skill_records,
            presets_open: fresh || metadata_has_complete_scenario_snapshot(),
            awaiting: central_repo::try_skills_awaiting_sync_records()?,
        }))
    }

    /// The path key of `skill`'s folder; `None` while it waits for its own
    /// record, or its folder is not in the skills folder.
    fn key_of(&self, skill: &SkillRecord) -> Option<String> {
        if self.awaiting.contains(&skill.id) {
            return None;
        }
        relative_skill_path(&skill.central_path).ok().map(|path| path_key(&path))
    }

    /// Whether the record of `skill` is written whole now: only where it has
    /// none. Not while there is no snapshot, which one record would make,
    /// nor while it waits for its record, which is written from the database
    /// once it may be, nor over its record, which may hold what the database
    /// has not read (sm-2eo.7 R10), nor while an edit of it alone is kept:
    /// its own record may be on its way (R15). An error where it would
    /// complete part of a snapshot, while a record cannot be read, or where
    /// another skill's record names its folder or is kept in its file.
    fn may_write_whole(&self, skill: &SkillRecord) -> Result<bool> {
        if !metadata_exists() || self.awaiting.contains(&skill.id) {
            return Ok(false);
        }
        ensure_complete_skill_snapshot()?;
        let records = self.skill_records.as_ref().with_context(|| {
            format!("the record of {} is not written while a record cannot be read", skill.id)
        })?;
        let path = relative_skill_path(&skill.central_path)?;
        match records.standing(&skill.id, &path_key(&path))? {
            RecordStanding::RecordedAt(_) => Ok(false),
            RecordStanding::Unrecorded => Ok(!DeferredEdits::read()?.edits_skill(&skill.id)),
            RecordStanding::Claimed { by } => bail!(
                "the record of {} is not written: the record of {by} names its folder {path}, \
                 or is kept in its file; settle whose it is",
                skill.id
            ),
            RecordStanding::RecordedElsewhere { path: kept } => bail!(
                "the record of {} is not written: it names the folder {kept}, not {path}, and \
                 the database has not read it yet",
                skill.id
            ),
        }
    }
}

/// [`write_all_from_db_unlocked`] while a reindex is put off: only what
/// `deferral` allows. A skill an edit of which alone is kept gets no record:
/// its own may be on its way, and one made here would be read in its place,
/// the edit settled with it (sm-2eo.7 R15).
fn write_while_deferred(store: &SkillStore, mut deferral: Deferral) -> Result<()> {
    let kept_edits = DeferredEdits::read()?;
    if deferral.fresh {
        ensure_metadata_dirs()?;
        write_schema()?;
    }
    if let Some(mut records) = deferral.skill_records.take() {
        let mut tags = store.get_tags_map()?;
        for skill in store.get_all_skills()? {
            let Some(key) = deferral.key_of(&skill) else {
                continue;
            };
            if kept_edits.edits_skill(&skill.id) {
                continue;
            }
            if !matches!(records.standing(&skill.id, &key)?, RecordStanding::Unrecorded) {
                continue;
            }
            let file = skill_record_path(&skill.id);
            let meta = skill_meta(&skill, &tags.remove(&skill.id).unwrap_or_default(), Some(&file))?;
            write_skill_record(&file, &meta)?;
            records.add(meta);
        }
    }
    if deferral.presets_open {
        write_scenario_records_from_db(store, Rewrite::KeepExisting, &kept_edits)?;
    }
    Ok(())
}

/// The skill records of the snapshot, each with the path of its file.
struct SkillRecords(Vec<(PathBuf, SkillMetaFile)>);

/// Where a skill stands among the [`SkillRecords`].
enum RecordStanding {
    /// Its record names its folder, in the file at the path, which need not
    /// be named for it: a change is written there, never to a second file
    /// (sm-2eo.7 R10).
    RecordedAt(PathBuf),
    /// No record is its, names its folder or is kept in its file.
    Unrecorded,
    /// Another skill's record names its folder or is kept in its file: whose
    /// it is is the owner's to settle.
    Claimed { by: String },
    /// Its record names another folder.
    RecordedElsewhere { path: String },
}

impl SkillRecords {
    /// Every record of the snapshot, each read whole: one that cannot be is
    /// an error.
    fn read() -> Result<Self> {
        read_json_files_named(metadata_dir().join("skills")).map(Self)
    }

    /// Where skill `id`, whose folder has `key`, stands: by what each record
    /// holds, never by the name of its file alone. Its file is the one the
    /// file system opens for its name: where names differ only by case on
    /// it, `FOO.json` is `foo.json` (sm-2eo.7 R10), and `FOO.JSON` too, whose
    /// record of it counts, as it is, with the folder it names (R11).
    fn standing(&self, id: &str, key: &str) -> Result<RecordStanding> {
        let named = skill_record_path(id);
        let in_its_file = read_record::<SkillMetaFile>(&named)?;
        let claim = self
            .0
            .iter()
            .map(|(_, meta)| meta)
            .find(|meta| meta.skill_id != id && path_key(&meta.path) == key);
        if let Some(meta) = in_its_file.iter().find(|meta| meta.skill_id != id).or(claim) {
            return Ok(RecordStanding::Claimed {
                by: meta.skill_id.clone(),
            });
        }
        let listed = self.0.iter().find(|(_, meta)| meta.skill_id == id);
        let recorded = listed.map(|(file, meta)| (file.clone(), meta));
        let standing = match recorded.or(in_its_file.as_ref().map(|meta| (named, meta))) {
            Some((file, meta)) if path_key(&meta.path) == key => RecordStanding::RecordedAt(file),
            Some((_, meta)) => RecordStanding::RecordedElsewhere {
                path: meta.path.clone(),
            },
            None => RecordStanding::Unrecorded,
        };
        Ok(standing)
    }

    /// Count `meta` among them, once written to its skill's file.
    fn add(&mut self, meta: SkillMetaFile) {
        self.0.push((skill_record_path(&meta.skill_id), meta));
    }
}

/// Write the record of each skill of `ids` that has none: one taken in from
/// the old library (sm-2eo.7), which the next reindex would otherwise take
/// as deleted on another device. Returns the ids settled: written, or
/// needing none, as a skill gone, or one whose record names its folder (the
/// sync's, kept as it is). None while there is no sync metadata at all: a
/// snapshot that arrives later without their records would take them for
/// deleted (sm-2eo.7 R12). Nor while its folder is there with none of the
/// snapshot in it yet: a sync delivering the snapshot made it, and one
/// released then would be deleted once the snapshot arrives without its
/// record (sm-2eo.7 R11). While the skills snapshot is only part synced,
/// every one waits: a record written then would complete it, and once a
/// sync completes it, the next start writes them. A skill still outside the
/// skills folder waits to move in. So does one whose folder, or file,
/// another skill's record claims, or whose record names another folder, and
/// every one while a record cannot be read: the owner settles which is
/// whose, and a startup error says so (sm-2eo.7 R8, R9). A record a skill
/// settles on gets the owner's deferred edits of it (R10); one the owner
/// edited while it had none waits for its own (R16).
pub(crate) fn write_missing_skill_records(
    store: &SkillStore,
    ids: &[String],
) -> Result<Vec<String>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let _lock = RepoLock::acquire_foreground("write sync metadata")?;
    write_missing_skill_records_unlocked(store, ids)
}

/// [`write_missing_skill_records`], with the repo lock held.
fn write_missing_skill_records_unlocked(store: &SkillStore, ids: &[String]) -> Result<Vec<String>> {
    if !metadata_exists() && snapshot_arriving() {
        central_repo::record_startup_error(format!(
            "sync metadata: the records of the skills taken in from the old library wait for \
             the sync metadata: {} is there with none of it yet. Once a sync brings it, the next \
             start writes them; if none is on its way, move that folder aside and start again",
            metadata_dir().display()
        ));
        return Ok(Vec::new());
    }
    if !metadata_exists() {
        return skills_gone(store, ids);
    }
    if !has_complete_skill_snapshot() {
        return Ok(Vec::new());
    }
    let read = SkillRecords::read().and_then(|records| Ok((records, DeferredEdits::read()?)));
    let (mut records, edits) = match read {
        Ok(read) => read,
        Err(err) => {
            central_repo::record_startup_error(format!(
                "sync metadata: the records of the skills taken in from the old library are not \
                 written while another record, or the edits kept while the reindex is put \
                 off, cannot be read ({err:#})"
            ));
            return Ok(Vec::new());
        }
    };
    let mut tags = store.get_tags_map()?;
    let mut settled = Vec::new();
    for id in ids {
        let Some(skill) = store.get_skill_by_id(id)? else {
            settled.push(id.clone());
            continue;
        };
        // Nor while its folder is away: a record written now would be read
        // without it, and the skill taken for deleted (sm-2eo.7 R14).
        if is_outside_skills_root(&skill.central_path)
            || !skill_metadata::is_valid_skill_dir(Path::new(&skill.central_path))
        {
            continue;
        }
        let path = match relative_skill_path(&skill.central_path) {
            Ok(path) => path,
            Err(err) => {
                central_repo::record_startup_error(format!(
                    "sync metadata: the record of {id} is not written ({err:#})"
                ));
                continue;
            }
        };
        match records.standing(id, &path_key(&path))? {
            RecordStanding::RecordedAt(file) => {
                if let Some(meta) = read_record::<SkillMetaFile>(&file)? {
                    write_laid_records(&[lay_edits(file, meta, &edits)])?;
                }
                settled.push(id.clone());
            }
            // Nor one the owner edited while it waited: the record written
            // would be read as the one on its way, and the edit settled
            // before that arrives. It waits for that record (sm-2eo.7 R16).
            RecordStanding::Unrecorded if edits.edits_skill(id) => {}
            RecordStanding::Unrecorded => {
                let file = skill_record_path(id);
                let meta = skill_meta(&skill, &tags.remove(id).unwrap_or_default(), Some(&file))?;
                write_skill_record(&file, &meta)?;
                records.add(meta);
                settled.push(id.clone());
            }
            RecordStanding::Claimed { by } => central_repo::record_startup_error(format!(
                "sync metadata: the record of {id}, taken in from the old library, is not \
                 written: the record of {by} names its folder {path}, or is kept in its file; \
                 settle whose it is"
            )),
            RecordStanding::RecordedElsewhere { path: kept } => {
                central_repo::record_startup_error(format!(
                    "sync metadata: the record of {id}, taken in from the old library, names the \
                     folder {kept}, not {path}; settle which is its"
                ))
            }
        }
    }
    Ok(settled)
}

/// Of `ids`, the skills the database no longer has.
fn skills_gone(store: &SkillStore, ids: &[String]) -> Result<Vec<String>> {
    let mut gone = Vec::new();
    for id in ids {
        if store.get_skill_by_id(id)?.is_none() {
            gone.push(id.clone());
        }
    }
    Ok(gone)
}

/// Whether a sync snapshot is here, part of one included, or on its way
/// ([`snapshot_arriving`]).
pub(crate) fn snapshot_here_or_arriving() -> bool {
    metadata_exists() || snapshot_arriving()
}

/// Whether the metadata folder is there while none of the snapshot is: a
/// sync delivering it makes the folder before its files. Not when it holds
/// this device's own files alone (`fork-*`), which are no part of it.
fn snapshot_arriving() -> bool {
    let Ok(entries) = fs::read_dir(metadata_dir()) else {
        return false;
    };
    let names: Vec<_> = entries.flatten().map(|entry| entry.file_name()).collect();
    let is_own = |name: &std::ffi::OsString| name.to_string_lossy().starts_with("fork-");
    names.is_empty() || !names.iter().all(is_own)
}

/// The files a full write wrote the preset records to: by preset id, and
/// by preset and skill id for the members.
struct PresetFiles {
    presets: WrittenRecords<String>,
    members: WrittenRecords<(String, String)>,
}

/// Write the record of each preset the database has, and of each of its
/// members, from it, each in the file it is kept in, as `rewrite` allows
/// (sm-2eo.7 R11, R12). While records are kept, a member with none whose
/// agent toggles the `kept_edits` change gets none, unless the owner added
/// it: its own may be on its way, with another device's toggles, and one
/// made here would be read in its place (R14, R15), and none is made beside
/// a file named for it that could not be read (R16). Returns the files
/// written, and those it could not read.
fn write_scenario_records_from_db(
    store: &SkillStore,
    rewrite: Rewrite,
    kept_edits: &DeferredEdits,
) -> Result<PresetFiles> {
    let preset_key = |meta: ScenarioMetaFile| meta.scenario_id;
    let mut preset_files = RecordFiles::read(&metadata_dir().join("scenarios"), 1, preset_key);
    let members_root = metadata_dir().join("scenario-skills");
    let mut member_files = RecordFiles::read(&members_root, 2, member_key);
    let (mut presets_written, mut members_written) = (HashMap::new(), HashMap::new());
    for scenario in store.get_all_scenarios()? {
        let held = preset_files.holds(&scenario.id);
        let named = scenario_record_path(&scenario.id);
        let path = preset_files.file_for(scenario.id.clone(), named);
        if let Some(path) = path.filter(|path| rewrite.may_write(path, held)) {
            atomic_write_json(&path, &scenario_meta(&scenario))?;
            presets_written.insert(scenario.id.clone(), path);
        }
        for member in member_records(store, &scenario.id)? {
            let key = (member.scenario_id.clone(), member.skill_id.clone());
            let held = member_files.holds(&key);
            let named = membership_record_path(&member.scenario_id, &member.skill_id);
            let Some(path) = member_files.file_for(key.clone(), named) else {
                continue;
            };
            let waits_for_its_own = rewrite == Rewrite::KeepExisting
                && kept_edits.awaits_member_record(&member.scenario_id, &member.skill_id);
            if rewrite.may_write(&path, held) && !waits_for_its_own {
                atomic_write_json(&path, &member)?;
                members_written.insert(key, path);
            }
        }
    }
    Ok(PresetFiles {
        presets: preset_files.written(presets_written),
        members: member_files.written(members_written),
    })
}

/// The records of the members of preset `scenario_id`, in their order, as
/// the database holds them.
fn member_records(store: &SkillStore, scenario_id: &str) -> Result<Vec<ScenarioSkillMetaFile>> {
    let skill_ids = store.get_skill_ids_for_scenario(scenario_id)?;
    let mut members = Vec::with_capacity(skill_ids.len());
    for (index, skill_id) in skill_ids.into_iter().enumerate() {
        let tools = store
            .get_scenario_skill_tool_toggles(scenario_id, &skill_id)?
            .into_iter()
            .map(|toggle| (toggle.tool, toggle.enabled))
            .collect();
        members.push(ScenarioSkillMetaFile {
            schema_version: SCHEMA_VERSION,
            scenario_id: scenario_id.to_string(),
            skill_id,
            sort_order: index as i32,
            tools,
        });
    }
    Ok(members)
}

/// Remove each record file a full write left alone, by the record it
/// holds, however its name is spelled: one of a skill, preset or member the
/// database no longer has, or a second file of one kept in another, as
/// `skills` and `presets` give them (sm-2eo.7 R12). With no `skills`, the
/// skill records stay (R13), and with no `presets`, the preset records. A
/// file whose record cannot be read stays: it may be one still arriving
/// (R14), and so does one the write could not read, though it can be read
/// now (R15). A members' folder left empty goes.
fn remove_stale_records(
    skills: Option<&WrittenRecords<String>>,
    presets: Option<&PresetFiles>,
) -> Result<()> {
    if let Some(skills) = skills {
        let skill_key = |meta: SkillMetaFile| meta.skill_id;
        remove_unkept_records(&metadata_dir().join("skills"), 1, skills, skill_key)?;
    }
    let Some(presets) = presets else {
        return Ok(());
    };
    let scenarios = metadata_dir().join("scenarios");
    let preset_key = |meta: ScenarioMetaFile| meta.scenario_id;
    remove_unkept_records(&scenarios, 1, &presets.presets, preset_key)?;
    let members_root = metadata_dir().join("scenario-skills");
    remove_unkept_records(&members_root, 2, &presets.members, member_key)?;
    let Ok(folders) = fs::read_dir(&members_root) else {
        return Ok(());
    };
    for folder in folders.flatten().filter(|entry| entry.path().is_dir()) {
        let _ = fs::remove_dir(folder.path());
    }
    Ok(())
}

/// Remove each JSON file `depth` below `dir` but the one `kept` keeps the
/// record it holds in, by `key_of`. One whose record cannot be read is left
/// as it is (sm-2eo.7 R14), and so is one the write could not read (R15).
fn remove_unkept_records<T: for<'de> Deserialize<'de>, K: Eq + Hash>(
    dir: &Path,
    depth: usize,
    kept: &WrittenRecords<K>,
    key_of: impl Fn(T) -> K,
) -> Result<()> {
    for entry in WalkDir::new(dir).min_depth(depth).max_depth(depth) {
        let entry = entry?;
        let path = entry.path();
        if !entry.file_type().is_file() || !is_json(path) {
            continue;
        }
        if kept.unreadable.contains(&name_key(path)) {
            continue;
        }
        let Ok(Some(record)) = read_record::<T>(path) else {
            continue;
        };
        let kept_in = kept.kept_in.get(&key_of(record));
        let is_kept = kept_in.is_some_and(|file| name_key(file) == name_key(path));
        if !is_kept {
            remove_if_there(path)?;
        }
    }
    Ok(())
}

/// `record`, as `meta` describes it, with the source facts only this device
/// knows: a local skill's source folder, the resolved URL, the revisions, the
/// update status and the last check. They carry over from `previous`, this
/// device's row before the reindex, only while the skill keeps its source:
/// its type, address, subpath and branch. What was resolved from another
/// address is not this one's (sm-2eo.7 R12). A skill made local on another
/// device (sm-2eo.4) must not take back the URL it left; it is `local_only`,
/// as keeping a skill as local leaves it.
pub(crate) fn with_device_source(
    record: SkillRecord,
    meta: &SkillMetaFile,
    previous: Option<&SkillRecord>,
) -> SkillRecord {
    let kept = previous.filter(|previous| source_meta(previous) == meta.source);
    let is_local = matches!(meta.source.source_type.as_str(), "import" | "local");
    let update_status = match (kept, previous) {
        (Some(kept), _) => kept.update_status.clone(),
        (None, Some(_)) if is_local => "local_only".to_string(),
        (None, Some(_)) => "unknown".to_string(),
        (None, None) => record.update_status.clone(),
    };
    SkillRecord {
        source_ref: if is_local {
            kept.and_then(|s| s.source_ref.clone())
        } else {
            meta.source.ref_.clone()
        },
        source_ref_resolved: kept.and_then(|s| s.source_ref_resolved.clone()),
        source_revision: kept.and_then(|s| s.source_revision.clone()),
        remote_revision: kept.and_then(|s| s.remote_revision.clone()),
        update_status,
        last_checked_at: kept.and_then(|s| s.last_checked_at),
        last_check_error: kept.and_then(|s| s.last_check_error.clone()),
        ..record
    }
}

/// The record of `skill`, with `tags`, to be written over the one at
/// `existing_record` (if any).
fn skill_meta(
    skill: &SkillRecord,
    tags: &[String],
    existing_record: Option<&Path>,
) -> Result<SkillMetaFile> {
    let path = relative_skill_path(&skill.central_path)?;
    let meta = SkillMetaFile {
        schema_version: SCHEMA_VERSION,
        skill_id: skill.id.clone(),
        name: name_to_record(skill, existing_record),
        path_key: path_key(&path),
        path,
        enabled: skill.enabled,
        tags: sorted_tags(tags),
        source: source_meta(skill),
    };
    Ok(meta)
}

/// The name `skill`'s record keeps: its own, only where a reindex would not
/// infer it from the folder. An ordinary skill's record stays the bytes it
/// was, which a three-way backup merge would otherwise take for an edit, and
/// a remote deletion of it for a conflict (9d54a1c, sm-vy4).
///
/// What the folder would say is known only once its SKILL.md is read
/// (sm-1pg.3 A2), and it is read once: the name compared is the one in the
/// bytes read. While the folder or its SKILL.md cannot be read (an unmounted
/// drive, a link leading nowhere, a SKILL.md that is a link), the record
/// keeps the name, so that a reindex once SKILL.md is back does not take
/// the name it gives. Without a SKILL.md, a name that is the folder's is
/// kept only where the record at `existing_record` keeps it already.
fn name_to_record(skill: &SkillRecord, existing_record: Option<&Path>) -> Option<String> {
    if skill.name.trim().is_empty() {
        return None;
    }
    let dir = Path::new(&skill.central_path);
    let is_custom = match read_skill_md_name(dir) {
        SkillMdName::Read(parsed) => skill.name != name_from_folder(dir, parsed),
        SkillMdName::Unreadable => true,
        SkillMdName::Missing => {
            skill.name != name_from_folder(dir, None)
                || existing_record
                    .and_then(|file| read_record::<SkillMetaFile>(file).ok().flatten())
                    .is_some_and(|record| record.installed_name() == Some(skill.name.as_str()))
        }
    };
    is_custom.then(|| skill.name.clone())
}

/// What the SKILL.md of a skill folder says of its name now.
enum SkillMdName {
    /// The name the file read gives, if any.
    Read(Option<String>),
    /// The folder is readable and holds no SKILL.md.
    Missing,
    /// The folder, or its SKILL.md, cannot be read as the parser reads it.
    Unreadable,
}

/// Reads the name in `dir`'s SKILL.md once, choosing the file as
/// [`skill_metadata::parse_skill_md`] does: `SKILL.md`, else `skill.md`, as
/// a regular file listed in the folder. A marker that is a link or a folder,
/// or a folder whose listing cannot be read whole, is unreadable rather
/// than skipped: the parser would skip it, and a reindex take the name from
/// elsewhere.
fn read_skill_md_name(dir: &Path) -> SkillMdName {
    let Ok(entries) = fs::read_dir(dir) else {
        return SkillMdName::Unreadable;
    };
    let (mut upper, mut lower) = (None, None);
    for entry in entries {
        let Ok(entry) = entry else {
            return SkillMdName::Unreadable;
        };
        let Ok(file_type) = entry.file_type() else {
            return SkillMdName::Unreadable;
        };
        let slot = match entry.file_name().to_str() {
            Some("SKILL.md") => &mut upper,
            Some("skill.md") => &mut lower,
            _ => continue,
        };
        if !file_type.is_file() {
            return SkillMdName::Unreadable;
        }
        *slot = Some(entry.path());
    }
    let Some(marker) = upper.or(lower) else {
        return SkillMdName::Missing;
    };
    match fs::read_to_string(marker) {
        Ok(text) => SkillMdName::Read(skill_metadata::parse_frontmatter(&text).name),
        Err(_) => SkillMdName::Unreadable,
    }
}

/// The source of `skill`, as its record holds it: a local skill's folder is
/// this device's, and no record names it.
fn source_meta(skill: &SkillRecord) -> SourceMeta {
    let ref_ = match skill.source_type.as_str() {
        "import" | "local" => None,
        _ => skill.source_ref.clone(),
    };
    SourceMeta {
        source_type: skill.source_type.clone(),
        ref_,
        subpath: skill.source_subpath.clone(),
        branch: skill.source_branch.clone(),
    }
}

fn scenario_record_path(id: &str) -> PathBuf {
    metadata_dir().join("scenarios").join(format!("{id}.json"))
}

fn membership_record_path(scenario_id: &str, skill_id: &str) -> PathBuf {
    metadata_dir()
        .join("scenario-skills")
        .join(scenario_id)
        .join(format!("{skill_id}.json"))
}

/// The record of preset `scenario`.
fn scenario_meta(scenario: &ScenarioRecord) -> ScenarioMetaFile {
    ScenarioMetaFile {
        schema_version: SCHEMA_VERSION,
        scenario_id: scenario.id.clone(),
        name: scenario.name.clone(),
        description: scenario.description.clone(),
        icon: scenario.icon.clone(),
        sort_order: scenario.sort_order,
    }
}

/// The skill records, with the owner's deferred `edits` laid over them and
/// written back, and without those of the skills they deleted, whose files
/// go (sm-2eo.7 R10). What they hold of the tag edits is kept before any
/// other record is read: a reindex that fails reading another lays none of
/// them over these again (R13).
fn read_skill_files_with_edits(edits: &DeferredEdits) -> Result<Vec<SkillMetaFile>> {
    let mut laid = Vec::new();
    for (path, meta) in read_json_files_named::<SkillMetaFile>(metadata_dir().join("skills"))? {
        if edits.deleted_skills.contains(&meta.skill_id) {
            remove_if_there(&path)?;
        } else {
            laid.push(lay_edits(path, meta, edits));
        }
    }
    write_laid_records(&laid)?;
    Ok(laid.into_iter().map(|record| record.meta).collect())
}

/// A skill record with the owner's deferred edits laid over it, and the
/// file it is kept in.
struct LaidRecord {
    path: PathBuf,
    meta: SkillMetaFile,
    /// Whether the edits changed what the file holds.
    changed: bool,
}

/// `read`, the skill record at `path`, with `edits` laid over it: of the
/// tag edits, those it does not hold yet, in whatever file it is kept
/// (sm-2eo.7 R12, R14).
fn lay_edits(path: PathBuf, read: SkillMetaFile, edits: &DeferredEdits) -> LaidRecord {
    let tags_held = edits.tags_held_by(&read.skill_id, &read.tags);
    let mut meta = read.clone();
    edits.lay_on_skill(&mut meta, tags_held);
    let changed = meta != read;
    LaidRecord { path, meta, changed }
}

/// Write each of `records` the edits changed back to its file, once each is
/// noted as holding the tag edits ([`note_tags_applied`]).
fn write_laid_records(records: &[LaidRecord]) -> Result<()> {
    note_tags_applied(records.iter().map(|record| &record.meta))?;
    for record in records.iter().filter(|record| record.changed) {
        atomic_write_json(&record.path, &record.meta)?;
    }
    Ok(())
}

/// Write the skill record `meta` to `path`, once it is noted as holding the
/// tag edits ([`note_tags_applied`]).
fn write_skill_record(path: &Path, meta: &SkillMetaFile) -> Result<()> {
    note_tags_applied([meta])?;
    atomic_write_json(path, meta)
}

/// Note, while the owner's tag edits are kept, that each skill record about
/// to be written holds each of them: the database's tags, or the record with
/// each laid over it. No reindex lays one over a record of its skill again
/// while its tags are those written, as one made twice may undo another, a
/// tag deleted before another is renamed to its name (sm-2eo.7 R12); another
/// change of the record leaves them held (R13), and so does a write that
/// fails after a later one is noted (R14).
fn note_tags_applied<'a>(records: impl IntoIterator<Item = &'a SkillMetaFile>) -> Result<()> {
    if !DeferredEdits::are_kept() || DeferredEdits::read()?.tag_edits.is_empty() {
        return Ok(());
    }
    let held: Vec<(String, Vec<String>)> =
        records.into_iter().map(|meta| (meta.skill_id.clone(), meta.tags.clone())).collect();
    if held.is_empty() {
        return Ok(());
    }
    DeferredEdits::keep(|edits| {
        for (skill_id, tags) in held {
            edits.note_tags_held(skill_id, tags);
        }
    })?;
    Ok(())
}

/// The preset records and their members', with the owner's deferred `edits`
/// laid over them and written back, each to the file it is kept in
/// (sm-2eo.7 R10, R11).
fn read_presets_with_edits(
    edits: &DeferredEdits,
) -> Result<(Vec<ScenarioMetaFile>, Vec<ScenarioSkillMetaFile>)> {
    let read_presets = read_json_files_named::<ScenarioMetaFile>(metadata_dir().join("scenarios"))?;
    let read_members = read_membership_files()?;
    fn records_of<T: Clone>(named: &[(PathBuf, T)]) -> Vec<T> {
        named.iter().map(|(_, record)| record.clone()).collect()
    }
    let (mut presets, mut members) = (records_of(&read_presets), records_of(&read_members));
    if !edits.has_preset_edits() {
        return Ok((presets, members));
    }
    edits.lay_on_presets(&mut presets, &mut members);
    write_changes(&read_presets, &presets, |preset| preset.scenario_id.clone(), |preset| {
        scenario_record_path(&preset.scenario_id)
    })?;
    let member_of = |member: &ScenarioSkillMetaFile| {
        (member.scenario_id.clone(), member.skill_id.clone())
    };
    write_changes(&read_members, &members, member_of, |member| {
        membership_record_path(&member.scenario_id, &member.skill_id)
    })?;
    Ok((presets, members))
}

/// Write each record of `now` that `read` does not hold as it is: to the
/// file the record of the same key, as `key_of` gives it, was read from,
/// else to the file `named_file` names for it, or, with another record
/// there, a free one beside it ([`free_file`], sm-2eo.7 R12). Remove the
/// file of each of `read` whose key `now` no longer holds: the one it was
/// read from, which need not be named for it (sm-2eo.7 R11).
fn write_changes<T: Serialize + PartialEq, K: PartialEq>(
    read: &[(PathBuf, T)],
    now: &[T],
    key_of: impl Fn(&T) -> K,
    named_file: impl Fn(&T) -> PathBuf,
) -> Result<()> {
    let mut taken: HashSet<String> = read.iter().map(|(path, _)| name_key(path)).collect();
    for record in now {
        match read.iter().find(|(_, it)| key_of(it) == key_of(record)) {
            Some((_, it)) if it == record => {}
            Some((path, _)) => atomic_write_json(path, record)?,
            None => {
                let path = free_file(named_file(record), &taken);
                taken.insert(name_key(&path));
                atomic_write_json(&path, record)?;
            }
        }
    }
    for (path, record) in read {
        if !now.iter().any(|it| key_of(it) == key_of(record)) {
            remove_if_there(path)?;
        }
    }
    Ok(())
}

fn central_repo_has_valid_skill_dirs() -> Result<bool> {
    let skills_dir = central_repo::skills_dir();
    if !skills_dir.exists() {
        return Ok(false);
    }

    for entry in WalkDir::new(&skills_dir)
        .min_depth(1)
        .max_depth(6)
        .into_iter()
        .filter_entry(|entry| {
            let name = entry.file_name().to_string_lossy();
            name != ".git" && name != ".skills-manager"
        })
    {
        let entry = entry?;
        if entry.file_type().is_dir() && skill_metadata::is_valid_skill_dir(entry.path()) {
            return Ok(true);
        }
    }

    Ok(false)
}

/// Each membership record, with the path of its file.
fn read_membership_files() -> Result<Vec<(PathBuf, ScenarioSkillMetaFile)>> {
    let root = metadata_dir().join("scenario-skills");
    if !root.exists() {
        return Ok(Vec::new());
    }
    let mut records = Vec::new();
    for entry in WalkDir::new(root)
        .min_depth(2)
        .max_depth(2)
        .into_iter()
        .flatten()
    {
        if entry.file_type().is_file() && is_json(entry.path()) {
            let raw = fs::read_to_string(entry.path())?;
            let record = serde_json::from_str(&raw).with_context(|| {
                format!(
                    "invalid scenario membership metadata {}",
                    entry.path().display()
                )
            })?;
            records.push((entry.into_path(), record));
        }
    }
    Ok(records)
}

/// Each record in `dir`, with the path of its file.
fn read_json_files_named<T: for<'de> Deserialize<'de>>(dir: PathBuf) -> Result<Vec<(PathBuf, T)>> {
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut records = Vec::new();
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() || !is_json(&entry.path()) {
            continue;
        }
        let raw = fs::read_to_string(entry.path())?;
        let record = serde_json::from_str(&raw)
            .with_context(|| format!("invalid metadata file {}", entry.path().display()))?;
        records.push((entry.path(), record));
    }
    Ok(records)
}

fn ensure_unique_path_keys(skills: &[SkillMetaFile]) -> Result<()> {
    let mut seen = HashMap::new();
    for skill in skills {
        let computed = path_key(&skill.path);
        if computed != skill.path_key {
            bail!("path_key mismatch for skill {}", skill.skill_id);
        }
        if let Some(previous) = seen.insert(skill.path_key.clone(), skill.skill_id.clone()) {
            bail!(
                "case-insensitive path collision between {} and {}",
                previous,
                skill.skill_id
            );
        }
    }
    Ok(())
}

/// Whether a row's folder is outside the skills folder: one of the old
/// library's, still to move in (sm-2eo.7). The metadata holds no record of
/// it, and a reindex neither gives it a folder here nor deletes it, whatever
/// a record of the same id says: only taking in the old library settles it.
fn is_outside_skills_root(central_path: &str) -> bool {
    !is_within(Path::new(central_path), &central_repo::skills_dir())
}

/// Whether `path` is `root` or inside it, however each is spelled
/// ([`central_repo::relative_below`]). A path that is inside by name stays
/// inside even when it is itself a link to elsewhere.
fn is_within(path: &Path, root: &Path) -> bool {
    central_repo::relative_below(path, root).is_some()
}

/// Whether `a` and `b` are the same folder, however each is spelled.
fn is_same_folder(a: &Path, b: &Path) -> bool {
    central_repo::relative_below(a, b).is_some_and(|rel| rel.as_os_str().is_empty())
}

/// Whether `a` and `b` are the same skill folder, however each is spelled
/// (sm-1pg.3 A3): [`is_same_folder`], or, where either is a link leading
/// nowhere and so cannot be resolved, the same name in the same parent.
pub(crate) fn is_same_skill_folder(a: &Path, b: &Path) -> bool {
    if is_same_folder(a, b) {
        return true;
    }
    let is_unresolvable = |path: &Path| dunce::canonicalize(path).is_err();
    if !is_unresolvable(a) && !is_unresolvable(b) {
        return false;
    }
    match (a.parent(), a.file_name(), b.parent(), b.file_name()) {
        (Some(parent_a), Some(name_a), Some(parent_b), Some(name_b)) => {
            is_same_folder_name(name_a, name_b) && is_same_folder(parent_a, parent_b)
        }
        _ => false,
    }
}

/// Whether two folder names are the same as this platform compares names:
/// without regard to case on Windows.
fn is_same_folder_name(a: &std::ffi::OsStr, b: &std::ffi::OsStr) -> bool {
    if cfg!(windows) {
        a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
    } else {
        a == b
    }
}

/// `central_path`'s parts below the skills folder, `/`-separated, however
/// each is spelled: as [`is_within`] finds it inside (sm-2eo.7 R8).
fn relative_skill_path(central_path: &str) -> Result<String> {
    let root = central_repo::skills_dir();
    let path = PathBuf::from(central_path);
    let rel = central_repo::relative_below(&path, &root)
        .with_context(|| format!("skill path is outside skills root: {}", path.display()))?;
    let value = central_repo::slash_separated(&rel);
    if value.is_empty() || value.starts_with("../") {
        bail!("invalid relative skill path: {value}");
    }
    Ok(value)
}

/// Case/Unicode-folded key of a relative skill path. Shared with the merge
/// engine (§2.1): metadata rebuilt during a merge must use the exact same
/// folding as metadata written from the DB.
pub(crate) fn path_key(path: &str) -> String {
    path.split('/')
        .map(|part| caseless::default_case_fold_str(&part.nfc().collect::<String>()))
        .collect::<Vec<_>>()
        .join("/")
}

fn sorted_tags(tags: &[String]) -> Vec<String> {
    tags.iter()
        .map(|tag| tag.trim())
        .filter(|tag| !tag.is_empty())
        .map(ToOwned::to_owned)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// Canonical on-disk JSON encoding for metadata files. The merge engine
/// reuses this to rebuild merged metadata blobs so that two devices merging
/// the same pair of commits produce byte-identical blobs → identical tree
/// OIDs (§2.1 / §10).
pub(crate) fn canonical_json_bytes<T: Serialize>(value: &T) -> Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec_pretty(value)?;
    bytes.push(b'\n');
    Ok(bytes)
}

pub(crate) fn atomic_write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let bytes = canonical_json_bytes(value)?;
    // A file holding these bytes already is left alone. Rewriting every record
    // on each full write made each auto-backup round touch the whole metadata
    // folder, and the file watcher took that for a change that re-armed the
    // next round (sm-vy4).
    if is_regular_file_holding(path, &bytes) {
        return Ok(());
    }
    let tmp = path.with_extension(format!("json.tmp.{}", uuid::Uuid::now_v7()));
    {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    sync_parent_dir(path)?;
    Ok(())
}

/// Whether `path` is a regular file whose bytes are exactly `bytes`. A
/// symlink never is, whatever its target holds: a write replaces the link
/// itself with a file. Any doubt (a file missing or unreadable) answers no,
/// so the write goes ahead as it always did.
fn is_regular_file_holding(path: &Path, bytes: &[u8]) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    // The length first, so a file of another size is never read.
    if !meta.file_type().is_file() || meta.len() != bytes.len() as u64 {
        return false;
    }
    fs::read(path).is_ok_and(|held| held == bytes)
}

fn sync_parent_dir(path: &Path) -> Result<()> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };

    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;

        // Windows requires FILE_FLAG_BACKUP_SEMANTICS to open a directory
        // handle. std::fs::File::open uses ordinary file semantics and fails
        // with Access is denied (os error 5) for directories.
        // FlushFileBuffers also requires a handle opened with write access.
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x02000000;

        let dir = fs::OpenOptions::new()
            .write(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(parent)?;
        dir.sync_all()?;
        Ok(())
    }

    #[cfg(not(windows))]
    {
        let dir = fs::File::open(parent)?;
        dir.sync_all()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{central_repo, skill_store::SkillStore};
    use std::sync::MutexGuard;
    use std::time::{Duration, SystemTime};
    use tempfile::{TempDir, tempdir};

    struct TestRepo {
        _lock: MutexGuard<'static, ()>,
        _tmp: TempDir,
        store: SkillStore,
    }

    impl Drop for TestRepo {
        fn drop(&mut self) {
            central_repo::set_test_base_dir_override(None);
            central_repo::set_test_home_dir_override(None);
            central_repo::set_test_config_path_override(None);
        }
    }

    /// A library in a scratch directory: the base, home and config paths
    /// all inside it, so nothing reaches the live library.
    fn test_repo() -> TestRepo {
        let lock = central_repo::test_base_dir_lock();
        let tmp = tempdir().unwrap();
        let base = tmp.path().join("repo");
        central_repo::set_test_base_dir_override(Some(base.clone()));
        central_repo::set_test_home_dir_override(Some(tmp.path().join("home")));
        central_repo::set_test_config_path_override(Some(tmp.path().join("config.json")));
        fs::create_dir_all(central_repo::skills_dir()).unwrap();
        let store = SkillStore::new(&base.join("test.db")).unwrap();
        TestRepo {
            _lock: lock,
            _tmp: tmp,
            store,
        }
    }

    fn write_skill_dir(name: &str) -> PathBuf {
        let dir = central_repo::skills_dir().join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("SKILL.md"), format!("---\nname: {name}\n---\n")).unwrap();
        dir
    }

    fn sample_skill(id: &str, central_path: &Path) -> SkillRecord {
        SkillRecord {
            id: id.to_string(),
            name: id.to_string(),
            description: None,
            source_type: "import".to_string(),
            source_ref: Some(central_path.to_string_lossy().to_string()),
            source_ref_resolved: None,
            source_subpath: None,
            source_branch: None,
            source_revision: None,
            remote_revision: None,
            central_path: central_path.to_string_lossy().to_string(),
            content_hash: None,
            enabled: true,
            created_at: 1,
            updated_at: 1,
            status: "ok".to_string(),
            update_status: "local_only".to_string(),
            last_checked_at: None,
            last_check_error: None,
        }
    }

    /// The single-member write must produce the file a full write would.
    #[test]
    fn member_write_matches_full_write() {
        let repo = test_repo();
        for skill_id in ["skill-1", "skill-2"] {
            let dir = write_skill_dir(skill_id);
            repo.store
                .insert_skill(&sample_skill(skill_id, &dir))
                .unwrap();
        }
        insert_preset_with_member(&repo.store, "p1", "skill-1");
        repo.store.add_skill_to_scenario("p1", "skill-2").unwrap();
        write_all_from_db_unlocked(&repo.store).unwrap();
        // The member at index 1, so a wrong sort_order shows in the file.
        let skill_id = repo.store.get_skill_ids_for_scenario("p1").unwrap()[1].clone();
        repo.store
            .set_scenario_skill_tool_enabled("p1", &skill_id, "claude_code", false)
            .unwrap();
        let path = metadata_dir().join(format!("scenario-skills/p1/{skill_id}.json"));

        let changed = ["claude_code".to_string()];
        write_scenario_skill_unlocked(&repo.store, "p1", &skill_id, &changed).unwrap();
        let member_write = fs::read_to_string(&path).unwrap();
        write_all_from_db_unlocked(&repo.store).unwrap();

        assert!(member_write.contains("claude_code"));
        assert_eq!(member_write, fs::read_to_string(&path).unwrap());
    }

    /// Without scenarios/ the reindex leaves presets to the database, so a
    /// member write has nothing to keep in step and writes nothing.
    #[test]
    fn member_write_skips_a_snapshot_without_scenario_metadata() {
        let repo = test_repo();
        let skill_dir = write_skill_dir("skill-1");
        repo.store
            .insert_skill(&sample_skill("skill-1", &skill_dir))
            .unwrap();
        insert_preset_with_member(&repo.store, "p1", "skill-1");
        // Writes schema.json and skills/ only.
        ensure_skill_metadata_unlocked(&repo.store, "skill-1").unwrap();

        write_scenario_skill_unlocked(&repo.store, "p1", "skill-1", &[]).unwrap();

        assert!(!metadata_dir().join("scenario-skills").exists());
    }

    #[test]
    fn incomplete_metadata_snapshot_does_not_delete_existing_skills() {
        let repo = test_repo();
        let skill_dir = write_skill_dir("example-skill");
        repo.store
            .insert_skill(&sample_skill("skill-1", &skill_dir))
            .unwrap();

        fs::create_dir_all(metadata_dir()).unwrap();
        fs::write(metadata_dir().join("schema.json"), "{}").unwrap();

        let err = reindex_from_metadata_unlocked(&repo.store).unwrap_err();
        assert!(err.to_string().contains("incomplete sync metadata"));
        assert!(repo.store.get_skill_by_id("skill-1").unwrap().is_some());
    }

    /// Git keeps no empty folder, so the backup of a library with no skills
    /// clones without `skills/`. That snapshot alone is completed: while the
    /// library holds anything that could be a skill, a preset names a member
    /// or the schema cannot be read, it is part of one (sm-1pg.3 A6).
    #[test]
    fn only_a_snapshot_of_no_skills_is_completed_without_its_records_folder() {
        let repo = test_repo();
        let meta = metadata_dir();
        let root = central_repo::skills_dir();
        fs::create_dir_all(&meta).unwrap();
        write_schema().unwrap();

        let folder = root.join("arrived");
        fs::create_dir_all(&folder).unwrap();
        ensure_complete_skill_snapshot().unwrap_err();
        fs::remove_dir(&folder).unwrap();

        let target = repo._tmp.path().join("elsewhere");
        let link = root.join("linked");
        fs::create_dir_all(&target).unwrap();
        if link_folder(&target, &link) {
            fs::remove_dir(&target).unwrap();
            ensure_complete_skill_snapshot().unwrap_err();
            fs::remove_dir(&link).or_else(|_| fs::remove_file(&link)).unwrap();
        }

        let members = meta.join("scenario-skills").join("p1");
        fs::create_dir_all(&members).unwrap();
        fs::write(members.join("skill-1.json"), "{}").unwrap();
        ensure_complete_skill_snapshot().unwrap_err();
        fs::remove_file(members.join("skill-1.json")).unwrap();

        fs::write(meta.join("schema.json"), "{}").unwrap();
        ensure_complete_skill_snapshot().unwrap_err();
        write_schema().unwrap();

        assert!(!meta.join("skills").exists());
        ensure_complete_skill_snapshot().unwrap();
        assert!(meta.join("skills").is_dir());
    }

    #[test]
    fn empty_skill_metadata_does_not_delete_central_skills() {
        let repo = test_repo();
        let skill_dir = write_skill_dir("example-skill");
        repo.store
            .insert_skill(&sample_skill("skill-1", &skill_dir))
            .unwrap();

        fs::create_dir_all(metadata_dir().join("skills")).unwrap();
        fs::write(metadata_dir().join("schema.json"), "{}").unwrap();

        let err = reindex_from_metadata_unlocked(&repo.store).unwrap_err();
        assert!(err.to_string().contains("contains no skills"));
        assert!(repo.store.get_skill_by_id("skill-1").unwrap().is_some());
    }

    #[test]
    fn metadata_reindex_preserves_skill_id_and_tags() {
        let source = test_repo();
        let skill_dir = write_skill_dir("example-skill");
        source
            .store
            .insert_skill(&sample_skill("skill-1", &skill_dir))
            .unwrap();
        source
            .store
            .set_tags_for_skill("skill-1", &["tag-b".to_string(), "tag-a".to_string()])
            .unwrap();
        write_all_from_db_unlocked(&source.store).unwrap();

        let restored_store =
            SkillStore::new(&central_repo::base_dir().join("restored.db")).unwrap();
        reindex_from_metadata_unlocked(&restored_store).unwrap();

        let restored = restored_store
            .get_skill_by_id("skill-1")
            .unwrap()
            .expect("skill should be restored from metadata");
        assert_eq!(restored.central_path, skill_dir.to_string_lossy());
        assert_eq!(
            restored_store
                .get_tags_map()
                .unwrap()
                .remove("skill-1")
                .unwrap(),
            vec!["tag-a".to_string(), "tag-b".to_string()]
        );
    }

    #[test]
    fn reindex_preserves_updated_at_when_content_unchanged() {
        let repo = test_repo();
        let skill_dir = write_skill_dir("stable-skill");

        let mut record = sample_skill("skill-stable", &skill_dir);
        record.updated_at = 1_000_000;
        record.content_hash =
            Some(super::super::content_hash::hash_directory(&skill_dir).unwrap());
        repo.store.insert_skill(&record).unwrap();
        write_all_from_db_unlocked(&repo.store).unwrap();

        reindex_from_metadata_unlocked(&repo.store).unwrap();

        let after = repo
            .store
            .get_skill_by_id("skill-stable")
            .unwrap()
            .expect("skill must still exist");
        assert_eq!(
            after.updated_at, 1_000_000,
            "updated_at must not change when skill content is unchanged"
        );
    }

    fn insert_preset_with_member(store: &SkillStore, scenario_id: &str, skill_id: &str) {
        store
            .insert_scenario(&ScenarioRecord {
                id: scenario_id.to_string(),
                name: scenario_id.to_string(),
                description: None,
                icon: None,
                sort_order: 0,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();
        store.add_skill_to_scenario(scenario_id, skill_id).unwrap();
    }

    #[test]
    fn reindex_clears_memberships_when_last_membership_file_is_gone() {
        let repo = test_repo();
        let skill_dir = write_skill_dir("member-skill");
        repo.store
            .insert_skill(&sample_skill("skill-1", &skill_dir))
            .unwrap();
        insert_preset_with_member(&repo.store, "preset-1", "skill-1");
        write_all_from_db_unlocked(&repo.store).unwrap();

        // Another device removed the last membership in the library. Git
        // does not track empty directories, so the pulled tree has no
        // scenario-skills/ at all while scenarios/ is still there (#553).
        fs::remove_dir_all(metadata_dir().join("scenario-skills")).unwrap();

        reindex_from_metadata_unlocked(&repo.store).unwrap();

        let members = repo.store.get_skill_ids_for_scenario("preset-1").unwrap();
        assert!(members.is_empty(), "stale membership survived: {members:?}");
        assert_eq!(repo.store.get_all_scenarios().unwrap().len(), 1);
    }

    #[test]
    fn reindex_keeps_presets_when_snapshot_has_no_scenario_metadata() {
        let repo = test_repo();
        let skill_dir = write_skill_dir("member-skill");
        repo.store
            .insert_skill(&sample_skill("skill-1", &skill_dir))
            .unwrap();
        insert_preset_with_member(&repo.store, "preset-1", "skill-1");
        // Writes schema.json and skills/ only: the snapshot says nothing
        // about presets, so it must not wipe them.
        ensure_skill_metadata_unlocked(&repo.store, "skill-1").unwrap();
        assert!(!metadata_dir().join("scenarios").exists());

        reindex_from_metadata_unlocked(&repo.store).unwrap();

        assert_eq!(repo.store.get_all_scenarios().unwrap().len(), 1);
        assert_eq!(
            repo.store.get_skill_ids_for_scenario("preset-1").unwrap(),
            vec!["skill-1".to_string()]
        );
    }

    /// A skill reindexed once, with its stamp on record.
    fn stamped_skill(repo: &TestRepo, id: &str) -> PathBuf {
        let skill_dir = write_skill_dir(id);
        fs::write(skill_dir.join("notes.md"), "before").unwrap();
        repo.store
            .insert_skill(&sample_skill(id, &skill_dir))
            .unwrap();
        write_all_from_db_unlocked(&repo.store).unwrap();
        let before = files_read();
        reindex_from_metadata_unlocked(&repo.store).unwrap();
        assert!(files_read() > before, "a first reindex reads the skill");
        assert!(repo.store.get_content_stamps().unwrap().contains_key(id));
        skill_dir
    }

    fn files_read() -> usize {
        super::super::content_hash::FILES_READ.with(|count| count.get())
    }

    fn content_hash_of(store: &SkillStore, id: &str) -> Option<String> {
        store.get_skill_by_id(id).unwrap().unwrap().content_hash
    }

    /// Point the record and its stamp at a hash no file can produce, so a
    /// reindex that keeps it took the cached value rather than reading.
    fn plant_hash(store: &SkillStore, id: &str, hash: &str) {
        let mut record = store.get_skill_by_id(id).unwrap().unwrap();
        record.content_hash = Some(hash.to_string());
        store.upsert_skill(&record).unwrap();
        let (stamp, _) = store.get_content_stamps().unwrap().remove(id).unwrap();
        store.set_content_stamp(id, &stamp, hash).unwrap();
    }

    fn set_mtime(path: &Path, at: std::time::SystemTime) {
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(at)
            .unwrap();
    }

    /// #623: an unchanged skill is not read again on the next launch.
    #[test]
    fn reindex_reuses_the_hash_of_an_unchanged_stamp() {
        let repo = test_repo();
        stamped_skill(&repo, "big");
        plant_hash(&repo.store, "big", "planted");
        let before = files_read();

        reindex_from_metadata_unlocked(&repo.store).unwrap();

        assert_eq!(files_read(), before, "a reused hash must not cost a read");
        assert_eq!(
            content_hash_of(&repo.store, "big").as_deref(),
            Some("planted")
        );
    }

    #[test]
    fn reindex_rehashes_a_same_length_edit() {
        let repo = test_repo();
        let dir = stamped_skill(&repo, "edited");
        plant_hash(&repo.store, "edited", "planted");

        fs::write(dir.join("notes.md"), "AFTER!").unwrap();
        set_mtime(
            &dir.join("notes.md"),
            std::time::SystemTime::now() + std::time::Duration::from_secs(5),
        );
        reindex_from_metadata_unlocked(&repo.store).unwrap();

        assert_eq!(
            content_hash_of(&repo.store, "edited"),
            Some(super::super::content_hash::hash_directory(&dir).unwrap())
        );
    }

    /// A tool that restores the modification time still moves the change time.
    #[cfg(unix)]
    #[test]
    fn reindex_rehashes_a_rewrite_that_restores_the_mtime() {
        let repo = test_repo();
        let dir = stamped_skill(&repo, "restored");
        let file = dir.join("notes.md");
        let mtime = fs::metadata(&file).unwrap().modified().unwrap();
        plant_hash(&repo.store, "restored", "planted");

        // ctime has the filesystem's granularity; make sure it can move.
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(&file, "AFTER!").unwrap();
        set_mtime(&file, mtime);
        reindex_from_metadata_unlocked(&repo.store).unwrap();

        assert_eq!(
            content_hash_of(&repo.store, "restored"),
            Some(super::super::content_hash::hash_directory(&dir).unwrap())
        );
    }

    /// Install and update write the record's hash without touching stamps; a
    /// stamp recorded with another hash must not override theirs.
    #[test]
    fn reindex_ignores_a_stamp_recorded_with_another_hash() {
        let repo = test_repo();
        let dir = stamped_skill(&repo, "rewritten");
        plant_hash(&repo.store, "rewritten", "planted");
        let mut record = repo.store.get_skill_by_id("rewritten").unwrap().unwrap();
        record.content_hash = Some("written-by-an-update".to_string());
        repo.store.upsert_skill(&record).unwrap();

        reindex_from_metadata_unlocked(&repo.store).unwrap();

        assert_eq!(
            content_hash_of(&repo.store, "rewritten"),
            Some(super::super::content_hash::hash_directory(&dir).unwrap())
        );
    }

    /// A file that could not be read hashes as empty; caching that would keep
    /// the wrong hash after the file became readable again.
    #[cfg(unix)]
    #[test]
    fn reindex_does_not_stamp_a_skill_it_could_not_read() {
        use std::os::unix::fs::PermissionsExt;
        let repo = test_repo();
        let dir = write_skill_dir("locked");
        let file = dir.join("secret.md");
        fs::write(&file, "x").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read(&file).is_ok() {
            return; // running as root: nothing is unreadable
        }
        repo.store
            .insert_skill(&sample_skill("locked", &dir))
            .unwrap();
        write_all_from_db_unlocked(&repo.store).unwrap();

        reindex_from_metadata_unlocked(&repo.store).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();

        assert!(content_hash_of(&repo.store, "locked").is_some());
        let stamps = repo.store.get_content_stamps().unwrap();
        assert!(!stamps.contains_key("locked"));
    }

    #[test]
    fn a_deleted_skill_takes_its_stamp_with_it() {
        let repo = test_repo();
        stamped_skill(&repo, "gone");

        repo.store.delete_skill("gone").unwrap();

        let stamps = repo.store.get_content_stamps().unwrap();
        assert!(!stamps.contains_key("gone"));
    }

    #[test]
    fn reindex_updates_updated_at_when_content_changes() {
        let repo = test_repo();
        let skill_dir = write_skill_dir("changing-skill");

        let mut record = sample_skill("skill-changing", &skill_dir);
        record.updated_at = 1_000_000;
        record.content_hash = Some("old-hash-before-change".to_string());
        repo.store.insert_skill(&record).unwrap();
        write_all_from_db_unlocked(&repo.store).unwrap();

        // Modify the skill content so the hash changes
        fs::write(skill_dir.join("extra.md"), "new content").unwrap();

        reindex_from_metadata_unlocked(&repo.store).unwrap();

        let after = repo
            .store
            .get_skill_by_id("skill-changing")
            .unwrap()
            .expect("skill must still exist");
        assert_ne!(
            after.updated_at, 1_000_000,
            "updated_at must be refreshed when skill content changes"
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_path_spelled_with_another_case_is_within_the_skills_folder() {
        let _lock = central_repo::test_base_dir_lock();
        let tmp = tempdir().unwrap();
        central_repo::set_test_home_dir_override(Some(tmp.path().join("home")));
        central_repo::set_test_config_path_override(Some(tmp.path().join("config.json")));
        central_repo::set_test_base_dir_override(Some(tmp.path().join("library")));
        fs::create_dir_all(central_repo::skills_dir().join("case")).unwrap();
        let outside = |path: PathBuf| is_outside_skills_root(&path.display().to_string());

        let seen = [
            outside(tmp.path().join("library/Skills/case")),
            outside(tmp.path().join("library/skills/./case")),
            outside(tmp.path().join("library/Skills/not-yet-made")),
            outside(tmp.path().join("home/.agent-skills/skills/case")),
        ];
        central_repo::set_test_config_path_override(None);
        central_repo::set_test_home_dir_override(None);
        central_repo::set_test_base_dir_override(None);

        assert_eq!(seen, [false, false, false, true]);
    }

    // ── Round 15 reviewer assertions (sm-2eo.7 R15) ──

    #[test]
    fn review15_file_finishing_during_full_write_keeps_its_delivered_tags() {
        let repo = test_repo();
        let folder = write_skill_dir("known");
        let skill = sample_skill("known", &folder);
        repo.store.insert_skill(&skill).unwrap();
        write_all_from_db(&repo.store).unwrap();
        let canonical = skill_record_path("known");
        let incoming = skill_meta(&skill, &["from-device".into()], None).unwrap();
        fs::write(&canonical, b"{").unwrap();

        // Pause the full writer before its stale sweep. It allocates no
        // fallback beside the file still arriving (sm-2eo.7 R16).
        let _lock = RepoLock::acquire_foreground("full write during delivery").unwrap();
        let kept = write_skill_records_from_db(&repo.store, Rewrite::Allowed, &DeferredEdits::default()).unwrap();
        assert_eq!(kept.kept_in.get("known"), None);
        let delivered = serde_json::to_vec_pretty(&incoming).unwrap();
        fs::write(&canonical, &delivered).unwrap();
        remove_stale_records(Some(&kept), None).unwrap();

        assert!(canonical.is_file(), "the completed incoming record was deleted");
        assert_eq!(fs::read(canonical).unwrap(), delivered);
    }

    // ── Round 16 reviewer assertions (sm-2eo.7 R16) ──

    #[test]
    fn review16_completed_opaque_delivery_reindexes_without_a_duplicate() {
        let repo = test_repo();
        let skill = sample_skill("known", &write_skill_dir("known"));
        repo.store.insert_skill(&skill).unwrap();
        write_all_from_db(&repo.store).unwrap();
        reindex_from_metadata(&repo.store).unwrap();
        let canonical = skill_record_path("known");
        let incoming = skill_meta(&skill, &["delivered".into()], None).unwrap();
        fs::write(&canonical, b"{").unwrap();
        write_all_from_db(&repo.store).unwrap();
        atomic_write_json(&canonical, &incoming).unwrap();

        reindex_from_metadata(&repo.store).expect("read the completed canonical delivery");
        assert_eq!(repo.store.get_tags_map().unwrap()["known"], ["delivered"]);
    }

    // ── Unchanged records are not rewritten (sm-vy4) ──

    /// A library whose metadata a full write has made: two skills, one of
    /// them tagged, and a preset holding both.
    fn library_with_metadata(repo: &TestRepo) {
        for skill_id in ["skill-1", "skill-2"] {
            let dir = write_skill_dir(skill_id);
            repo.store.insert_skill(&sample_skill(skill_id, &dir)).unwrap();
        }
        repo.store.set_tags_for_skill("skill-1", &["tag-a".to_string()]).unwrap();
        insert_preset_with_member(&repo.store, "p1", "skill-1");
        repo.store.add_skill_to_scenario("p1", "skill-2").unwrap();
        write_all_from_db(&repo.store).unwrap();
    }

    /// Each file under the metadata folder, with its modification time.
    fn metadata_mtimes() -> BTreeMap<PathBuf, SystemTime> {
        WalkDir::new(metadata_dir())
            .into_iter()
            .flatten()
            .filter(|entry| entry.file_type().is_file())
            .map(|entry| {
                let modified = entry.metadata().unwrap().modified().unwrap();
                (entry.into_path(), modified)
            })
            .collect()
    }

    /// Moves every metadata file's modification time far into the past, so a
    /// rewrite shows however coarse the filesystem's clock is.
    fn backdate_metadata() -> BTreeMap<PathBuf, SystemTime> {
        let long_ago = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        for path in metadata_mtimes().keys() {
            set_mtime(path, long_ago);
        }
        metadata_mtimes()
    }

    /// The metadata files made or rewritten since `before` was taken.
    fn rewritten_since(before: &BTreeMap<PathBuf, SystemTime>) -> Vec<PathBuf> {
        metadata_mtimes()
            .into_iter()
            .filter(|(path, modified)| before.get(path) != Some(modified))
            .map(|(path, _)| path)
            .collect()
    }

    #[test]
    fn a_full_write_with_nothing_changed_rewrites_no_file() {
        let repo = test_repo();
        library_with_metadata(&repo);
        let before = backdate_metadata();
        let every_kind = [
            metadata_dir().join("schema.json"),
            skill_record_path("skill-1"),
            skill_record_path("skill-2"),
            scenario_record_path("p1"),
            membership_record_path("p1", "skill-1"),
            membership_record_path("p1", "skill-2"),
        ];
        for path in &every_kind {
            assert!(before.contains_key(path), "{} was never written", path.display());
        }

        write_all_from_db(&repo.store).unwrap();

        assert_eq!(rewritten_since(&before), Vec::<PathBuf>::new());
    }

    #[test]
    fn a_full_write_rewrites_only_the_skill_whose_tags_changed() {
        let repo = test_repo();
        library_with_metadata(&repo);
        let before = backdate_metadata();

        repo.store.set_tags_for_skill("skill-1", &["tag-b".to_string()]).unwrap();
        write_all_from_db(&repo.store).unwrap();

        assert_eq!(rewritten_since(&before), vec![skill_record_path("skill-1")]);
        let record = read_record::<SkillMetaFile>(&skill_record_path("skill-1")).unwrap();
        assert_eq!(record.unwrap().tags, ["tag-b"]);
    }

    #[test]
    fn a_full_write_rewrites_only_the_member_whose_toggle_changed() {
        let repo = test_repo();
        library_with_metadata(&repo);
        let before = backdate_metadata();

        repo.store
            .set_scenario_skill_tool_enabled("p1", "skill-2", "claude_code", false)
            .unwrap();
        write_all_from_db(&repo.store).unwrap();

        assert_eq!(rewritten_since(&before), vec![membership_record_path("p1", "skill-2")]);
    }

    /// The byte comparison, not the length check before it, catches this.
    #[test]
    fn a_record_of_the_same_length_with_other_bytes_is_rewritten() {
        let repo = test_repo();
        library_with_metadata(&repo);
        let path = skill_record_path("skill-1");
        let written = fs::read_to_string(&path).unwrap();
        let altered = written.replace("tag-a", "tag-z");
        assert_eq!(altered.len(), written.len());
        fs::write(&path, altered).unwrap();

        write_all_from_db(&repo.store).unwrap();

        assert_eq!(fs::read_to_string(&path).unwrap(), written);
    }

    /// Makes `link` a symbolic link to the file `target`, or answers false
    /// when the system refuses: Windows allows one only in Developer Mode or
    /// from an elevated process.
    fn link_file(target: &Path, link: &Path) -> bool {
        #[cfg(unix)]
        let made = std::os::unix::fs::symlink(target, link);
        #[cfg(windows)]
        let made = std::os::windows::fs::symlink_file(target, link);
        made.is_ok()
    }

    #[test]
    fn a_symlink_to_the_same_bytes_is_still_replaced_by_a_file() {
        let repo = test_repo();
        write_all_from_db(&repo.store).unwrap();
        let schema = metadata_dir().join("schema.json");
        let bytes = fs::read(&schema).unwrap();
        let elsewhere = tempdir().unwrap();
        let target = elsewhere.path().join("schema.json");
        fs::write(&target, &bytes).unwrap();
        fs::remove_file(&schema).unwrap();
        if !link_file(&target, &schema) {
            eprintln!("skipped: this system refused to make a symbolic link");
            return;
        }

        write_all_from_db(&repo.store).unwrap();

        let kind = fs::symlink_metadata(&schema).unwrap().file_type();
        assert!(kind.is_file() && !kind.is_symlink(), "the link was left in place");
        assert_eq!(fs::read(&schema).unwrap(), bytes);
        assert_eq!(fs::read(&target).unwrap(), bytes, "the link's target was changed");
    }

    // ── The name a skill was installed under (9d54a1c) ──

    fn name_of(store: &SkillStore, id: &str) -> String {
        store.get_skill_by_id(id).unwrap().unwrap().name
    }

    fn record_json(id: &str) -> serde_json::Value {
        serde_json::from_slice(&fs::read(skill_record_path(id)).unwrap()).unwrap()
    }

    /// A skill whose SKILL.md says `upstream-name`, in a folder of that name,
    /// installed as `name`.
    fn skill_named(repo: &TestRepo, id: &str, name: &str) {
        let dir = write_skill_dir("upstream-name");
        let skill = SkillRecord { name: name.to_string(), ..sample_skill(id, &dir) };
        repo.store.insert_skill(&skill).unwrap();
    }

    #[test]
    fn installed_name_survives_reindex_update_and_restore() {
        let repo = test_repo();
        let source = repo._tmp.path().join("source");
        fs::create_dir_all(&source).unwrap();
        let original = "---\nname: upstream-name\ndescription: original\n---\n";
        fs::write(source.join("SKILL.md"), original).unwrap();
        let installed =
            super::super::installer::install_from_local(&source, Some("my-custom-name")).unwrap();
        let mut record = sample_skill("skill-1", &installed.central_path);
        record.name = installed.name;
        record.source_ref = Some(source.to_string_lossy().to_string());
        repo.store.insert_skill(&record).unwrap();
        write_all_from_db_unlocked(&repo.store).unwrap();

        reindex_from_metadata_unlocked(&repo.store).unwrap();
        assert_eq!(
            name_of(&repo.store, "skill-1"),
            "my-custom-name",
            "restart must preserve the installed name"
        );
        assert_eq!(
            fs::read_to_string(installed.central_path.join("SKILL.md")).unwrap(),
            original
        );

        crate::commands::git_backup::init_backup_repo(&repo.store).unwrap();
        // The restore below checks SKILL.md out again, which under
        // `core.autocrlf=true` (Git for Windows' and the Windows CI runner's
        // default) writes CRLF. Turned off as in the merge fixtures (sm-ksf),
        // so the bytes this test compares stay as written.
        git2::Repository::open(central_repo::skills_dir())
            .unwrap()
            .config()
            .unwrap()
            .set_bool("core.autocrlf", false)
            .unwrap();
        let snapshot = super::super::git_backup::create_snapshot_tag(&central_repo::skills_dir())
            .unwrap();

        // Updates replace content while retaining the installed name.
        fs::write(
            source.join("SKILL.md"),
            "---\nname: new-upstream-name\ndescription: updated\n---\n",
        )
        .unwrap();
        let result =
            crate::commands::skills::reimport_local_skill_internal(&repo.store, "skill-1", None)
                .unwrap();
        assert!(result.pending_removals.is_empty());
        assert_eq!(result.skill.name, "my-custom-name");
        reindex_from_metadata_unlocked(&repo.store).unwrap();
        let updated = repo.store.get_skill_by_id("skill-1").unwrap().unwrap();
        assert_eq!(updated.name, "my-custom-name");
        assert_eq!(updated.description.as_deref(), Some("updated"));

        let restored = SkillStore::new(&central_repo::base_dir().join("restored.db")).unwrap();
        reindex_from_metadata_unlocked(&restored).unwrap();
        assert_eq!(name_of(&restored, "skill-1"), "my-custom-name");

        // The fork restores and reindexes under one lock (sm-69q.18).
        let skills_dir = central_repo::skills_dir();
        crate::core::reindex_guard::restore_and_reindex(&repo.store, &skills_dir, &snapshot)
            .unwrap();
        let after_restore = repo.store.get_skill_by_id("skill-1").unwrap().unwrap();
        assert_eq!(after_restore.name, "my-custom-name");
        assert_eq!(after_restore.description.as_deref(), Some("original"));
        assert_eq!(
            fs::read_to_string(installed.central_path.join("SKILL.md")).unwrap(),
            original
        );
    }

    #[test]
    fn legacy_metadata_preserves_existing_name_and_infers_for_fresh_restore() {
        let repo = test_repo();
        skill_named(&repo, "skill-1", "my-custom-name");
        write_all_from_db_unlocked(&repo.store).unwrap();
        let path = metadata_dir().join("skills/skill-1.json");
        let mut legacy: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        legacy.as_object_mut().unwrap().remove("name");
        fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();

        reindex_from_metadata_unlocked(&repo.store).unwrap();
        assert_eq!(name_of(&repo.store, "skill-1"), "my-custom-name");
        let restored = SkillStore::new(&central_repo::base_dir().join("restored.db")).unwrap();
        reindex_from_metadata_unlocked(&restored).unwrap();
        assert_eq!(name_of(&restored, "skill-1"), "upstream-name");

        // The next metadata write upgrades legacy snapshots for future restores.
        write_all_from_db_unlocked(&repo.store).unwrap();
        reindex_from_metadata_unlocked(&restored).unwrap();
        assert_eq!(name_of(&restored, "skill-1"), "my-custom-name");
    }

    /// Makes `link` a link to the folder `target` (a junction where Windows
    /// refuses a symbolic link), or answers false when the system refuses.
    fn link_folder(target: &Path, link: &Path) -> bool {
        #[cfg(unix)]
        let made = std::os::unix::fs::symlink(target, link).is_ok();
        #[cfg(windows)]
        let made = std::os::windows::fs::symlink_dir(target, link).is_ok()
            || std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .output()
                .is_ok_and(|out| out.status.success());
        made
    }

    /// A skill installed under its folder's name, whose SKILL.md names it
    /// otherwise: a record written while the folder is a link leading
    /// nowhere keeps the name, and a restore once the folder is back gives
    /// the skill that name, not SKILL.md's (sm-1pg.3 A2).
    #[test]
    fn a_name_written_while_the_folder_is_out_of_reach_survives_a_restore() {
        let repo = test_repo();
        let drive = repo._tmp.path().join("drive");
        let target = drive.join("team-guide");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("SKILL.md"), "---\nname: upstream-guide\n---\n").unwrap();
        let link = central_repo::skills_dir().join("team-guide");
        if !link_folder(&target, &link) {
            eprintln!("skipped: cannot create a directory link here");
            return;
        }
        let skill = SkillRecord { name: "team-guide".to_string(), ..sample_skill("guide", &link) };
        repo.store.insert_skill(&skill).unwrap();

        let unmounted = repo._tmp.path().join("drive-unmounted");
        fs::rename(&drive, &unmounted).unwrap();
        assert!(!link.is_dir());
        write_all_from_db(&repo.store).unwrap();
        assert_eq!(record_json("guide")["name"], "team-guide");

        fs::rename(&unmounted, &drive).unwrap();
        let restored = SkillStore::new(&central_repo::base_dir().join("restored.db")).unwrap();
        reindex_from_metadata_unlocked(&restored).unwrap();
        assert_eq!(name_of(&restored, "guide"), "team-guide");
        reindex_from_metadata_unlocked(&repo.store).unwrap();
        assert_eq!(name_of(&repo.store, "guide"), "team-guide");
    }

    /// The same, for a folder in reach whose SKILL.md cannot be read: held
    /// open by another program on Windows, a link leading nowhere elsewhere.
    /// Without a SKILL.md, a name that is the folder's stays in a record
    /// that keeps it and is not added to one that does not.
    #[test]
    fn a_name_written_while_skill_md_cannot_be_read_survives_a_restore() {
        let repo = test_repo();
        let notes = central_repo::skills_dir().join("team-notes");
        fs::create_dir_all(&notes).unwrap();
        let skill_md = notes.join("SKILL.md");
        fs::write(&skill_md, "---\nname: upstream-notes\n---\n").unwrap();
        let skill = SkillRecord { name: "team-notes".to_string(), ..sample_skill("notes", &notes) };
        repo.store.insert_skill(&skill).unwrap();

        #[cfg(windows)]
        let held = {
            use std::os::windows::fs::OpenOptionsExt;
            fs::OpenOptions::new().read(true).share_mode(0).open(&skill_md).unwrap()
        };
        #[cfg(unix)]
        let held = {
            let away = repo._tmp.path().join("SKILL.md.away");
            fs::rename(&skill_md, &away).unwrap();
            std::os::unix::fs::symlink(repo._tmp.path().join("nowhere"), &skill_md).unwrap();
            away
        };
        assert!(fs::read_to_string(&skill_md).is_err());
        write_all_from_db(&repo.store).unwrap();
        assert_eq!(record_json("notes")["name"], "team-notes");
        #[cfg(windows)]
        drop(held);
        #[cfg(unix)]
        {
            fs::remove_file(&skill_md).unwrap();
            fs::rename(&held, &skill_md).unwrap();
        }

        let restored = SkillStore::new(&central_repo::base_dir().join("restored.db")).unwrap();
        reindex_from_metadata_unlocked(&restored).unwrap();
        assert_eq!(name_of(&restored, "notes"), "team-notes");

        fs::remove_file(&skill_md).unwrap();
        let bare = central_repo::skills_dir().join("bare");
        fs::create_dir_all(&bare).unwrap();
        repo.store.insert_skill(&sample_skill("bare", &bare)).unwrap();
        write_all_from_db(&repo.store).unwrap();
        assert_eq!(record_json("notes")["name"], "team-notes");
        assert!(record_json("bare").get("name").is_none());
    }

    /// A SKILL.md that is a link is one the parser does not read, so what a
    /// restore reads there can differ from what the writer saw: the name a
    /// skill was installed under is recorded, and a restore once the same
    /// bytes are a file keeps it. A readable skill beside it is left as
    /// written (sm-1pg.3 A2).
    #[test]
    fn a_name_beside_a_linked_skill_md_survives_a_restore() {
        let repo = test_repo();
        let guide = central_repo::skills_dir().join("team-guide");
        fs::create_dir_all(&guide).unwrap();
        let upstream_text = "---\nname: upstream-guide\n---\n";
        let upstream = repo._tmp.path().join("upstream-SKILL.md");
        fs::write(&upstream, upstream_text).unwrap();
        let skill_md = guide.join("SKILL.md");
        if !link_file(&upstream, &skill_md) {
            eprintln!("skipped: this system refused to make a symbolic link");
            return;
        }
        let skill = SkillRecord { name: "team-guide".to_string(), ..sample_skill("guide", &guide) };
        repo.store.insert_skill(&skill).unwrap();
        let named = write_skill_dir("named");
        repo.store.insert_skill(&sample_skill("named", &named)).unwrap();

        write_all_from_db(&repo.store).unwrap();
        assert_eq!(record_json("guide")["name"], "team-guide");
        assert!(record_json("named").get("name").is_none());
        let before = backdate_metadata();
        write_all_from_db(&repo.store).unwrap();
        assert_eq!(rewritten_since(&before), Vec::<PathBuf>::new());

        fs::remove_file(&skill_md).unwrap();
        fs::write(&skill_md, upstream_text).unwrap();
        let restored = SkillStore::new(&central_repo::base_dir().join("restored.db")).unwrap();
        reindex_from_metadata_unlocked(&restored).unwrap();
        assert_eq!(name_of(&restored, "guide"), "team-guide");
    }

    /// Only a name a reindex would not infer is recorded: an ordinary
    /// skill's record is the bytes it was before names were kept, and no
    /// record, named or not, is rewritten by a second write (sm-vy4).
    #[test]
    fn only_a_custom_name_is_recorded_and_a_second_write_rewrites_nothing() {
        let repo = test_repo();
        let named = write_skill_dir("named");
        repo.store.insert_skill(&sample_skill("named", &named)).unwrap();
        let unnamed = central_repo::skills_dir().join("unnamed");
        fs::create_dir_all(&unnamed).unwrap();
        fs::write(unnamed.join("SKILL.md"), "no front matter\n").unwrap();
        repo.store.insert_skill(&sample_skill("unnamed", &unnamed)).unwrap();
        skill_named(&repo, "custom", "my-custom-name");
        write_all_from_db(&repo.store).unwrap();

        let ordinary = "{\n  \"schema_version\": 1,\n  \"skill_id\": \"named\",\n  \
            \"path\": \"named\",\n  \"path_key\": \"named\",\n  \"enabled\": true,\n  \
            \"tags\": [],\n  \"source\": {\n    \"type\": \"import\",\n    \"ref\": null,\n    \
            \"subpath\": null,\n    \"branch\": null\n  }\n}\n";
        assert_eq!(fs::read_to_string(skill_record_path("named")).unwrap(), ordinary);
        assert!(record_json("unnamed").get("name").is_none());
        assert_eq!(record_json("custom")["name"], "my-custom-name");

        let before = backdate_metadata();
        write_all_from_db(&repo.store).unwrap();
        assert_eq!(rewritten_since(&before), Vec::<PathBuf>::new());
    }

    /// Each write of one field of a record (tags set, renamed or deleted, a
    /// source changed) keeps the name it holds, and the reindex reads it.
    #[test]
    fn a_custom_name_survives_each_edit_of_its_record() {
        use crate::commands::skills::{
            delete_tag_internal, rename_tag_internal, set_skill_tags_internal,
        };
        let repo = test_repo();
        skill_named(&repo, "skill-1", "my-custom-name");
        write_all_from_db(&repo.store).unwrap();

        set_skill_tags_internal(&repo.store, "skill-1", &["a".into(), "b".into()]).unwrap();
        rename_tag_internal(&repo.store, "a", "c").unwrap();
        delete_tag_internal(&repo.store, "b").unwrap();
        let skill = repo.store.get_skill_by_id("skill-1").unwrap().unwrap();
        let moved = SkillRecord { source_branch: Some("next".into()), ..skill };
        repo.store.upsert_skill(&moved).unwrap();
        with_repo_lock("source edit", || write_source_edit_unlocked(&repo.store, "skill-1"))
            .unwrap();

        let held = record_json("skill-1");
        assert_eq!(held["tags"], serde_json::json!(["c"]));
        assert_eq!(held["source"]["branch"], "next");
        assert_eq!(held["name"], "my-custom-name");
        reindex_from_metadata(&repo.store).unwrap();
        assert_eq!(name_of(&repo.store, "skill-1"), "my-custom-name");
    }

    /// While the reindex is put off, the owner's edits are laid over a
    /// record field by field, and kept for the reindex to lay again: a name
    /// another device gave the record, not read yet, stays, and the reindex
    /// reads it. A skill with no record gets its own whole, with its name
    /// (sm-2eo.7 with 9d54a1c).
    #[test]
    fn a_custom_name_survives_the_edits_kept_while_the_reindex_is_put_off() {
        use crate::commands::skills::set_skill_tags_internal;
        let repo = test_repo();
        skill_named(&repo, "skill-1", "upstream-name");
        write_all_from_db(&repo.store).unwrap();
        assert!(record_json("skill-1").get("name").is_none());
        let mut theirs = record_json("skill-1");
        theirs["name"] = serde_json::json!("their-name");
        fs::write(skill_record_path("skill-1"), theirs.to_string()).unwrap();
        crate::core::reindex_guard::record_reindex_deferred("their record not read yet");

        set_skill_tags_internal(&repo.store, "skill-1", &["owner-tag".into()]).unwrap();
        let skill = repo.store.get_skill_by_id("skill-1").unwrap().unwrap();
        let moved = SkillRecord { source_branch: Some("next".into()), ..skill };
        repo.store.upsert_skill(&moved).unwrap();
        with_repo_lock("source edit", || {
            write_skill_edit_unlocked(&repo.store, "skill-1", SkillEdit::Source)
        })
        .unwrap();
        let other = central_repo::skills_dir().join("other");
        fs::create_dir_all(&other).unwrap();
        fs::write(other.join("SKILL.md"), "---\nname: other\n---\n").unwrap();
        let named_other = SkillRecord { name: "my-other".into(), ..sample_skill("other", &other) };
        repo.store.insert_skill(&named_other).unwrap();
        write_all_from_db(&repo.store).unwrap();

        let held = record_json("skill-1");
        assert_eq!(held["name"], "their-name");
        assert_eq!(held["tags"], serde_json::json!(["owner-tag"]));
        assert_eq!(held["source"]["branch"], "next");
        assert_eq!(record_json("other")["name"], "my-other");

        reindex_from_metadata(&repo.store).unwrap();
        let read = repo.store.get_skill_by_id("skill-1").unwrap().unwrap();
        assert_eq!(read.name, "their-name");
        assert_eq!(read.source_branch.as_deref(), Some("next"));
        assert_eq!(repo.store.get_tags_map().unwrap()["skill-1"], ["owner-tag"]);
        assert_eq!(name_of(&repo.store, "other"), "my-other");
        write_all_from_db(&repo.store).unwrap();
        assert_eq!(record_json("skill-1")["name"], "their-name");
    }
}
