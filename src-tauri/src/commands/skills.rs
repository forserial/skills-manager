use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tauri::State;
use walkdir::WalkDir;

use crate::core::{
    audit_log::{AuditDraft, DecidedAt},
    audit_policy,
    central_repo,
    error::AppError,
    file_manager, git_fetcher,
    install_cancel::InstallCancelRegistry,
    installer, path_guard,
    repo_lock::RepoLock,
    scanner, scenario_service,
    skill_identity,
    skill_metadata::{self, is_valid_skill_dir},
    skill_placement::InsertedRow,
    skill_store::{
        CheckRecord, CheckWriteOutcome, CheckedSource, SkillReadStamp, SkillRecord, SkillStore,
        SkillTargetRecord,
    },
    skillssh_api::{self, validate_install_id},
    source_state, sync_engine,
    sync_metadata::{self, SkillEdit, TagChange},
    timing::should_log_first_or_slow,
    well_known,
};

#[derive(Debug, Serialize)]
pub struct UpdateSkillResult {
    pub skill: ManagedSkillDto,
    /// Whether the skill's file content actually changed.
    /// False when a monorepo commit didn't touch this skill's subdirectory.
    pub content_changed: bool,
    /// What the update would remove, when it declined because of it (#256).
    /// Non-empty means **nothing was changed**: show these and call again with
    /// `approved_removals` set to `removal_approval` if the user accepts.
    ///
    /// Empty on every ordinary update, including approved ones.
    pub pending_removals: Vec<PendingRemoval>,
    /// Identifies exactly what `pending_removals` describes. Passing it back
    /// approves *that* list against *that* revision and nothing else — if the
    /// remote moves on, or the skill writes another file while the dialog is
    /// open, the approval no longer matches and the user is asked again.
    /// Since sm-69q.4 it also binds `pending_overwrites`.
    pub removal_approval: Option<String>,
    /// Library files the update would replace although they were changed
    /// locally (sm-69q.4). Non-empty means **nothing was changed**, as for
    /// `pending_removals`; one `removal_approval` answers both lists.
    pub pending_overwrites: Vec<crate::core::baseline::PendingOverwrite>,
    /// Why `pending_overwrites` holds: local changes, or a baseline that is
    /// not yet backfilled, unrecoverable or suspect. `None` when it is empty.
    pub overwrite_reason: Option<crate::core::baseline::OverwriteReason>,
    /// What merging local changes did (sm-69q.6), when it merged. Conflicts
    /// in it mean **nothing was changed**: they are kept as a pending merge
    /// for `skills merge resolve` / the merge dialog, not approved by a token.
    pub merge: Option<crate::core::skill_update_merge::MergeReport>,
    /// What the attempt decided against, for the audit log (sm-2eo.2).
    #[serde(skip)]
    pub attempted: AttemptedSource,
}

/// The source and remote revision an update attempt decided against, kept
/// from the moment it decided (sm-2eo.2). The skill in a result is read again
/// afterwards, when another writer may have changed it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AttemptedSource {
    pub source_ref: Option<String>,
    pub source_branch: Option<String>,
    pub source_subpath: Option<String>,
    /// The full remote revision; `None` for a local source.
    pub revision: Option<String>,
    /// When the attempt decided, taken under the repo lock, so its audit
    /// entry written afterwards cannot undo a newer one.
    pub decided: Option<DecidedAt>,
}

impl AttemptedSource {
    fn of(binding: &Binding, revision: Option<&str>, decided: Option<DecidedAt>) -> Self {
        Self {
            source_ref: binding.source_ref.clone(),
            source_branch: binding.source_branch.clone(),
            source_subpath: binding.source_subpath.clone(),
            revision: revision.map(str::to_string),
            decided,
        }
    }

    fn local(source_path: &str, decided: Option<DecidedAt>) -> Self {
        Self {
            source_ref: Some(source_path.to_string()),
            decided,
            ..Self::default()
        }
    }
}

impl UpdateSkillResult {
    /// Declined, having changed nothing: there is something to approve, or
    /// (sm-69q.6) conflicts to resolve.
    pub fn is_held(&self) -> bool {
        self.removal_approval.is_some() || self.merge.as_ref().is_some_and(|m| m.is_held())
    }
}

/// Stands in for a revision when binding a re-import's approval: there is no
/// remote to move on, but the removal set still has to be bound.
const REIMPORT_APPROVAL_DOMAIN: &str = "reimport";

/// Result of re-importing a local skill from its source path.
#[derive(Debug, Serialize)]
pub struct ReimportSkillResult {
    pub skill: ManagedSkillDto,
    /// Whether the library copy or a deployed copy changed. False when the
    /// source matched the library copy exactly (sm-2eo.2).
    pub content_changed: bool,
    /// Non-empty means **nothing was changed** — see [`UpdateSkillResult`].
    pub pending_removals: Vec<PendingRemoval>,
    /// Approves exactly `pending_removals` — see [`UpdateSkillResult`].
    pub removal_approval: Option<String>,
    /// What the attempt decided against, for the audit log (sm-2eo.2).
    #[serde(skip)]
    pub attempted: AttemptedSource,
}

/// Where a path about to be removed lives.
#[derive(Debug, Clone, Serialize)]
pub struct PendingRemoval {
    /// [`LIBRARY_LOCATION`], or the key of the agent whose deployed copy holds
    /// it. The user needs to know which directory to go and rescue.
    pub location: String,
    pub path: String,
}

/// `PendingRemoval::location` for the central library, as opposed to an agent's
/// deployed copy.
pub const LIBRARY_LOCATION: &str = "library";

enum UpdateOutcome {
    /// The fetched tree no longer has the skill (sm-2eo.4); nothing changed.
    SourceGone,
    /// The skill was removed, re-pointed, made local or updated again while
    /// its source was read, so nothing was recorded for it (sm-2eo.4).
    Superseded(AppError),
    Applied {
        content_changed: bool,
    },
    /// Declined, having changed nothing.
    Held {
        pending: Vec<PendingRemoval>,
        approval: String,
        /// Local edits it would replace (sm-69q.4).
        overwrites: crate::core::baseline::OverwriteCheck,
    },
    /// Held over merge conflicts (sm-69q.6), having changed nothing.
    MergeHeld,
}

/// Everything a replacement would take away — from the library and from every
/// eligible copy-mode deployment of this skill.
///
/// `staged` is the tree about to be installed, or `None` when the library keeps
/// what it already has. Even then the deployments are torn down and rebuilt from
/// it, which loses files just as effectively, so they are always checked.
///
/// Compared against the *staged* tree rather than the source it came from: the
/// installer drops `.git` and every symlink, so anything else would report a
/// path as surviving that the swap goes on to remove.
#[cfg(test)]
pub(crate) fn pending_removals_for(
    store: &SkillStore,
    skill: &SkillRecord,
    staged: Option<&Path>,
) -> Result<Vec<PendingRemoval>, AppError> {
    crate::core::target_registry::hermes_profiles::with_wsl_probe_pass(|| {
        let copy_plan = build_copy_resync_preflight_plan(store, &skill.id)?;
        pending_removals_for_with_plan(skill, staged, &copy_plan)
    })
}

fn pending_removals_for_with_plan(
    skill: &SkillRecord,
    staged: Option<&Path>,
    copy_plan: &CopyResyncPreflightPlan,
) -> Result<Vec<PendingRemoval>, AppError> {
    let library = Path::new(&skill.central_path);
    let mut pending = Vec::new();

    if let Some(staged) = staged {
        for path in crate::core::removals::removed_paths(library, staged).map_err(AppError::io)? {
            pending.push(PendingRemoval {
                location: LIBRARY_LOCATION.to_string(),
                path,
            });
        }
    }

    // The `.gitignore` files a copy holds when nobody edited them there: the
    // library's before this update or, on the retry of an update that stopped
    // after the library took the new version, those it replaced (Codex #22).
    let unedited_rules = match staged {
        Some(_) => vec![crate::core::baseline::ignore_manifest_of(library).map_err(AppError::io)?],
        None => crate::core::baseline::replaced_ignore_files(&skill.id).map_err(AppError::io)?,
    };
    let effective_new = staged.unwrap_or(library);
    for target in &copy_plan.eligible_targets {
        let target_path = Path::new(&target.target_path);
        let mut removed = crate::core::removals::removed_paths(target_path, effective_new)
            .map_err(AppError::io)?;
        // With no new version, only the copies that are behind are rewritten.
        let is_rewritten = staged.is_some()
            || !scenario_service::recorded_target_is_current(
                Some(target),
                library,
                target_path,
                sync_engine::SyncMode::Copy,
                skill.content_hash.as_deref(),
            );
        if is_rewritten {
            removed.extend(replaced_target_ignore_files(
                target_path,
                effective_new,
                &unedited_rules,
            )?);
        }
        for path in removed {
            pending.push(PendingRemoval {
                location: target.tool.clone(),
                path,
            });
        }
    }
    Ok(pending)
}

/// The `.gitignore` files of a deployed copy at `target` that were edited
/// there (the copy's file, or its lack of one, matches none of `unedited`)
/// and that rewriting the copy from `new` would replace or bring back
/// (sm-21g, Codex #22). One `new` lacks is a removal already, so only the
/// paths `new` has can be listed. Sorted.
fn replaced_target_ignore_files(
    target: &Path,
    new: &Path,
    unedited: &[crate::core::baseline::IgnoreManifest],
) -> Result<Vec<String>, AppError> {
    use crate::core::baseline::{ignore_manifest_of, BaselineFile};
    fn sha_at<'a>(files: &'a [BaselineFile], path: &str) -> Option<&'a str> {
        files
            .iter()
            .find(|file| file.path == path)
            .map(|file| file.sha256.as_str())
    }
    if !target.is_dir() {
        return Ok(Vec::new());
    }
    let deployed = ignore_manifest_of(target).map_err(AppError::io)?;
    let replaced = ignore_manifest_of(new)
        .map_err(AppError::io)?
        .into_iter()
        .filter(|file| {
            let held = sha_at(&deployed, &file.path);
            held != Some(file.sha256.as_str())
                && unedited
                    .iter()
                    .all(|rules| sha_at(rules, &file.path) != held)
        })
        .map(|file| file.path)
        .collect();
    Ok(replaced)
}

/// A stable name for one exact set of removals at one exact revision.
fn removal_approval_token(revision: &str, pending: &[PendingRemoval]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(revision.as_bytes());
    let mut rows: Vec<String> = pending
        .iter()
        .map(|p| format!("{}\u{0}{}", p.location, p.path))
        .collect();
    rows.sort();
    for row in rows {
        hasher.update(row.as_bytes());
        hasher.update([0]);
    }
    hex::encode(hasher.finalize())
}

/// [`removal_approval_token`] over removals and overwrites together, so one
/// approval answers one exact pair of lists (sm-69q.4). With no overwrites it
/// is exactly the removal token.
fn held_approval_token(
    revision: &str,
    pending: &[PendingRemoval],
    overwrites: &[crate::core::baseline::PendingOverwrite],
) -> String {
    let mut rows = pending.to_vec();
    rows.extend(overwrites.iter().map(|o| PendingRemoval {
        location: format!("overwrite:{}", o.location),
        path: o.path.clone(),
    }));
    removal_approval_token(revision, &rows)
}

/// Stop `action`, which is about to swap the staged tree at `staged` in for
/// `skill`'s library copy, when that would drop ignore rules of the copy or
/// replace a file that no backup holds (sm-21g). With `removals_listed`, a
/// file the staged tree lacks is left to the removal list, which asks first;
/// otherwise deleting one stops it too.
///
/// The library copy is always checked: its content hash counts the files
/// the rules ignore, and a reindex or merged update records it with them
/// in, so a matching hash says nothing about them (AGY BLOCKER-1).
fn ensure_replacement_keeps_local_only(
    action: &str,
    skill: &SkillRecord,
    staged: &Path,
    removals_listed: bool,
) -> Result<(), AppError> {
    use crate::core::skill_update_merge::exposure::{self, CheckFiles};
    let library = Path::new(&skill.central_path);
    let record = crate::core::baseline::load_record(&skill.id).ok().flatten();
    let check = if removals_listed {
        CheckFiles::Replaced
    } else {
        CheckFiles::ReplacedOrDeleted
    };
    exposure::ensure_replacement_keeps_local_only(
        action,
        library,
        staged,
        record
            .as_ref()
            .and_then(|record| record.gitignores.as_deref()),
        record
            .as_ref()
            .map(|record| record.baseline.files.as_slice()),
        check,
    )
    .map_err(|err| AppError::invalid_input(err.to_string()))
}

/// Owns all temporary files for a replacement, including the installer's
/// partial copy. Dropping the guard removes both, even during unwinding.
struct StagedSkill {
    root: PathBuf,
}

impl StagedSkill {
    fn new(central_path: &str) -> Result<Self, AppError> {
        let root = staged_path_for(central_path)?;
        if let Some(parent) = root.parent() {
            std::fs::create_dir_all(parent)?;
        }
        create_owner_only_dir(&root)?;
        Ok(Self { root })
    }

    fn contents(&self) -> PathBuf {
        self.root.join("skill")
    }
}

/// Create the folder a replacement is staged in. It gets copies of the
/// skill's private files too, so on Unix only this user may open it,
/// whatever the skill folder allows (Codex #11). What is swapped in out of
/// it takes the skill folder's own mode ([`keep_folder_mode`]).
#[cfg(unix)]
fn create_owner_only_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new().mode(0o700).create(dir)
}

#[cfg(not(unix))]
fn create_owner_only_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir(dir)
}

impl Drop for StagedSkill {
    fn drop(&mut self) {
        if let Err(error) = remove_path_if_exists(&self.root) {
            log::warn!("could not remove {}: {error}", self.root.display());
        }
    }
}

#[derive(Debug, Serialize)]
pub struct BatchUpdateSkillsResult {
    pub refreshed: usize,
    pub unchanged: usize,
    pub failed: Vec<String>,
    /// Skills left alone because updating would have removed files the new
    /// version does not have. Named so the user can go and look, rather than
    /// wondering why the badge did not clear.
    pub held_back: Vec<String>,
    /// Pinned skills, skipped without trying (sm-69q.5).
    pub pinned: Vec<String>,
    /// Skills whose copy is gone from their source repository; the local
    /// copies are kept (sm-2eo.4).
    pub source_gone: Vec<String>,
    /// Skills whose repository could not be contacted (sm-2eo.4).
    pub source_unreachable: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct BatchDeleteSkillsResult {
    pub deleted: usize,
    pub failed: Vec<String>,
    /// Why a skill was kept rather than deleted (sm-69q.21).
    pub failure_reasons: Vec<crate::core::folder_retire::DeleteFailure>,
}

#[derive(Debug, Serialize)]
pub struct InstallLocalResult {
    pub skill_id: String,
    pub name: String,
}

#[derive(Debug, Serialize)]
pub struct ManagedSkillDto {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub source_type: String,
    pub source_ref: Option<String>,
    pub source_ref_resolved: Option<String>,
    pub source_subpath: Option<String>,
    pub source_branch: Option<String>,
    pub source_revision: Option<String>,
    pub remote_revision: Option<String>,
    pub update_status: String,
    pub last_checked_at: Option<i64>,
    pub last_check_error: Option<String>,
    pub central_path: String,
    pub enabled: bool,
    pub created_at: i64,
    pub updated_at: i64,
    pub status: String,
    pub targets: Vec<TargetDto>,
    /// Unified deployments across all scopes (global agents, agent instances,
    /// project directories, and linked workspaces) (F7).
    pub deployments: Vec<SkillDeploymentDto>,
    pub preset_ids: Vec<String>,
    pub tags: Vec<String>,
    /// Set while the skill is pinned (sm-69q.5).
    pub pin: Option<crate::core::pinning::PinState>,
    /// Watched upstreams a skill whose source is gone could switch to
    /// (sm-2eo.4).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub suggested_sources: Vec<source_state::SourceSuggestion>,
    /// Canonical derived source-pack key (Stage 2 Track 4, B-9).
    pub pack_key: String,
    /// Human-readable canonical source-pack label (Stage 2 Track 4, B-9).
    pub pack_label: String,
    /// Canonical source-pack kind (`repo` | `site` | `local_import` | `local_folder` | `unknown`).
    pub pack_kind: String,
    /// Portable skill curation note from `.skills-manager/fork-curation-note.<id>.json` (B-14).
    pub curation_note: Option<String>,
    /// True when the skill belongs to at least one valid preset (directly or via `preset_includes`, F19).
    pub in_any_preset: bool,
}

#[derive(Debug, Serialize)]
pub struct TargetDto {
    pub id: String,
    pub skill_id: String,
    pub tool: String,
    pub target_path: String,
    pub mode: String,
    pub status: String,
    pub synced_at: Option<i64>,
}

/// Additive unified deployment projection on [`ManagedSkillDto`] covering
/// global agents, agent instances, project directories, and linked workspaces.
#[derive(Debug, Clone, Serialize)]
pub struct SkillDeploymentDto {
    pub id: String,
    pub target_id: String,
    pub target_kind: String,
    pub agent_key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instance_key: Option<String>,
    pub display_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_name: Option<String>,
    pub relative_path: String,
    pub target_path: String,
    pub mode: String,
    pub enabled: bool,
    pub target_enabled: bool,
    pub effectively_enabled: bool,
    pub status: String,
    pub synced_at: Option<i64>,
}

impl From<crate::core::target_registry::SkillDeploymentProjection> for SkillDeploymentDto {
    fn from(proj: crate::core::target_registry::SkillDeploymentProjection) -> Self {
        let effectively_enabled = proj.is_effectively_enabled();
        Self {
            id: proj.id,
            target_id: proj.target_id,
            target_kind: proj.target_kind.as_str().to_string(),
            agent_key: proj.agent_key,
            instance_key: proj.instance_key,
            display_name: proj.display_name,
            project_id: proj.project_id,
            project_name: proj.project_name,
            relative_path: proj.relative_path,
            target_path: proj.target_path,
            mode: proj.mode,
            enabled: proj.enabled,
            target_enabled: proj.target_enabled,
            effectively_enabled,
            status: proj.status,
            synced_at: proj.synced_at,
        }
    }
}

fn group_deployment_projections(
    projections: Vec<crate::core::target_registry::SkillDeploymentProjection>,
) -> HashMap<String, Vec<SkillDeploymentDto>> {
    let mut map: HashMap<String, Vec<SkillDeploymentDto>> = HashMap::new();
    for proj in projections {
        let skill_id = proj.skill_id.clone();
        map.entry(skill_id).or_default().push(proj.into());
    }
    map
}

#[derive(Debug, Serialize)]
pub struct SkillDocumentDto {
    pub skill_id: String,
    pub filename: String,
    pub content: String,
    pub central_path: String,
}

#[derive(Debug, Serialize)]
pub struct SourceSkillDocumentDto {
    pub skill_id: String,
    pub filename: String,
    pub content: String,
    pub source_label: String,
    pub revision: String,
}

/// One file in a skill's central copy, from the same enumeration as the
/// content hash and the source diff (`4186e7f`).
#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct SkillFileDto {
    pub relative_path: String,
    pub size: u64,
    pub executable: bool,
}

/// Read-only preview content for one enumerated skill file (`4186e7f`).
#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct SkillFileContentDto {
    pub relative_path: String,
    /// `"text"` | `"binary"` | `"too_large"`
    pub content_kind: String,
    /// Present only when `content_kind == "text"`.
    pub text: Option<String>,
    pub byte_len: u64,
}

/// Whole-directory diff between the central copy (`original`) and the source
/// (`updated`), covering the same file scope that drives the update badge so
/// the diff can never come back empty while the badge says "update available".
#[derive(Debug, Serialize)]
pub struct SkillSourceDiffDto {
    pub skill_id: String,
    pub source_label: String,
    pub revision: String,
    pub entries: Vec<SkillSourceDiffEntryDto>,
}

#[derive(Debug, Serialize)]
pub struct SkillSourceDiffEntryDto {
    pub relative_path: String,
    /// "added" | "removed" | "modified"
    pub status: String,
    /// "text" | "binary" | "too_large" | "permission_only"
    pub content_kind: String,
    /// Present only when `content_kind == "text"`.
    pub original_text: Option<String>,
    pub updated_text: Option<String>,
    pub executable_before: bool,
    pub executable_after: bool,
}

#[derive(Debug, Clone)]
pub struct InstallSourceMetadata {
    pub source_type: String,
    pub source_ref: Option<String>,
    pub source_ref_resolved: Option<String>,
    pub source_subpath: Option<String>,
    pub source_branch: Option<String>,
    pub source_revision: Option<String>,
    pub remote_revision: Option<String>,
    pub update_status: String,
}

#[derive(Debug, Clone)]
pub struct GitSkillSource {
    pub clone_url: String,
    pub branch: Option<String>,
    pub subpath: Option<String>,
    pub locator_skill_id: Option<String>,
}

#[derive(Debug, serde::Serialize)]
pub struct GitSkillPreview {
    /// Path relative to the resolved scan root, using `/` separators. Stable key.
    pub rel_path: String,
    pub name: String,
    pub description: Option<String>,
}

#[derive(Debug, serde::Serialize)]
pub struct GitPreviewResult {
    pub temp_dir: String,
    pub skills: Vec<GitSkillPreview>,
}

#[derive(Debug, serde::Deserialize)]
pub struct SkillInstallItem {
    pub rel_path: String,
    pub name: String,
}

struct CancelRegistrationGuard {
    registry: Arc<InstallCancelRegistry>,
    key: String,
}

impl CancelRegistrationGuard {
    fn new(registry: Arc<InstallCancelRegistry>, key: String) -> Self {
        Self { registry, key }
    }
}

impl Drop for CancelRegistrationGuard {
    fn drop(&mut self) {
        self.registry.remove(&self.key);
    }
}

static GET_MANAGED_SKILLS_FIRST_CALL: AtomicBool = AtomicBool::new(true);

/// Best-effort loader for skill curation notes used by `ManagedSkillDto` list
/// views so a single malformed note file logs a warning instead of white-screening
/// `MySkills` (`sm-9ts.2`).
fn load_skill_curation_notes_best_effort() -> std::collections::HashMap<String, String> {
    match crate::core::curation_notes::list_curation_notes_with_diagnostics(Some(
        crate::core::curation_notes::CurationNoteScope::Skill,
    )) {
        Ok((records, diagnostics)) => {
            for diag in diagnostics {
                log::warn!("get_managed_skills: {diag}");
            }
            records
                .into_iter()
                .map(|rec| (rec.target_key, rec.note))
                .collect()
        }
        Err(err) => {
            log::warn!("get_managed_skills: failed to load skill curation notes: {err:#}");
            std::collections::HashMap::new()
        }
    }
}

pub fn get_managed_skills_internal(store: &SkillStore) -> Result<Vec<ManagedSkillDto>, AppError> {
    let start = Instant::now();
    crate::commands::projects::ensure_projects_reconciled_if_needed(store);
    let skills = store.get_all_skills().map_err(AppError::db)?;
    let all_targets = store.get_all_targets().map_err(AppError::db)?;
    let deployments_map = group_deployment_projections(
        store
            .list_all_skill_deployment_projections()
            .map_err(AppError::db)?,
    );
    let tags_map = store.get_tags_map().map_err(AppError::db)?;
    let in_any_preset_ids =
        crate::core::packs::compute_skills_in_any_preset(store).map_err(AppError::db)?;
    let curation_notes_map = load_skill_curation_notes_best_effort();
    let count = skills.len();
    let dtos: Vec<ManagedSkillDto> = skills
        .into_iter()
        .map(|skill| {
            let deployments = deployments_map
                .get(&skill.id)
                .cloned()
                .unwrap_or_default();
            let in_any_preset = in_any_preset_ids.contains(&skill.id);
            let curation_note = curation_notes_map.get(&skill.id).cloned();
            managed_skill_to_dto(
                store,
                skill,
                &all_targets,
                deployments,
                &tags_map,
                in_any_preset,
                curation_note,
            )
        })
        .collect();
    let elapsed_ms = start.elapsed().as_millis();
    if should_log_first_or_slow(&GET_MANAGED_SKILLS_FIRST_CALL, elapsed_ms, 100) {
        log::info!("get_managed_skills: {count} skills in {elapsed_ms} ms");
    }
    Ok(dtos)
}

#[tauri::command]
pub async fn get_managed_skills(
    store: State<'_, Arc<SkillStore>>,
) -> Result<Vec<ManagedSkillDto>, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || get_managed_skills_internal(&store)).await?
}

#[tauri::command]
pub async fn get_skills_for_preset(
    preset_id: String,
    store: State<'_, Arc<SkillStore>>,
) -> Result<Vec<ManagedSkillDto>, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        crate::commands::projects::ensure_projects_reconciled_if_needed(&store);
        let skills = store
            .get_skills_for_scenario(&preset_id)
            .map_err(AppError::db)?;
        let all_targets = store.get_all_targets().map_err(AppError::db)?;
        let deployments_map = group_deployment_projections(
            store
                .list_all_skill_deployment_projections()
                .map_err(AppError::db)?,
        );
        let tags_map = store.get_tags_map().map_err(AppError::db)?;
        let in_any_preset_ids =
            crate::core::packs::compute_skills_in_any_preset(&store).map_err(AppError::db)?;
        let curation_notes_map = load_skill_curation_notes_best_effort();

        Ok(skills
            .into_iter()
            .map(|skill| {
                let deployments = deployments_map
                    .get(&skill.id)
                    .cloned()
                    .unwrap_or_default();
                let in_any_preset = in_any_preset_ids.contains(&skill.id);
                let curation_note = curation_notes_map.get(&skill.id).cloned();
                managed_skill_to_dto(
                    &store,
                    skill,
                    &all_targets,
                    deployments,
                    &tags_map,
                    in_any_preset,
                    curation_note,
                )
            })
            .collect())
    })
    .await?
}

#[tauri::command]
pub async fn get_skill_document(
    skill_id: String,
    store: State<'_, Arc<SkillStore>>,
) -> Result<SkillDocumentDto, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let skill = store
            .get_skill_by_id(&skill_id)
            .map_err(AppError::db)?
            .ok_or_else(|| AppError::not_found("Skill not found"))?;

        let (filename, content) = read_skill_document_from_dir(Path::new(&skill.central_path))?;

        Ok(SkillDocumentDto {
            skill_id,
            filename,
            content,
            central_path: skill.central_path,
        })
    })
    .await?
}

#[tauri::command]
pub async fn get_source_skill_document(
    skill_id: String,
    store: State<'_, Arc<SkillStore>>,
) -> Result<SourceSkillDocumentDto, AppError> {
    let store = store.inner().clone();
    let proxy_url = store.proxy_url();
    tauri::async_runtime::spawn_blocking(move || {
        let skill = store
            .get_skill_by_id(&skill_id)
            .map_err(AppError::db)?
            .ok_or_else(|| AppError::not_found("Skill not found"))?;

        if matches!(skill.source_type.as_str(), "local" | "import") {
            let source_path = skill.source_ref.as_ref().ok_or_else(|| {
                AppError::not_found("Local skill is missing its original source path")
            })?;
            let source_dir = PathBuf::from(source_path);
            if !source_dir.exists() {
                return Err(AppError::not_found("Original source path no longer exists"));
            }
            let (filename, content) = read_skill_document_from_dir(&source_dir)?;
            return Ok(SourceSkillDocumentDto {
                skill_id,
                filename,
                content,
                source_label: source_label_for_skill(&skill),
                revision: "workspace".to_string(),
            });
        }

        if !matches!(skill.source_type.as_str(), "git" | "skillssh") {
            return Err(AppError::invalid_input(
                "Skill does not support source diff preview",
            ));
        }

        let git_source = git_source_from_skill(&skill)?;
        git_fetcher::validate_git_url(&git_source.clone_url).map_err(AppError::git)?;
        let remote_revision = git_fetcher::resolve_remote_revision(
            &git_source.clone_url,
            git_source.branch.as_deref(),
            proxy_url.as_deref(),
        )
        .map_err(AppError::git)?;

        let temp_dir = git_fetcher::clone_repo_ref_scoped(
            &git_source.clone_url,
            git_source.branch.as_deref(),
            git_source.subpath.as_deref(),
            None,
            proxy_url.as_deref(),
            None,
        )
        .map_err(AppError::classify_git_error)?;

        let result = (|| -> Result<SourceSkillDocumentDto, AppError> {
            git_fetcher::checkout_revision(&temp_dir, &remote_revision).map_err(AppError::git)?;
            let skill_dir = resolve_skill_dir(
                &temp_dir,
                git_source.subpath.as_deref(),
                git_source.locator_skill_id.as_deref(),
            )?;
            let (filename, content) = read_skill_document_from_dir(&skill_dir)?;

            Ok(SourceSkillDocumentDto {
                skill_id,
                filename,
                content,
                source_label: source_label_for_skill(&skill),
                revision: remote_revision,
            })
        })();

        git_fetcher::cleanup_temp(&temp_dir);
        result
    })
    .await?
}

fn skill_central_dir(store: &SkillStore, skill_id: &str) -> Result<PathBuf, AppError> {
    let skill = store
        .get_skill_by_id(skill_id)
        .map_err(AppError::db)?
        .ok_or_else(|| AppError::not_found("Skill not found"))?;
    Ok(PathBuf::from(skill.central_path))
}

/// Validate a skill directory through the component-aware non-waking resolver
/// so neither direct stopped-WSL roots nor local symlink/junction aliases into
/// an offline destination can trigger OS probes (`CODEX-W10-W1-2`, `AGY-W10-W1-3`).
fn resolve_skill_dir_non_waking(dir: &Path) -> Result<PathBuf, AppError> {
    match skill_identity::resolve_path_non_waking(dir, true, false) {
        skill_identity::NonWakingPathStatus::Resolved {
            resolved_path,
            is_dir: true,
            ..
        } => {
            let meta = std::fs::symlink_metadata(&resolved_path).map_err(|e| {
                AppError::io(format!(
                    "Failed to inspect skill directory {}: {e}",
                    resolved_path.display()
                ))
            })?;
            if crate::core::curation_notes::is_symlink_or_reparse(&meta) || !meta.is_dir() {
                return Err(AppError::invalid_input(format!(
                    "Skill folder is not a regular directory: {}",
                    dir.display()
                )));
            }
            Ok(resolved_path)
        }
        skill_identity::NonWakingPathStatus::UnavailableOffline { reason } => {
            Err(AppError::invalid_input(format!(
                "Folder is on an offline or stopped WSL path ({reason}): {}",
                dir.display()
            )))
        }
        _ => Err(AppError::invalid_input(format!(
            "Folder does not exist: {}",
            dir.display()
        ))),
    }
}

fn list_skill_files_in(dir: &Path) -> Result<Vec<SkillFileDto>, AppError> {
    let resolved = resolve_skill_dir_non_waking(dir)?;
    Ok(crate::core::content_hash::list_content_files(&resolved)
        .into_iter()
        .map(|entry| SkillFileDto {
            size: std::fs::symlink_metadata(&entry.path)
                .map(|m| m.len())
                .unwrap_or(0),
            executable: entry.is_executable(),
            relative_path: entry.relative_path,
        })
        .collect())
}

#[cfg(test)]
std::thread_local! {
    /// Optional test hook invoked right after enumeration and before opening
    /// a skill file in `read_skill_file_in` to simulate concurrent directory
    /// swap or file growth (`CODEX-W10-W1-1`).
    static TEST_BEFORE_SKILL_FILE_OPEN: std::cell::RefCell<Option<Box<dyn FnOnce(&Path)>>> =
        const { std::cell::RefCell::new(None) };
    /// Optional test hook invoked AFTER pre-open ancestor checks and immediately
    /// BEFORE opening the leaf file, exercising the pathname TOCTOU window (`CODEX-W10-W1-1`).
    static TEST_BEFORE_SKILL_LEAF_OPEN: std::cell::RefCell<Option<Box<dyn FnOnce(&Path)>>> =
        const { std::cell::RefCell::new(None) };
    static TEST_AFTER_SKILL_FILE_OPEN: std::cell::RefCell<Option<Box<dyn FnOnce(&Path)>>> =
        const { std::cell::RefCell::new(None) };
}

fn validate_relative_path_components(
    relative_path: &str,
    reject_backslash: bool,
) -> Option<Vec<&str>> {
    if relative_path.is_empty() || relative_path.contains('\0') {
        return None;
    }
    let components: Vec<&str> = relative_path.split('/').collect();
    if components.is_empty()
        || components.iter().any(|seg| {
            seg.is_empty()
                || *seg == "."
                || *seg == ".."
                || (reject_backslash && seg.contains('\\'))
        })
    {
        return None;
    }
    Some(components)
}

#[cfg(windows)]
fn windows_final_path_by_handle(file: &std::fs::File) -> std::io::Result<String> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFinalPathNameByHandleW, FILE_NAME_NORMALIZED, VOLUME_NAME_DOS,
    };

    let handle = file.as_raw_handle() as _;
    let flags = VOLUME_NAME_DOS | FILE_NAME_NORMALIZED;
    let mut cap: usize = 260;
    loop {
        let mut buf = vec![0u16; cap];
        // SAFETY: `handle` is borrowed from a live `std::fs::File` and `buf`
        // has `cap` writable `u16` elements for the duration of the call.
        let written = unsafe { GetFinalPathNameByHandleW(handle, buf.as_mut_ptr(), cap as u32, flags) };
        if written == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let written_usize = written as usize;
        if written_usize < cap {
            buf.truncate(written_usize);
            return Ok(String::from_utf16_lossy(&buf));
        }
        cap = written_usize + 1;
    }
}

#[cfg(windows)]
fn windows_final_path_matches_relative(
    root_final: &str,
    leaf_final: &str,
    components: &[&str],
) -> bool {
    let norm = |s: &str| {
        let stripped = s.strip_prefix(r"\\?\").unwrap_or(s);
        stripped.trim_end_matches('\\').to_ascii_lowercase()
    };
    let root_norm = norm(root_final);
    let leaf_norm = norm(leaf_final);
    let expected_tail = components.join("\\").to_ascii_lowercase();
    let expected_full = format!("{root_norm}\\{expected_tail}");
    leaf_norm == expected_full
}

#[cfg(unix)]
fn open_contained_regular_file_no_follow(
    root: &Path,
    relative_path: &str,
) -> Result<(std::fs::File, std::fs::Metadata), AppError> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd};

    let components = validate_relative_path_components(relative_path, false).ok_or_else(|| {
        AppError::not_found(format!("File not found in skill: {relative_path}"))
    })?;

    let root_cstr = CString::new(root.as_os_str().as_bytes())
        .map_err(|_| AppError::invalid_input("Skill root contains NUL byte"))?;
    let dir_flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: `root_cstr` is a valid NUL-terminated path string.
    let raw_root_fd = unsafe { libc::open(root_cstr.as_ptr(), dir_flags) };
    if raw_root_fd < 0 {
        let err = std::io::Error::last_os_error();
        return Err(if err.raw_os_error() == Some(libc::ELOOP) || err.raw_os_error() == Some(libc::ENOTDIR) {
            AppError::invalid_input(format!(
                "Skill root is not a regular directory: {}",
                root.display()
            ))
        } else {
            AppError::io(format!("Failed to open skill root: {err}"))
        });
    }
    // SAFETY: `raw_root_fd` was just returned as a fresh owned fd by `libc::open`.
    let mut current_dir = unsafe { OwnedFd::from_raw_fd(raw_root_fd) };

    for dir_seg in &components[..components.len() - 1] {
        let seg_cstr = CString::new(dir_seg.as_bytes()).map_err(|_| {
            AppError::not_found(format!("File not found in skill: {relative_path}"))
        })?;
        // SAFETY: `current_dir` is a live directory fd and `seg_cstr` is NUL-terminated.
        let next_raw = unsafe { libc::openat(current_dir.as_raw_fd(), seg_cstr.as_ptr(), dir_flags) };
        if next_raw < 0 {
            let err = std::io::Error::last_os_error();
            return Err(if err.raw_os_error() == Some(libc::ELOOP) || err.raw_os_error() == Some(libc::ENOTDIR) {
                AppError::invalid_input(format!(
                    "Refusing to traverse symlink or non-directory ancestor in skill: {relative_path}"
                ))
            } else {
                AppError::io(format!("Failed to traverse {relative_path}: {err}"))
            });
        }
        // SAFETY: `next_raw` is a fresh owned fd returned by `libc::openat`.
        current_dir = unsafe { OwnedFd::from_raw_fd(next_raw) };
    }

    #[cfg(test)]
    TEST_BEFORE_SKILL_LEAF_OPEN.with(|slot| {
        if let Some(hook) = slot.borrow_mut().take() {
            hook(root);
        }
    });

    let leaf_cstr = CString::new(components[components.len() - 1].as_bytes()).map_err(|_| {
        AppError::not_found(format!("File not found in skill: {relative_path}"))
    })?;
    let leaf_flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: `current_dir` is the anchored parent directory fd and `leaf_cstr` is NUL-terminated.
    let leaf_raw = unsafe { libc::openat(current_dir.as_raw_fd(), leaf_cstr.as_ptr(), leaf_flags) };
    if leaf_raw < 0 {
        let err = std::io::Error::last_os_error();
        return Err(if err.raw_os_error() == Some(libc::ELOOP) {
            AppError::invalid_input(format!(
                "Refusing to read symlink in skill: {relative_path}"
            ))
        } else {
            AppError::io(format!("Failed to open {relative_path}: {err}"))
        });
    }
    // SAFETY: `leaf_raw` is a fresh owned fd returned by `libc::openat`.
    let file = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(leaf_raw) });
    let handle_meta = file
        .metadata()
        .map_err(|e| AppError::io(format!("Failed to inspect {relative_path}: {e}")))?;
    if crate::core::curation_notes::is_symlink_or_reparse(&handle_meta) || !handle_meta.is_file() {
        return Err(AppError::invalid_input(format!(
            "Refusing to read non-regular file in skill: {relative_path}"
        )));
    }
    Ok((file, handle_meta))
}

#[cfg(windows)]
fn open_contained_regular_file_no_follow(
    root: &Path,
    relative_path: &str,
) -> Result<(std::fs::File, std::fs::Metadata), AppError> {
    use std::fs::OpenOptions;
    use std::os::windows::fs::OpenOptionsExt;

    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

    let components = validate_relative_path_components(relative_path, true).ok_or_else(|| {
        AppError::not_found(format!("File not found in skill: {relative_path}"))
    })?;

    // Open `root` as a non-reparse directory handle to anchor canonical
    // containment verification via `GetFinalPathNameByHandleW` (`CODEX-W10-W1-1`).
    let root_handle = OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(root)
        .map_err(|e| AppError::io(format!("Failed to open skill root: {e}")))?;
    let root_meta = root_handle
        .metadata()
        .map_err(|e| AppError::io(format!("Failed to inspect skill root: {e}")))?;
    if crate::core::curation_notes::is_symlink_or_reparse(&root_meta) || !root_meta.is_dir() {
        return Err(AppError::invalid_input(format!(
            "Skill root is not a regular directory: {}",
            root.display()
        )));
    }
    let root_final = windows_final_path_by_handle(&root_handle)
        .map_err(|e| AppError::io(format!("Failed to resolve skill root handle path: {e}")))?;
    let root_pid = skill_identity::physical_entry_id_from_file(&root_handle)
        .ok_or_else(|| AppError::io("Failed to obtain skill root physical identity"))?;

    let mut cursor = root.to_path_buf();
    let mut ancestor_checks: Vec<(PathBuf, skill_identity::PhysicalEntryId)> =
        Vec::with_capacity(components.len().saturating_sub(1));
    for dir_seg in &components[..components.len() - 1] {
        cursor.push(dir_seg);
        let meta = std::fs::symlink_metadata(&cursor)
            .map_err(|e| AppError::io(format!("Failed to inspect {relative_path}: {e}")))?;
        if crate::core::curation_notes::is_symlink_or_reparse(&meta) || !meta.is_dir() {
            return Err(AppError::invalid_input(format!(
                "Refusing to traverse symlink or non-directory ancestor in skill: {relative_path}"
            )));
        }
        let pid = skill_identity::physical_entry_id_no_follow(&cursor).ok_or_else(|| {
            AppError::invalid_input(format!(
                "Failed to verify ancestor identity in skill: {relative_path}"
            ))
        })?;
        ancestor_checks.push((cursor.clone(), pid));
    }

    cursor.push(components[components.len() - 1]);

    #[cfg(test)]
    TEST_BEFORE_SKILL_LEAF_OPEN.with(|slot| {
        if let Some(hook) = slot.borrow_mut().take() {
            hook(root);
        }
    });

    let file = OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(&cursor)
        .map_err(|e| AppError::io(format!("Failed to open {relative_path}: {e}")))?;
    let handle_meta = file
        .metadata()
        .map_err(|e| AppError::io(format!("Failed to inspect {relative_path}: {e}")))?;
    if crate::core::curation_notes::is_symlink_or_reparse(&handle_meta) || !handle_meta.is_file() {
        return Err(AppError::invalid_input(format!(
            "Refusing to read non-regular file in skill: {relative_path}"
        )));
    }

    // Post-open containment check: confirm the opened kernel file handle lives
    // strictly inside `root_handle`'s canonical path at the exact relative tail,
    // and re-verify every ancestor + leaf physical identity (`CODEX-W10-W1-1`).
    let leaf_final = windows_final_path_by_handle(&file)
        .map_err(|e| AppError::io(format!("Failed to resolve handle path for {relative_path}: {e}")))?;
    if !windows_final_path_matches_relative(&root_final, &leaf_final, &components) {
        return Err(AppError::invalid_input(format!(
            "Refusing to read {relative_path}: opened file handle escaped skill root"
        )));
    }

    let post_root_meta = std::fs::symlink_metadata(root)
        .map_err(|e| AppError::io(format!("Failed to re-verify skill root: {e}")))?;
    if crate::core::curation_notes::is_symlink_or_reparse(&post_root_meta)
        || !post_root_meta.is_dir()
        || skill_identity::physical_entry_id_no_follow(root) != Some(root_pid)
    {
        return Err(AppError::invalid_input(format!(
            "Skill root changed concurrently while opening {relative_path}"
        )));
    }

    for (ancestor_path, expected_pid) in &ancestor_checks {
        let post_meta = std::fs::symlink_metadata(ancestor_path)
            .map_err(|e| AppError::io(format!("Failed to re-verify {relative_path}: {e}")))?;
        if crate::core::curation_notes::is_symlink_or_reparse(&post_meta)
            || !post_meta.is_dir()
            || skill_identity::physical_entry_id_no_follow(ancestor_path) != Some(*expected_pid)
        {
            return Err(AppError::invalid_input(format!(
                "Ancestor directory changed concurrently while opening {relative_path}"
            )));
        }
    }

    let leaf_handle_pid = skill_identity::physical_entry_id_from_file(&file)
        .ok_or_else(|| AppError::io(format!("Failed to inspect handle identity for {relative_path}")))?;
    if skill_identity::physical_entry_id_no_follow(&cursor) != Some(leaf_handle_pid) {
        return Err(AppError::invalid_input(format!(
            "File changed concurrently while opening {relative_path}"
        )));
    }

    Ok((file, handle_meta))
}

/// Reads only a file the content enumeration returned, looked up by exact
/// `relative_path`, with no-follow component containment and a handle-bounded
/// `Read::take(MAX_DIFF_FILE_BYTES + 1)` read (`4186e7f`, `CODEX-W10-W1-1`,
/// `CODEX-W10-W1-2`, `AGY-W10-W1-3`).
fn read_skill_file_in(dir: &Path, relative_path: &str) -> Result<SkillFileContentDto, AppError> {
    use std::io::Read;

    let resolved = resolve_skill_dir_non_waking(dir)?;
    let entry = crate::core::content_hash::list_content_files(&resolved)
        .into_iter()
        .find(|entry| entry.relative_path == relative_path)
        .ok_or_else(|| AppError::not_found(format!("File not found in skill: {relative_path}")))?;

    #[cfg(test)]
    TEST_BEFORE_SKILL_FILE_OPEN.with(|slot| {
        if let Some(hook) = slot.borrow_mut().take() {
            hook(&resolved);
        }
    });

    let (file, handle_meta) = open_contained_regular_file_no_follow(&resolved, &entry.relative_path)?;

    // Judge size from the open handle before reading so oversized files are never loaded.
    let initial_len = handle_meta.len();
    if initial_len > MAX_DIFF_FILE_BYTES as u64 {
        return Ok(SkillFileContentDto {
            relative_path: entry.relative_path,
            content_kind: "too_large".into(),
            text: None,
            byte_len: initial_len,
        });
    }

    #[cfg(test)]
    TEST_AFTER_SKILL_FILE_OPEN.with(|slot| {
        if let Some(hook) = slot.borrow_mut().take() {
            hook(&resolved);
        }
    });

    let mut bytes = Vec::with_capacity((initial_len as usize).min(MAX_DIFF_FILE_BYTES));
    (&file)
        .take((MAX_DIFF_FILE_BYTES as u64) + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| AppError::io(format!("Failed to read {relative_path}: {e}")))?;

    if bytes.len() > MAX_DIFF_FILE_BYTES {
        return Ok(SkillFileContentDto {
            relative_path: entry.relative_path,
            content_kind: "too_large".into(),
            text: None,
            byte_len: initial_len.max(bytes.len() as u64),
        });
    }

    let byte_len = bytes.len() as u64;
    let (kind, text) = classify_diff_bytes(Some(bytes));
    Ok(SkillFileContentDto {
        relative_path: entry.relative_path,
        content_kind: kind.into(),
        text,
        byte_len,
    })
}

fn reveal_skill_folder_with<F>(
    store: &SkillStore,
    skill_id: &str,
    reveal_fn: F,
) -> Result<(), AppError>
where
    F: FnOnce(&Path) -> Result<(), AppError>,
{
    let path = skill_central_dir(store, skill_id)?;
    let resolved = resolve_skill_dir_non_waking(&path)?;
    reveal_fn(&resolved)
}

#[tauri::command]
pub async fn list_skill_files(
    skill_id: String,
    store: State<'_, Arc<SkillStore>>,
) -> Result<Vec<SkillFileDto>, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let dir = skill_central_dir(&store, &skill_id)?;
        list_skill_files_in(&dir)
    })
    .await?
}

#[tauri::command]
pub async fn read_skill_file(
    skill_id: String,
    relative_path: String,
    store: State<'_, Arc<SkillStore>>,
) -> Result<SkillFileContentDto, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let dir = skill_central_dir(&store, &skill_id)?;
        read_skill_file_in(&dir, &relative_path)
    })
    .await?
}

/// Shows the skill's central copy in the system file manager. The path comes
/// strictly from the skill id in SQLite, never from the frontend (`4186e7f`).
#[tauri::command]
pub async fn reveal_skill_folder(
    skill_id: String,
    store: State<'_, Arc<SkillStore>>,
) -> Result<(), AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        reveal_skill_folder_with(&store, &skill_id, |path| {
            // explorer.exe exits non-zero even when it succeeds, so platform
            // exit handling is delegated to `file_manager::exit_is_failure`.
            let status = file_manager::reveal_item(path).map_err(AppError::io)?;
            if file_manager::exit_is_failure(status.success()) {
                return Err(AppError::io(format!(
                    "File manager exited with status: {status}"
                )));
            }
            Ok(())
        })
    })
    .await?
}

/// Files larger than this are flagged but not sent to the frontend — the
/// line diff is O(n²), so previewing a huge file would hang the UI.
const MAX_DIFF_FILE_BYTES: usize = 256 * 1024;

/// Classify a file's bytes for diffing: oversized and binary files get a
/// summary row instead of a text body.
fn classify_diff_bytes(bytes: Option<Vec<u8>>) -> (&'static str, Option<String>) {
    match bytes {
        Some(b) if b.len() > MAX_DIFF_FILE_BYTES => ("too_large", None),
        Some(b) if b.contains(&0) => ("binary", None),
        Some(b) => match String::from_utf8(b) {
            Ok(text) => ("text", Some(text)),
            Err(_) => ("binary", None),
        },
        None => ("binary", None),
    }
}

/// Diff the whole content scope of two skill directories. `original_dir` is
/// the central copy (old), `updated_dir` is the source (new). Uses the same
/// file enumeration as the hash so it reports exactly what flips the badge.
pub(crate) fn build_source_diff_entries(
    original_dir: &Path,
    updated_dir: &Path,
) -> Vec<SkillSourceDiffEntryDto> {
    use crate::core::content_hash::{self, ContentEntry};
    use std::collections::BTreeMap;

    let index = |dir: &Path| -> BTreeMap<String, ContentEntry> {
        content_hash::list_content_files(dir)
            .into_iter()
            .map(|e| (e.relative_path.clone(), e))
            .collect()
    };
    let original = index(original_dir);
    let updated = index(updated_dir);

    let mut keys: Vec<&String> = original.keys().chain(updated.keys()).collect();
    keys.sort();
    keys.dedup();

    let mut entries = Vec::new();
    for key in keys {
        match (original.get(key), updated.get(key)) {
            (None, Some(u)) => {
                let (kind, text) = classify_diff_bytes(std::fs::read(&u.path).ok());
                entries.push(SkillSourceDiffEntryDto {
                    relative_path: key.clone(),
                    status: "added".into(),
                    content_kind: kind.into(),
                    original_text: None,
                    updated_text: text,
                    executable_before: false,
                    executable_after: u.is_executable(),
                });
            }
            (Some(o), None) => {
                let (kind, text) = classify_diff_bytes(std::fs::read(&o.path).ok());
                entries.push(SkillSourceDiffEntryDto {
                    relative_path: key.clone(),
                    status: "removed".into(),
                    content_kind: kind.into(),
                    original_text: text,
                    updated_text: None,
                    executable_before: o.is_executable(),
                    executable_after: false,
                });
            }
            (Some(o), Some(u)) => {
                let o_bytes = std::fs::read(&o.path).ok();
                let u_bytes = std::fs::read(&u.path).ok();
                let exec_before = o.is_executable();
                let exec_after = u.is_executable();
                let bytes_equal = o_bytes.is_some() && o_bytes == u_bytes;

                if bytes_equal {
                    if exec_before == exec_after {
                        continue; // unchanged — must match the hash's verdict
                    }
                    entries.push(SkillSourceDiffEntryDto {
                        relative_path: key.clone(),
                        status: "modified".into(),
                        content_kind: "permission_only".into(),
                        original_text: None,
                        updated_text: None,
                        executable_before: exec_before,
                        executable_after: exec_after,
                    });
                    continue;
                }

                let (o_kind, o_text) = classify_diff_bytes(o_bytes);
                let (u_kind, u_text) = classify_diff_bytes(u_bytes);
                let (kind, original_text, updated_text) = if o_kind == "text" && u_kind == "text" {
                    ("text", o_text, u_text)
                } else if o_kind == "too_large" || u_kind == "too_large" {
                    ("too_large", None, None)
                } else {
                    ("binary", None, None)
                };
                entries.push(SkillSourceDiffEntryDto {
                    relative_path: key.clone(),
                    status: "modified".into(),
                    content_kind: kind.into(),
                    original_text,
                    updated_text,
                    executable_before: exec_before,
                    executable_after: exec_after,
                });
            }
            (None, None) => {}
        }
    }

    entries
}

#[tauri::command]
pub async fn get_skill_source_diff(
    skill_id: String,
    store: State<'_, Arc<SkillStore>>,
) -> Result<SkillSourceDiffDto, AppError> {
    let store = store.inner().clone();
    let proxy_url = store.proxy_url();
    tauri::async_runtime::spawn_blocking(move || {
        skill_source_diff_internal(&store, skill_id, proxy_url.as_deref())
    })
    .await?
}

/// The library copy against the latest source: what `get_skill_source_diff`
/// shows in the app and `skills diff --upstream` prints (sm-69q.5).
pub fn skill_source_diff_internal(
    store: &SkillStore,
    skill_id: String,
    proxy_url: Option<&str>,
) -> Result<SkillSourceDiffDto, AppError> {
    // A block, so the body keeps the indentation it had inside the closure.
    {
        let skill = store
            .get_skill_by_id(&skill_id)
            .map_err(AppError::db)?
            .ok_or_else(|| AppError::not_found("Skill not found"))?;

        let central_dir = PathBuf::from(&skill.central_path);
        let source_label = source_label_for_skill(&skill);

        if matches!(skill.source_type.as_str(), "local" | "import") {
            let source_path = skill.source_ref.as_ref().ok_or_else(|| {
                AppError::not_found("Local skill is missing its original source path")
            })?;
            let source_dir = PathBuf::from(source_path);
            if !source_dir.exists() {
                return Err(AppError::not_found("Original source path no longer exists"));
            }
            let entries = build_source_diff_entries(&central_dir, &source_dir);
            return Ok(SkillSourceDiffDto {
                skill_id,
                source_label,
                revision: "workspace".to_string(),
                entries,
            });
        }

        if !matches!(skill.source_type.as_str(), "git" | "skillssh") {
            return Err(AppError::invalid_input(
                "Skill does not support source diff preview",
            ));
        }

        let git_source = git_source_from_skill(&skill)?;
        git_fetcher::validate_git_url(&git_source.clone_url).map_err(AppError::git)?;
        let remote_revision = git_fetcher::resolve_remote_revision(
            &git_source.clone_url,
            git_source.branch.as_deref(),
            proxy_url,
        )
        .map_err(AppError::git)?;

        let temp_dir = git_fetcher::clone_repo_ref_scoped(
            &git_source.clone_url,
            git_source.branch.as_deref(),
            git_source.subpath.as_deref(),
            None,
            proxy_url,
            None,
        )
        .map_err(AppError::classify_git_error)?;

        let result = (|| -> Result<SkillSourceDiffDto, AppError> {
            git_fetcher::checkout_revision(&temp_dir, &remote_revision).map_err(AppError::git)?;
            let skill_dir = resolve_skill_dir(
                &temp_dir,
                git_source.subpath.as_deref(),
                git_source.locator_skill_id.as_deref(),
            )?;
            let entries = build_source_diff_entries(&central_dir, &skill_dir);
            Ok(SkillSourceDiffDto {
                skill_id,
                source_label,
                revision: remote_revision,
                entries,
            })
        })();

        git_fetcher::cleanup_temp(&temp_dir);
        result
    }
}

fn read_skill_document_from_dir(dir: &Path) -> Result<(String, String), AppError> {
    let candidates = [
        "SKILL.md",
        "skill.md",
        "CLAUDE.md",
        "claude.md",
        "README.md",
        "readme.md",
    ];

    for name in &candidates {
        let path = dir.join(name);
        if path.exists() {
            let content = std::fs::read_to_string(&path)?;
            return Ok((name.to_string(), content));
        }
    }

    for e in WalkDir::new(dir).max_depth(4).into_iter().flatten() {
        let fname = e.file_name().to_string_lossy();
        if candidates.contains(&fname.as_ref()) {
            let content = std::fs::read_to_string(e.path())?;
            return Ok((fname.to_string(), content));
        }
    }

    Err(AppError::not_found("No documentation file found"))
}

fn source_label_for_skill(skill: &SkillRecord) -> String {
    match skill.source_type.as_str() {
        "skillssh" => "skills.sh".to_string(),
        "git" => "Git".to_string(),
        "local" => "Local".to_string(),
        "import" => "Imported".to_string(),
        other => other.to_string(),
    }
}

#[tauri::command]
pub async fn delete_managed_skill(
    skill_id: String,
    store: State<'_, Arc<SkillStore>>,
) -> Result<(), AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let result = delete_managed_skills_by_ids(&store, &[skill_id.clone()])?;
        if result.deleted == 0 {
            return Err(crate::core::folder_retire::single_delete_error(
                &skill_id,
                &result.failure_reasons,
            ));
        }
        Ok(())
    })
    .await?
}

#[tauri::command]
pub async fn delete_managed_skills(
    skill_ids: Vec<String>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<BatchDeleteSkillsResult, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || delete_managed_skills_by_ids(&store, &skill_ids))
        .await?
}

pub fn delete_managed_skills_by_ids(
    store: &SkillStore,
    skill_ids: &[String],
) -> Result<BatchDeleteSkillsResult, AppError> {
    sync_metadata::with_repo_lock("delete skills", || {
        let mut deleted = 0;
        let mut deleted_ids = Vec::new();
        let mut failed = Vec::new();
        let mut failure_reasons = Vec::new();

        for skill_id in skill_ids {
            let Some(skill) = store.get_skill_by_id(skill_id)? else {
                store.log_audit(
                    AuditDraft::new("remove")
                        .skill(skill_id.clone(), "")
                        .fail("not found"),
                );
                failed.push(skill_id.clone());
                continue;
            };

            let central = match library_dir(&skill.central_path) {
                Ok(path) => path,
                Err(error) => {
                    let reason = error.message;
                    store.log_audit(
                        AuditDraft::new("remove")
                            .skill(skill_id.clone(), skill.name.clone())
                            .fail(reason.clone()),
                    );
                    failure_reasons.push(crate::core::folder_retire::DeleteFailure {
                        skill_id: skill_id.clone(),
                        reason,
                    });
                    failed.push(skill_id.clone());
                    continue;
                }
            };
            // Retire before deleting deployments or the record (sm-69q.21).
            let retired = match crate::core::folder_retire::retire(&central) {
                Ok(retired) => retired,
                Err(e) => {
                    failed.push(skill_id.clone());
                    failure_reasons.push(crate::core::folder_retire::kept_failure(
                        store,
                        skill_id,
                        &skill.name,
                        &e,
                    ));
                    continue;
                }
            };

            let targets = store.get_targets_for_skill(skill_id)?;
            for target in &targets {
                sync_engine::remove_recorded_target_or_warn(
                    &PathBuf::from(&target.target_path),
                    &target.mode,
                );
            }

            if let Err(e) = store.delete_skill(skill_id) {
                retired.restore();
                return Err(e);
            }
            retired.discard();
            crate::core::fork_files::remove_all_for_unlocked(skill_id)?;
            crate::core::baseline::forget_base_content(skill_id);
            crate::core::skill_update_merge::cleanup::forget(skill_id);
            store.log_audit(
                AuditDraft::new("remove")
                    .skill(skill_id.clone(), skill.name.clone())
                    .ok(),
            );
            deleted += 1;
            deleted_ids.push(skill_id);
        }

        if deleted > 0 {
            sync_metadata::write_all_from_db_unlocked(store)?;
            for skill_id in deleted_ids {
                sync_metadata::note_skill_edit_unlocked(store, skill_id, SkillEdit::Deleted)?;
            }
        }

        Ok(BatchDeleteSkillsResult {
            deleted,
            failed,
            failure_reasons,
        })
    })
    .map_err(AppError::db)
}

/// Append an audit log entry summarising an install attempt.
/// `source_label` is short text identifying the source (e.g. "local", "git", "skillssh").
fn log_install_outcome(
    store: &SkillStore,
    source_label: &str,
    outcome: Result<&(String, String), &AppError>,
) {
    let draft = AuditDraft::new("install").detail(source_label);
    let draft = match outcome {
        Ok((id, name)) => draft.skill(id.clone(), name.clone()).ok(),
        Err(e) => draft.fail(e.to_string()),
    };
    store.log_audit(draft);
}

/// Record what an update attempt of `skill_id` did, as
/// [`audit_policy::update_entry`] decides (sm-2eo.2). Every update goes
/// through [`update_git_skill_with`], which calls this once per attempt.
/// `started` is when the attempt started: an attempt that failed reports
/// that, and one with an outcome when it decided it, under the repo lock.
pub(crate) fn log_update_outcome(
    store: &SkillStore,
    skill_id: &str,
    source_label: &str,
    outcome: Result<&UpdateSkillResult, &AppError>,
    started: Option<&DecidedAt>,
) {
    let decided = outcome.ok().and_then(|result| result.attempted.decided.as_ref());
    let entry = outcome.map(|result| audit_policy::update_entry(source_label, result));
    log_attempt(store, skill_id, entry, decided.or(started));
}

/// [`log_update_outcome`] for a local skill's re-import, called once per
/// attempt by [`reimport_local_skill_internal`].
pub(crate) fn log_reimport_outcome(
    store: &SkillStore,
    skill_id: &str,
    outcome: Result<&ReimportSkillResult, &AppError>,
    started: Option<&DecidedAt>,
) {
    let decided = outcome.ok().and_then(|result| result.attempted.decided.as_ref());
    let entry = outcome.map(audit_policy::reimport_entry);
    log_attempt(store, skill_id, entry, decided.or(started));
}

/// Write the row an update attempt that decided at `decided` deserves. One
/// that changed and held nothing writes none, but its skill's hold is over.
/// One that settled its hold and reserved its row when it decided writes
/// its row in the reserved one's place. A pin's refusal is not a failure:
/// the update was skipped, as the owner asked (sm-69q.5), and pinning
/// already ended any hold.
fn log_attempt(
    store: &SkillStore,
    skill_id: &str,
    entry: Result<Option<AuditDraft>, &AppError>,
    decided: Option<&DecidedAt>,
) {
    let reserved = decided.filter(|decided| decided.reserved.is_some());
    match (entry, reserved) {
        (Ok(draft), Some(reserved)) => audit_policy::publish(store, reserved, draft),
        (Ok(Some(draft)), None) => store.log_audit(draft.decided_at(decided.cloned())),
        (Ok(None), None) => audit_policy::end_hold_as_decided(store, skill_id, decided),
        (Err(e), _) if e.kind == crate::core::error::ErrorKind::SkillPinned => {}
        (Err(e), _) => {
            let safe_msg = crate::core::backup_health::sanitize(&e.message);
            log::warn!("skill update failed for {skill_id}: {safe_msg}");
            store.log_audit(failed_update_entry(store, skill_id, e).decided_at(decided.cloned()));
        }
    }
}

/// The row of an update that failed with `e`, which ends its skill's hold.
fn failed_update_entry(store: &SkillStore, skill_id: &str, e: &AppError) -> AuditDraft {
    let name = store
        .get_skill_by_id(skill_id)
        .ok()
        .flatten()
        .map(|s| s.name)
        .unwrap_or_default();
    AuditDraft::new("update")
        .skill(skill_id.to_string(), name)
        .fail(e.to_string())
        .ends_hold()
}

#[tauri::command]
pub async fn install_local(
    source_path: String,
    name: Option<String>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<InstallLocalResult, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let outcome = (|| -> Result<(String, String), AppError> {
            let path = PathBuf::from(&source_path);
            let metadata = InstallSourceMetadata {
                source_type: "local".to_string(),
                source_ref: Some(source_path.clone()),
                source_ref_resolved: None,
                source_subpath: None,
                source_branch: None,
                source_revision: None,
                remote_revision: None,
                update_status: "local_only".to_string(),
            };
            let _lock =
                RepoLock::acquire_foreground("install local skill").map_err(AppError::db)?;
            let result =
                installer::install_from_local(&path, name.as_deref()).map_err(AppError::io)?;
            let skill_name = result.name.clone();
            // Install only adds the skill to the central library; preset
            // membership is an explicit action (see issue #213).
            let skill_id = store_installed_skill_unlocked(&store, &result, &metadata, None)?;
            Ok((skill_id, skill_name))
        })();
        log_install_outcome(&store, "local", outcome.as_ref());
        outcome.map(|(skill_id, name)| InstallLocalResult { skill_id, name })
    })
    .await?
}

/// Install a skill a website publishes itself (skills.sh `/site/<domain>/<skill>`).
/// It is a snapshot: there is no repository to check for updates against.
fn install_site_skill(
    store: &SkillStore,
    site_url: &str,
    name: Option<&str>,
    proxy_url: Option<&str>,
    emit_progress: &dyn Fn(&str),
    cancel: &AtomicBool,
) -> Result<(String, String), AppError> {
    emit_progress("cloning");
    let downloaded =
        well_known::download_site_skill(site_url, proxy_url).map_err(AppError::network)?;
    let result = (|| -> Result<(String, String), AppError> {
        emit_progress("installing");
        let _lock = RepoLock::acquire_foreground("install website skill").map_err(AppError::db)?;
        // Checked once the lock is held, right before anything is written: the
        // download is not interruptible and the lock can take a while, and a
        // cancel during either must still leave the library untouched.
        if cancel.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(AppError::cancelled("Installation cancelled by user"));
        }
        let (skill_id, result) = install_site_skill_dir(
            store,
            site_url,
            &downloaded.skill_dir,
            name,
            &downloaded.resolved_url,
            downloaded.revision.clone(),
            None,
        )?;
        Ok((skill_id, result.name))
    })();
    well_known::cleanup_temp(&downloaded.temp_dir);
    result
}

/// Put a downloaded website skill into the library; the caller holds the repo
/// lock. Every entry point records the canonical skills.sh URL, so reinstalling
/// from the market, a pasted link or the CLI lands on the same record and
/// directory instead of adding a `-2` copy.
pub fn install_site_skill_dir(
    store: &SkillStore,
    site_url: &str,
    skill_dir: &Path,
    name: Option<&str>,
    resolved_url: &str,
    revision: Option<String>,
    active_scenario_id: Option<&str>,
) -> Result<(String, installer::InstallResult), AppError> {
    let site = well_known::parse_site_ref(site_url)
        .map_err(|error| AppError::invalid_input(error.to_string()))?;
    let source_ref = site.canonical_url();
    let base_name = match name.map(str::trim).filter(|name| !name.is_empty()) {
        Some(custom) => skill_metadata::sanitize_skill_name(custom)
            .ok_or_else(|| AppError::invalid_input(format!("Invalid skill name: '{custom}'")))?,
        None => site.skill_name,
    };
    let (install_name, destination) =
        resolve_install_target(store, "well-known", &source_ref, &base_name)?;
    let result = installer::install_skill_dir_to_destination(skill_dir, &install_name, &destination)
        .map_err(AppError::io)?;
    let metadata = InstallSourceMetadata {
        source_type: "well-known".to_string(),
        source_ref: Some(source_ref),
        source_ref_resolved: Some(resolved_url.to_string()),
        source_subpath: None,
        source_branch: None,
        source_revision: revision.clone(),
        remote_revision: revision,
        update_status: "local_only".to_string(),
    };
    let skill_id = store_installed_skill_unlocked(store, &result, &metadata, active_scenario_id)?;
    Ok((skill_id, result))
}

#[tauri::command]
pub async fn install_git(
    repo_url: String,
    name: Option<String>,
    store: State<'_, Arc<SkillStore>>,
    cancel_registry: State<'_, Arc<InstallCancelRegistry>>,
    app_handle: tauri::AppHandle,
) -> Result<(), AppError> {
    let is_site = well_known::classify_site_ref(&repo_url)?.is_some();
    let store = store.inner().clone();
    let proxy_url = store.proxy_url();
    let registry = cancel_registry.inner().clone();
    let cancel_key = repo_url.clone();
    let cancel = registry.register(&cancel_key);
    let _cancel_guard = CancelRegistrationGuard::new(registry.clone(), cancel_key);

    tauri::async_runtime::spawn_blocking(move || {
        use tauri::Emitter;
        let emit_progress = |phase: &str| {
            app_handle
                .emit(
                    "install-progress",
                    serde_json::json!({
                        "skill_id": repo_url,
                        "phase": phase,
                    }),
                )
                .ok();
        };

        if is_site {
            let outcome = install_site_skill(
                &store,
                &repo_url,
                name.as_deref(),
                proxy_url.as_deref(),
                &emit_progress,
                &cancel,
            );
            log_install_outcome(&store, "well-known", outcome.as_ref());
            outcome?;
            emit_progress("done");
            return Ok(());
        }

        let outcome = (|| -> Result<(String, String), AppError> {
            git_fetcher::validate_git_url(&repo_url).map_err(AppError::git)?;
            emit_progress("cloning");
            let parsed = git_fetcher::parse_git_source_resolved(&repo_url, proxy_url.as_deref());
            let app_for_progress = app_handle.clone();
            let url_for_progress = repo_url.clone();
            let progress_cb: git_fetcher::ProgressCallback = Box::new(move |msg: &str| {
                app_for_progress
                    .emit(
                        "install-progress",
                        serde_json::json!({
                            "skill_id": url_for_progress,
                            "phase": "cloning",
                            "detail": msg,
                        }),
                    )
                    .ok();
            });
            let temp_dir = git_fetcher::clone_repo_ref_scoped(
                &parsed.clone_url,
                parsed.branch.as_deref(),
                parsed.subpath.as_deref(),
                Some(&cancel),
                proxy_url.as_deref(),
                Some(progress_cb),
            )
            .map_err(AppError::classify_git_error)?;

            emit_progress("installing");
            let install_result = (|| -> Result<(String, String), AppError> {
                let _lock =
                    RepoLock::acquire_foreground("install git skill").map_err(AppError::db)?;
                let skill_dir = resolve_skill_dir(&temp_dir, parsed.subpath.as_deref(), None)?;
                let revision = git_fetcher::get_head_revision(&temp_dir).map_err(AppError::git)?;
                let result = installer::install_from_git_dir(&skill_dir, name.as_deref())
                    .map_err(AppError::io)?;
                let metadata = InstallSourceMetadata {
                    source_type: "git".to_string(),
                    source_ref: Some(parsed.original_url.clone()),
                    source_ref_resolved: Some(parsed.clone_url.clone()),
                    source_subpath: git_fetcher::relative_subpath(&temp_dir, &skill_dir),
                    source_branch: parsed.branch.clone(),
                    source_revision: Some(revision.clone()),
                    remote_revision: Some(revision),
                    update_status: "up_to_date".to_string(),
                };
                let skill_name = result.name.clone();
                let skill_id = store_installed_skill_unlocked(&store, &result, &metadata, None)?;
                Ok((skill_id, skill_name))
            })();

            git_fetcher::cleanup_temp(&temp_dir);
            install_result
        })();

        log_install_outcome(&store, "git", outcome.as_ref());
        outcome?;

        emit_progress("done");
        Ok(())
    })
    .await?
}

#[tauri::command]
pub async fn install_from_skillssh(
    source: String,
    skill_id: String,
    store: State<'_, Arc<SkillStore>>,
    cancel_registry: State<'_, Arc<InstallCancelRegistry>>,
    app_handle: tauri::AppHandle,
) -> Result<(), AppError> {
    let marketplace_url = skillssh_api::marketplace_url(&source, &skill_id)?;
    let store = store.inner().clone();
    let proxy_url = store.proxy_url();
    let registry = cancel_registry.inner().clone();
    let cancel_key_owned = format!("{}/{}", source, skill_id);
    let cancel = registry.register(&cancel_key_owned);
    let _cancel_guard = CancelRegistrationGuard::new(registry.clone(), cancel_key_owned);

    tauri::async_runtime::spawn_blocking(move || {
        use tauri::Emitter;
        let skill_key = format!("{}/{}", source, skill_id);
        let emit_progress = |phase: &str| {
            app_handle
                .emit(
                    "install-progress",
                    serde_json::json!({
                        "skill_id": skill_key,
                        "phase": phase,
                    }),
                )
                .ok();
        };

        // skills.sh also lists skills that websites publish themselves; their
        // source is the site's domain, not a GitHub `owner/repo`.
        if !source.contains('/') {
            let outcome = install_site_skill(
                &store,
                &marketplace_url,
                None,
                proxy_url.as_deref(),
                &emit_progress,
                &cancel,
            );
            log_install_outcome(&store, "well-known", outcome.as_ref());
            outcome?;
            emit_progress("done");
            return Ok(());
        }

        let outcome = (|| -> Result<(String, String), AppError> {
            emit_progress("cloning");
            let repo_url = format!("https://github.com/{}.git", skillssh_api::encoded_repo_path(&source)?);
            let app_for_progress = app_handle.clone();
            let skill_key_for_progress = skill_key.clone();
            let progress_cb: git_fetcher::ProgressCallback = Box::new(move |msg: &str| {
                app_for_progress
                    .emit(
                        "install-progress",
                        serde_json::json!({
                            "skill_id": skill_key_for_progress,
                            "phase": "cloning",
                            "detail": msg,
                        }),
                    )
                    .ok();
            });
            let temp_dir = git_fetcher::clone_repo_ref_with_progress(
                &repo_url,
                None,
                Some(&cancel),
                proxy_url.as_deref(),
                Some(progress_cb),
            )
            .map_err(AppError::classify_git_error)?;

            emit_progress("installing");
            let install_result = (|| -> Result<(String, String), AppError> {
                let _lock =
                    RepoLock::acquire_foreground("install skillssh skill").map_err(AppError::db)?;
                let skill_dir = resolve_skill_dir(&temp_dir, None, Some(&skill_id))?;
                let revision = git_fetcher::get_head_revision(&temp_dir).map_err(AppError::git)?;
                let source_ref = format!("{}/{}", source, skill_id);
                let (install_name, destination) =
                    resolve_skillssh_install_target(&store, &source_ref, &skill_id)?;
                let result = installer::install_skill_dir_to_destination(
                    &skill_dir,
                    &install_name,
                    &destination,
                )
                .map_err(AppError::io)?;
                let metadata = InstallSourceMetadata {
                    source_type: "skillssh".to_string(),
                    source_ref: Some(source_ref),
                    source_ref_resolved: Some(repo_url.clone()),
                    source_subpath: git_fetcher::relative_subpath(&temp_dir, &skill_dir),
                    source_branch: None,
                    source_revision: Some(revision.clone()),
                    remote_revision: Some(revision),
                    update_status: "up_to_date".to_string(),
                };
                let skill_name = result.name.clone();
                let new_id = store_installed_skill_unlocked(&store, &result, &metadata, None)?;
                Ok((new_id, skill_name))
            })();

            git_fetcher::cleanup_temp(&temp_dir);
            install_result
        })();

        log_install_outcome(&store, "skillssh", outcome.as_ref());
        outcome?;

        emit_progress("done");
        Ok(())
    })
    .await?
}

/// Clone a git repo and return a preview list of skills found, without installing.
/// The caller must follow up with `confirm_git_install` using the returned `temp_dir`.
#[tauri::command]
pub async fn preview_git_install(
    repo_url: String,
    store: State<'_, Arc<SkillStore>>,
    cancel_registry: State<'_, Arc<InstallCancelRegistry>>,
    app_handle: tauri::AppHandle,
) -> Result<GitPreviewResult, AppError> {
    let is_site = well_known::classify_site_ref(&repo_url)?.is_some();
    let store = store.inner().clone();
    let proxy_url = store.get_setting("proxy_url").ok().flatten();
    let registry = cancel_registry.inner().clone();
    let cancel_key = repo_url.clone();
    let cancel = registry.register(&cancel_key);
    let _cancel_guard = CancelRegistrationGuard::new(registry.clone(), cancel_key);

    tauri::async_runtime::spawn_blocking(move || {
        use tauri::Emitter;
        if is_site {
            app_handle
                .emit(
                    "install-progress",
                    serde_json::json!({
                        "skill_id": repo_url,
                        "phase": "cloning",
                    }),
                )
                .ok();
            let downloaded = well_known::download_site_skill(&repo_url, proxy_url.as_deref())
                .map_err(AppError::network)?;
            let result = (|| -> Result<GitPreviewResult, AppError> {
                if cancel.load(std::sync::atomic::Ordering::SeqCst) {
                    return Err(AppError::cancelled("Installation cancelled by user"));
                }
                let dirs = collect_git_skill_dirs(&downloaded.skill_dir);
                if dirs.is_empty() {
                    return Err(AppError::not_found("Downloaded source contains no skills"));
                }
                let skills = dirs
                    .iter()
                    .map(|dir| {
                        let meta = skill_metadata::parse_skill_md(dir);
                        let rel_path = skill_rel_key(&downloaded.skill_dir, dir);
                        let basename = dir
                            .file_name()
                            .map(|n| n.to_string_lossy().to_string())
                            .unwrap_or_else(|| rel_path.clone());
                        let name = meta
                            .name
                            .filter(|s| !s.trim().is_empty())
                            .unwrap_or(basename);
                        GitSkillPreview {
                            rel_path,
                            name,
                            description: meta.description,
                        }
                    })
                    .collect();
                Ok(GitPreviewResult {
                    temp_dir: downloaded.temp_dir.to_string_lossy().to_string(),
                    skills,
                })
            })();
            if result.is_err() {
                well_known::cleanup_temp(&downloaded.temp_dir);
            }
            return result;
        }
        app_handle
            .emit(
                "install-progress",
                serde_json::json!({
                    "skill_id": repo_url,
                    "phase": "cloning",
                }),
            )
            .ok();

        let parsed = git_fetcher::parse_git_source_resolved(&repo_url, proxy_url.as_deref());
        let app_for_progress = app_handle.clone();
        let url_for_progress = repo_url.clone();
        let progress_cb: git_fetcher::ProgressCallback = Box::new(move |msg: &str| {
            app_for_progress
                .emit(
                    "install-progress",
                    serde_json::json!({
                        "skill_id": url_for_progress,
                        "phase": "cloning",
                        "detail": msg,
                    }),
                )
                .ok();
        });
        let temp_dir = git_fetcher::clone_repo_ref_scoped(
            &parsed.clone_url,
            parsed.branch.as_deref(),
            parsed.subpath.as_deref(),
            Some(&cancel),
            proxy_url.as_deref(),
            Some(progress_cb),
        )
        .map_err(AppError::classify_git_error)?;

        let build_preview = || -> Result<GitPreviewResult, AppError> {
            let skill_dir = resolve_skill_dir(&temp_dir, parsed.subpath.as_deref(), None)?;
            let dirs = collect_git_skill_dirs(&skill_dir);

            let skills: Vec<GitSkillPreview> = dirs
                .iter()
                .map(|dir| {
                    let meta = skill_metadata::parse_skill_md(dir);
                    let rel_path = skill_rel_key(&skill_dir, dir);
                    let basename = dir
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_else(|| rel_path.clone());
                    let name = meta
                        .name
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or_else(|| basename.clone());
                    GitSkillPreview {
                        rel_path,
                        name,
                        description: meta.description,
                    }
                })
                .collect();

            Ok(GitPreviewResult {
                temp_dir: temp_dir.to_string_lossy().to_string(),
                skills,
            })
        };

        build_preview().inspect_err(|_e| {
            git_fetcher::cleanup_temp(&temp_dir);
        })
    })
    .await?
}

/// Install selected skills from a previously cloned temp directory.
#[tauri::command]
pub async fn confirm_git_install(
    repo_url: String,
    temp_dir: String,
    items: Vec<SkillInstallItem>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<(), AppError> {
    let is_site = well_known::classify_site_ref(&repo_url)?.is_some();
    let store = store.inner().clone();
    let proxy_url = store.proxy_url();
    tauri::async_runtime::spawn_blocking(move || {
        if is_site {
            let temp_path = validate_clone_temp_path(&temp_dir)?;
            let result: Result<(), AppError> = (|| {
                if items.is_empty() {
                    return Ok(());
                }
                let skill_dir = well_known::skill_dir_from_temp(&temp_path)
                    .map_err(|error| AppError::invalid_input(error.to_string()))?;
                let all_dirs = collect_git_skill_dirs(&skill_dir);
                let _lock = RepoLock::acquire_foreground("confirm website skill install")
                    .map_err(AppError::db)?;
                for dir in &all_dirs {
                    let rel_key = skill_rel_key(&skill_dir, dir);
                    let item = match items.iter().find(|item| item.rel_path == rel_key) {
                        Some(item) => item,
                        None => continue,
                    };
                    install_site_skill_dir(
                        &store,
                        &repo_url,
                        dir,
                        Some(item.name.as_str()),
                        &repo_url,
                        None,
                        None,
                    )?;
                }
                Ok(())
            })();
            well_known::cleanup_temp(&temp_path);
            return result;
        }
        let temp_path = validate_clone_temp_path(&temp_dir)?;

        let result: Result<(), AppError> = (|| {
            if items.is_empty() {
                return Ok(());
            }

            let parsed = git_fetcher::parse_git_source_resolved(&repo_url, proxy_url.as_deref());
            let skill_dir = resolve_skill_dir(&temp_path, parsed.subpath.as_deref(), None)?;
            let all_dirs = collect_git_skill_dirs(&skill_dir);
            let revision = git_fetcher::get_head_revision(&temp_path).map_err(AppError::git)?;
            let _lock =
                RepoLock::acquire_foreground("confirm git install").map_err(AppError::db)?;

            for dir in &all_dirs {
                let rel_key = skill_rel_key(&skill_dir, dir);
                let item = match items.iter().find(|i| i.rel_path == rel_key) {
                    Some(i) => i,
                    None => continue,
                };
                let custom_name = item.name.trim();
                let install_name = if custom_name.is_empty() {
                    None
                } else {
                    Some(custom_name)
                };
                let result =
                    installer::install_from_git_dir(dir, install_name).map_err(AppError::io)?;
                let subpath = git_fetcher::relative_subpath(&temp_path, dir);
                let metadata = InstallSourceMetadata {
                    source_type: "git".to_string(),
                    source_ref: Some(repo_url.clone()),
                    source_ref_resolved: Some(parsed.clone_url.clone()),
                    source_subpath: subpath,
                    source_branch: parsed.branch.clone(),
                    source_revision: Some(revision.clone()),
                    remote_revision: Some(revision.clone()),
                    update_status: "up_to_date".to_string(),
                };
                store_installed_skill_unlocked(&store, &result, &metadata, None)?;
            }
            Ok(())
        })();

        // Always clean up temp directory, regardless of success or failure.
        git_fetcher::cleanup_temp(&temp_path);
        result
    })
    .await?
}

/// Clean up temp directory from a cancelled preview session.
#[tauri::command]
pub async fn cancel_git_preview(temp_dir: String) -> Result<(), AppError> {
    tauri::async_runtime::spawn_blocking(move || {
        if let Ok(temp_path) = validate_clone_temp_path(&temp_dir) {
            git_fetcher::cleanup_temp(&temp_path);
        }
        Ok(())
    })
    .await?
}

#[tauri::command]
pub async fn check_skill_update(
    skill_id: String,
    force: Option<bool>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<ManagedSkillDto, AppError> {
    let store = store.inner().clone();
    let proxy_url = store.proxy_url();
    tauri::async_runtime::spawn_blocking(move || {
        let force = force.unwrap_or(false);
        // Resolve first, take the lock second. Holding it across `ls-remote`
        // meant one check of a slow remote could occupy the repository for the
        // whole round-trip and fail every concurrent operation (#315).
        let prefetched = prefetch_skill_remote(&store, &skill_id, force, proxy_url.as_deref());
        crate::core::watched_upstreams::batch::check_skill(&skill_id, proxy_url.as_deref()); // sm-69q.13
        check_with_fresh_reads(&store, &skill_id, force, proxy_url.as_deref(), prefetched, || {
            RepoLock::acquire_foreground("check skill update").map_err(AppError::db)
        })
    })
    .await?
}

#[tauri::command]
pub async fn check_all_skill_updates(
    force: Option<bool>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<(), AppError> {
    let store = store.inner().clone();
    let proxy_url = store.proxy_url();
    tauri::async_runtime::spawn_blocking(move || {
        let force_check = force.unwrap_or(false);
        let skills = store.get_all_skills().map_err(AppError::db)?;

        // ── Phase A: resolve every distinct remote once, concurrently ──
        // Collect the git-backed skills that still need a network check keyed by
        // (clone_url, branch). Skills installed from subdirectories of the same
        // monorepo collapse to a single `ls-remote`, and each remote is queried
        // off the central-repo lock so a slow remote (e.g. vercel/ai's ref
        // advertisement runs ~30s) never starves a concurrent check into a 20s
        // lock-timeout "busy" failure — the reason "检查全部" both crawled and
        // popped failures. Each remote also carries its subpath skills' installed
        // directories, so the monorepo siblings share one subtree fetch (#561).
        // Each skill's read is bound to its own row as it was before the read.
        let mut prefetched =
            prefetch_skill_remotes(&store, &skills, force_check, proxy_url.as_deref());

        // ── Phase B: apply the resolved revisions + local-source checks ──
        // Phase A already did every network read, so this loop only computes and
        // writes each skill's status columns. Re-take the central-repo lock per
        // skill around that write — the same guard the pre-concurrent code used so
        // a concurrent manual install/update can't race the `update_status` write
        // — but now the lock is never held across a slow `ls-remote`, because the
        // network happened off the lock in Phase A, and the apply step itself
        // can't reach the network. A skill whose source moved (or whose TTL
        // expired) between the two phases has no usable prefetch and is simply
        // left for the next round. Lock contention is still reported per skill
        // so the caller knows the check didn't complete for it.
        let mut failed = Vec::new();
        for skill in &skills {
            let prefetched = prefetched.remove(&skill.id);
            if let Err(err) = check_prefetched_skill(
                &store,
                &skill.id,
                force_check,
                proxy_url.as_deref(),
                prefetched,
            ) {
                // Surface the real per-skill reason so a batch that "just fails"
                // is diagnosable from the logs, not only the aggregated toast.
                log::warn!("check all: {} failed: {}", skill.id, err.message);
                failed.push(format!("{}: {}", skill.id, err));
            }
        }
        // sm-69q.13: watched upstreams, off the lock; never fails the batch.
        crate::core::watched_upstreams::batch::check_library(&store, force_check, proxy_url.as_deref());

        if failed.is_empty() {
            Ok(())
        } else {
            Err(AppError::internal(format!(
                "Failed to check {} skill(s): {}",
                failed.len(),
                failed.join("; ")
            )))
        }
    })
    .await?
}

/// Phase B of a check of every skill, for one: write its status from the
/// read Phase A made for it, under the central-repo lock, or from a fresh
/// read when the skill's row moved on since that one.
pub(crate) fn check_prefetched_skill(
    store: &SkillStore,
    skill_id: &str,
    force: bool,
    proxy_url: Option<&str>,
    prefetched: Option<PrefetchedRemote>,
) -> Result<ManagedSkillDto, AppError> {
    check_with_fresh_reads(store, skill_id, force, proxy_url, prefetched, || {
        RepoLock::acquire("check skill update").map_err(AppError::db)
    })
}

/// How many times a check reads a skill's remote in all, when its row keeps
/// changing between a read and the write of what it found (sm-2eo.7 R6).
pub(crate) const CHECK_READS: usize = 3;

/// Write one skill's status from `prefetched`, holding the lock `lock` takes
/// for each write only. A read the skill's row moved past since (or none) is
/// made again off the lock; after [`CHECK_READS`] reads the check fails
/// rather than record an older read over a newer one.
pub(crate) fn check_with_fresh_reads(
    store: &SkillStore,
    skill_id: &str,
    force: bool,
    proxy_url: Option<&str>,
    prefetched: Option<PrefetchedRemote>,
    lock: impl Fn() -> Result<RepoLock, AppError>,
) -> Result<ManagedSkillDto, AppError> {
    // Whatever the skill's last check's age: a check written since this
    // read was made may be of an older head.
    let read_again = || prefetch_skill_remote(store, skill_id, true, proxy_url);
    check_with_reads(store, skill_id, force, prefetched, lock, read_again)
}

/// [`check_with_fresh_reads`], reading the remote again with `read_again`,
/// never after the last write it may try.
pub(crate) fn check_with_reads(
    store: &SkillStore,
    skill_id: &str,
    force: bool,
    mut prefetched: Option<PrefetchedRemote>,
    lock: impl Fn() -> Result<RepoLock, AppError>,
    mut read_again: impl FnMut() -> Option<PrefetchedRemote>,
) -> Result<ManagedSkillDto, AppError> {
    for attempt in 1..=CHECK_READS {
        let held = lock()?;
        let applied = check_skill_update_internal_with_remote(store, skill_id, force, prefetched)?;
        if let ApplyPrefetchedOutcome::Applied(dto) = applied {
            return Ok(dto);
        }
        drop(held);
        prefetched = match attempt < CHECK_READS {
            true => read_again(),
            false => None,
        };
    }
    Err(AppError::internal(format!(
        "The skill {skill_id} changed each time its source was read; check it again."
    )))
}

/// A distinct remote to resolve once during a batch check. Several skills can
/// share one — e.g. many skills installed from subdirectories of a single
/// monorepo — so keying by (clone_url, branch) collapses the redundant network
/// queries the per-skill loop used to make.
#[derive(Clone, PartialEq, Eq, Hash)]
struct RemoteKey {
    clone_url: String,
    branch: Option<String>,
}

impl From<GitSkillSource> for RemoteKey {
    fn from(source: GitSkillSource) -> Self {
        RemoteKey {
            clone_url: source.clone_url,
            branch: source.branch,
        }
    }
}

impl RemoteKey {
    /// Whether `source` still points at this remote. Subpath is deliberately
    /// ignored: two subdirectories of one repo share a head revision.
    fn matches(&self, source: &GitSkillSource) -> bool {
        self.clone_url == source.clone_url && self.branch == source.branch
    }
}

/// What one read of a remote found, off the central-repo lock: shared by
/// every skill it was made for.
#[derive(Clone)]
struct RemoteRead {
    key: RemoteKey,
    result: Result<String, String>,
    /// The `(source_revision, subpath)` pairs whose directory is the same tree
    /// at the resolved revision — see [`git_fetcher::unchanged_subtrees`].
    /// Shared by every skill of the remote (sm-2eo.7).
    unchanged: Arc<HashSet<(String, String)>>,
    /// Why those directories could not be compared. A resolved head alone
    /// does not establish whether an installed subtree changed.
    comparison_error: Option<String>,
}

/// A remote revision resolved off the central-repo lock for one skill, and
/// that skill's row as it was before the read. The row is what makes it
/// safe to apply later: a reinstall keeps a skill's row and repoints its
/// source (`update_skill_after_reinstall`), an update moves its revision,
/// and a later check records newer findings, so the applying side compares
/// the freshly read row and drops a read made for anything else (sm-2eo.7).
#[derive(Clone)]
pub struct PrefetchedRemote {
    read: RemoteRead,
    made_for: SkillReadStamp,
}

impl PrefetchedRemote {
    fn new(read: RemoteRead, skill: &SkillRecord) -> Self {
        Self {
            read,
            made_for: SkillReadStamp::of(skill),
        }
    }

    /// Whether this was resolved for the remote `skill` reads now: a repoint
    /// since leaves it behind (sm-2eo.7).
    pub(crate) fn is_for(&self, skill: &SkillRecord) -> bool {
        git_source_from_skill(skill).is_ok_and(|source| self.applies_to(skill, &source))
    }

    /// Whether this read answers for `skill` at `source`: the same remote,
    /// and the skill's row as the read was made for it. A repoint, an update
    /// that landed meanwhile, or a newer check recorded meanwhile is read
    /// again rather than overwritten by an older read.
    fn applies_to(&self, skill: &SkillRecord, source: &GitSkillSource) -> bool {
        self.read.key.matches(source) && self.made_for == SkillReadStamp::of(skill)
    }

    #[cfg(test)]
    pub(crate) fn shares_unchanged_with(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.read.unchanged, &other.read.unchanged)
    }
}

/// The directory a subpath skill was installed from, as `(revision, subpath)`.
/// `None` for a skill installed from the repository root, which keeps comparing
/// the whole repository's head.
fn installed_subtree(skill: &SkillRecord, source: &GitSkillSource) -> Option<(String, String)> {
    let subpath = source.subpath.as_deref().filter(|s| !s.is_empty())?;
    Some((skill.source_revision.clone()?, subpath.to_string()))
}

/// Resolve `key`'s head, then which of the `installed` subtrees it leaves
/// unchanged.
fn resolve_remote(
    key: RemoteKey,
    installed: &HashSet<(String, String)>,
    proxy_url: Option<&str>,
) -> RemoteRead {
    let resolve = || {
        git_fetcher::resolve_remote_revision(&key.clone_url, key.branch.as_deref(), proxy_url)
            .map_err(|err| err.to_string())
    };
    let result = resolve();
    let (unchanged, comparison_error) = match &result {
        Ok(head) => {
            match git_fetcher::unchanged_subtrees(&key.clone_url, head, installed, proxy_url) {
                Ok(unchanged) => (unchanged, None),
                Err(err) => (HashSet::new(), Some(err.to_string())),
            }
        }
        Err(_) => (HashSet::new(), None),
    };
    RemoteRead {
        key,
        result,
        unchanged: Arc::new(unchanged),
        comparison_error,
    }
}

/// Resolve one skill's remote revision *before* the caller takes the
/// central-repo lock. Every lock-holding update-check path goes through this:
/// holding the lock across a slow `ls-remote` is what made an unrelated
/// foreground operation fail with a 20s "repository is busy" (#315).
///
/// Returns `None` when there is nothing to resolve — a local skill, one still
/// inside its check TTL, or an unparseable source — in which case the check
/// itself does no network either.
pub fn prefetch_skill_remote(
    store: &SkillStore,
    skill_id: &str,
    force: bool,
    proxy_url: Option<&str>,
) -> Option<PrefetchedRemote> {
    let skill = store.get_skill_by_id(skill_id).ok().flatten()?;
    if !matches!(skill.source_type.as_str(), "git" | "skillssh") {
        return None;
    }
    if should_skip_update_check(store, &skill, force).unwrap_or(false) {
        return None;
    }
    let source = git_source_from_skill(&skill).ok()?;
    let installed = installed_subtree(&skill, &source).into_iter().collect();
    let read = resolve_remote(RemoteKey::from(source), &installed, proxy_url);
    Some(PrefetchedRemote::new(read, &skill))
}

/// [`prefetch_skill_remote`] for each of `skills`, reading each distinct
/// remote once, as a check of every skill does: by skill id (sm-2eo.7).
pub fn prefetch_skill_remotes(
    store: &SkillStore,
    skills: &[SkillRecord],
    force: bool,
    proxy_url: Option<&str>,
) -> HashMap<String, PrefetchedRemote> {
    let mut remotes: HashMap<RemoteKey, HashSet<(String, String)>> = HashMap::new();
    let mut remote_of: Vec<(&SkillRecord, RemoteKey)> = Vec::new();
    for skill in skills {
        if !matches!(skill.source_type.as_str(), "git" | "skillssh") {
            continue;
        }
        // A skip decision that cannot be made checks the skill anyway; the
        // check itself reports what went wrong.
        let skip = should_skip_update_check(store, skill, force).unwrap_or_else(|err| {
            log::warn!(
                "check: skip-decision for {} failed, checking anyway: {}",
                skill.id,
                err.message
            );
            false
        });
        if skip {
            continue;
        }
        let Ok(source) = git_source_from_skill(skill) else {
            continue;
        };
        let installed = installed_subtree(skill, &source);
        let key = RemoteKey::from(source);
        remotes.entry(key.clone()).or_default().extend(installed);
        remote_of.push((skill, key));
    }
    if remotes.is_empty() {
        return HashMap::new();
    }
    let resolved = resolve_remotes_concurrent(remotes, proxy_url.map(str::to_string));
    remote_of
        .into_iter()
        .filter_map(|(skill, key)| {
            let read = resolved.get(&key)?.clone();
            Some((skill.id.clone(), PrefetchedRemote::new(read, skill)))
        })
        .collect()
}

/// Upper bound on concurrent `ls-remote` queries during a batch check. Collapses
/// the wall-clock cost of a large library from "sum of every remote" to "slowest
/// single remote" without opening an unbounded number of git subprocesses.
const MAX_CHECK_CONCURRENCY: usize = 8;

/// Resolve each remote's head revision concurrently, without the central-repo
/// lock — these are read-only remote reads. A failed resolution is stored as
/// `Err(message)` so Phase B can mark just that remote's skills as errored
/// without aborting the batch.
fn resolve_remotes_concurrent(
    remotes: HashMap<RemoteKey, HashSet<(String, String)>>,
    proxy_url: Option<String>,
) -> HashMap<RemoteKey, RemoteRead> {
    resolve_concurrent(remotes.keys().cloned().collect(), |key| {
        resolve_remote(key.clone(), &remotes[key], proxy_url.as_deref())
    })
}

/// Run `resolve` over every remote concurrently (bounded by
/// `MAX_CHECK_CONCURRENCY`) with work-stealing, and collect each result. Factored
/// out of [`resolve_remotes_concurrent`] so the concurrency contract is testable
/// with an injected resolver instead of live network: every remote is resolved
/// exactly once, a per-remote failure is stored as `Err` rather than aborting the
/// batch, and — since this function never touches `RepoLock` — resolution always
/// runs off the central-repo lock.
fn resolve_concurrent<T, F>(remotes: Vec<RemoteKey>, resolve: F) -> HashMap<RemoteKey, T>
where
    T: Send,
    F: Fn(&RemoteKey) -> T + Sync,
{
    use std::sync::atomic::{AtomicUsize, Ordering};

    let next = AtomicUsize::new(0);
    let results: Mutex<HashMap<RemoteKey, T>> = Mutex::new(HashMap::with_capacity(remotes.len()));
    let worker_count = MAX_CHECK_CONCURRENCY.min(remotes.len().max(1));

    std::thread::scope(|scope| {
        for _ in 0..worker_count {
            scope.spawn(|| loop {
                let idx = next.fetch_add(1, Ordering::Relaxed);
                let Some(key) = remotes.get(idx) else { break };

                let resolved = resolve(key);
                if let Ok(mut map) = results.lock() {
                    map.insert(key.clone(), resolved);
                }
            });
        }
    });

    results.into_inner().unwrap_or_default()
}

/// Update one skill.
///
/// `approved_removals` carries back `removal_approval` from a call that
/// declined. The first call from the UI passes `None`; if it comes back with
/// `pending_removals`, the user is shown exactly what would disappear and only
/// then is it called again with that token.
#[tauri::command]
pub async fn update_skill(
    skill_id: String,
    approved_removals: Option<String>,
    store: State<'_, Arc<SkillStore>>,
    cancel_registry: State<'_, Arc<InstallCancelRegistry>>,
) -> Result<UpdateSkillResult, AppError> {
    let store = store.inner().clone();
    let proxy_url = store.proxy_url();
    let registry = cancel_registry.inner().clone();
    let cancel_key = format!("update:{}", skill_id);
    let cancel = registry.register(&cancel_key);
    let _cancel_guard = CancelRegistrationGuard::new(registry.clone(), cancel_key);

    tauri::async_runtime::spawn_blocking(move || {
        // A person asked for this update: merge local changes (sm-69q.6).
        update_git_skill_with(
            &store,
            &skill_id,
            proxy_url.as_deref(),
            Some(&cancel),
            approved_removals.as_deref(),
            crate::core::skill_update_merge::MergeMode::WhenLocallyChanged,
        )
    })
    .await?
}

#[tauri::command]
pub async fn reimport_local_skill(
    skill_id: String,
    approved_removals: Option<String>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<ReimportSkillResult, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        reimport_local_skill_internal(&store, &skill_id, approved_removals.as_deref())
    })
    .await?
}

#[tauri::command]
pub async fn batch_update_skills(
    skill_ids: Vec<String>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<BatchUpdateSkillsResult, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || batch_update_skills_internal(&store, skill_ids)).await?
}

/// Update or refresh each of `skill_ids` unattended, as the app's batch
/// actions do, and say what became of each.
pub fn batch_update_skills_internal(
    store: &SkillStore,
    skill_ids: Vec<String>,
) -> Result<BatchUpdateSkillsResult, AppError> {
    crate::core::target_registry::hermes_profiles::with_wsl_probe_pass(|| {
        batch_update_skills_internal_in_pass(store, skill_ids)
    })
}

fn batch_update_skills_internal_in_pass(
    store: &SkillStore,
    skill_ids: Vec<String>,
) -> Result<BatchUpdateSkillsResult, AppError> {
    let proxy_url = store.proxy_url();
    let mut refreshed = 0usize;
    let mut unchanged = 0usize;
    let mut failed = Vec::new();
    let mut held_back = Vec::new();
    let mut pinned = Vec::new();
    let mut source_gone = Vec::new();
    let mut source_unreachable = Vec::new();

    for skill_id in skill_ids {
        let skill = match store.get_skill_by_id(&skill_id).map_err(AppError::db)? {
            Some(skill) => skill,
            None => {
                failed.push(format!("{skill_id}: Skill not found"));
                continue;
            }
        };
        if crate::core::pinning::holds_for(&skill_id, &skill.source_type) {
            pinned.push(skill.name.clone()); // sm-69q.5: skipped, not failed
            continue;
        }

        match skill.source_type.as_str() {
            "git" | "skillssh" => {
                match update_git_skill_internal(store, &skill_id, proxy_url.as_deref(), None, None) {
                    // A hold first: it was decided under the lock, and the
                    // status beside it was read again after (sm-2eo.2).
                    Ok(result) if result.is_held() => {
                        // Held back rather than applied: it would have taken
                        // away files the new version does not have, or
                        // replaced local edits (sm-69q.4), and a batch has
                        // nobody to ask.
                        crate::core::baseline::log_held_overwrites(&skill_id, &result);
                        held_back.push(skill.name.clone());
                    }
                    Ok(result) if result.skill.update_status == source_state::SOURCE_GONE => {
                        source_gone.push(skill.name.clone());
                    }
                    Ok(result) if result.skill.update_status == source_state::SOURCE_UNREACHABLE => {
                        source_unreachable.push(skill.name.clone());
                    }
                    Ok(result) => {
                        if result.content_changed {
                            refreshed += 1;
                        } else {
                            unchanged += 1;
                        }
                    }
                    Err(err) => {
                        let safe_msg = crate::core::backup_health::sanitize(&err.message);
                        log::warn!(
                            "batch update failed for {} ({}): {safe_msg}",
                            skill.name,
                            skill.id
                        );
                        failed.push(format!("{}: {safe_msg}", skill.name));
                    }
                }
            }
            // Nothing to refresh it from: as current as it can be.
            "local" if source_state::has_no_source(&skill) => unchanged += 1,
            "local" | "import" => match reimport_local_skill_internal(store, &skill_id, None) {
                Ok(result) if !result.pending_removals.is_empty() => {
                    held_back.push(skill.name.clone());
                }
                Ok(result) if result.content_changed => refreshed += 1,
                Ok(_) => unchanged += 1,
                Err(err) => {
                    let safe_msg = crate::core::backup_health::sanitize(&err.message);
                    log::warn!(
                        "batch reimport failed for {} ({}): {safe_msg}",
                        skill.name,
                        skill.id
                    );
                    failed.push(format!("{}: {safe_msg}", skill.name));
                }
            },
            _ => failed.push(format!("{}: Source type cannot be refreshed", skill.name)),
        }
    }

    Ok(BatchUpdateSkillsResult {
        refreshed,
        unchanged,
        failed,
        held_back,
        pinned,
        source_gone,
        source_unreachable,
    })
}

#[tauri::command]
/// Re-point a local skill at a different source directory.
///
/// `approved_removals` behaves as on the update paths: choosing a new source is
/// not a statement about discarding what the library has accumulated, so a
/// replacement that would take files away stops and reports them first.
pub async fn relink_local_skill_source(
    skill_id: String,
    source_path: String,
    approved_removals: Option<String>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<ReimportSkillResult, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        relink_local_skill_internal(&store, &skill_id, &source_path, approved_removals.as_deref())
    })
    .await?
}

fn relink_local_skill_internal(
    store: &SkillStore,
    skill_id: &str,
    source_path: &str,
    approved_removals: Option<&str>,
) -> Result<ReimportSkillResult, AppError> {
    let skill = store
        .get_skill_by_id(skill_id)
        .map_err(AppError::db)?
        .ok_or_else(|| AppError::not_found("Skill not found"))?;

    library_dir(&skill.central_path)?;
    if !matches!(skill.source_type.as_str(), "local" | "import") {
        return Err(AppError::invalid_input(
            "Only local skills can relink source paths",
        ));
    }

    let path = PathBuf::from(source_path);
    if !path.exists() {
        return Err(AppError::not_found("Selected source path does not exist"));
    }
    if !is_valid_skill_dir(&path) {
        return Err(AppError::invalid_input(
            "Selected source path is not a valid skill directory",
        ));
    }

    store
        .update_skill_update_status(skill_id, "updating")
        .map_err(AppError::db)?;

    let result = crate::core::target_registry::hermes_profiles::with_wsl_probe_pass(|| {
        (|| -> Result<(Vec<PendingRemoval>, Option<String>), AppError> {
            let _lock = RepoLock::acquire_foreground("relink local skill").map_err(AppError::db)?;
            let stage = StagedSkill::new(&skill.central_path)?;
            let staged_path = stage.contents();
            let install_result = installer::install_from_local_to_destination(
                &path,
                Some(&skill.name),
                &staged_path,
            )
            .map_err(AppError::io)?;
            ensure_replacement_keeps_local_only("Relink", &skill, &staged_path, true)?;

            // Picking a new source says which source to follow. It does not say
            // to discard whatever has accumulated in the library since — same
            // replacement, same guard. Preflight copy targets non-waking BEFORE
            // inspecting removals and carry exclusions into resync (`CODEX-SMA9X-1`).
            let copy_plan = build_copy_resync_preflight_plan(store, &skill.id)?;
            let pending = pending_removals_for_with_plan(&skill, Some(&staged_path), &copy_plan)?;
            let approval = removal_approval_token(source_path, &pending);
            if !pending.is_empty() && approved_removals != Some(approval.as_str()) {
                // Put back exactly what was there. Hardcoding a status loses
                // `source_missing` — the only state relink is reachable from —
                // so declining would hide the Relink and Detach buttons on the
                // next refresh, and `check_state` would also clear the recorded
                // error and check time that nothing here has re-established.
                store
                    .update_skill_update_status(&skill.id, &skill.update_status)
                    .map_err(AppError::db)?;
                return Ok((pending, Some(approval)));
            }

            swap_skill_directory(&staged_path, Path::new(&skill.central_path))?;
            store
                .update_skill_after_reinstall(
                    &skill.id,
                    &skill.name,
                    install_result.description.as_deref(),
                    &skill.source_type,
                    Some(source_path),
                    None,
                    None,
                    None,
                    None,
                    None,
                    Some(&install_result.content_hash),
                    "local_only",
                )
                .map_err(AppError::db)?;
            resync_copy_targets_with_plan(store, &skill.id, Some(&copy_plan))?;
            sync_metadata::write_skill_edit_unlocked(store, &skill.id, SkillEdit::Source)
                .map_err(AppError::db)?;
            // A hold against the old source is over (sm-2eo.2).
            audit_policy::end_hold(store, &skill.id);
            Ok((Vec::new(), None))
        })()
    });

    match result {
        Ok((pending_removals, removal_approval)) => Ok(ReimportSkillResult {
            skill: managed_skill_by_id(store, skill_id)?,
            content_changed: pending_removals.is_empty(),
            pending_removals,
            removal_approval,
            attempted: AttemptedSource::local(source_path, None),
        }),
        Err(e) => {
            let _ = store.update_skill_check_state(skill_id, None, "error", Some(&e.message));
            Err(e)
        }
    }
}

#[tauri::command]
pub async fn detach_local_skill_source(
    skill_id: String,
    store: State<'_, Arc<SkillStore>>,
) -> Result<ManagedSkillDto, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let skill = store
            .get_skill_by_id(&skill_id)
            .map_err(AppError::db)?
            .ok_or_else(|| AppError::not_found("Skill not found"))?;

        if !matches!(skill.source_type.as_str(), "local" | "import") {
            return Err(AppError::invalid_input(
                "Only local skills can detach source paths",
            ));
        }

        {
            let _lock = RepoLock::acquire_foreground("detach local skill").map_err(AppError::db)?;
            store
                .update_skill_after_reinstall(
                    &skill.id,
                    &skill.name,
                    skill.description.as_deref(),
                    &skill.source_type,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    skill.content_hash.as_deref(),
                    "local_only",
                )
                .map_err(AppError::db)?;
            sync_metadata::write_skill_edit_unlocked(&store, &skill.id, SkillEdit::Source)
                .map_err(AppError::db)?;
            // With no source, nothing holds it (sm-2eo.2).
            audit_policy::end_hold(&store, &skill.id);
        }

        managed_skill_by_id(&store, &skill_id)
    })
    .await?
}

/// "Keep as local skill" in the app (sm-2eo.4); see
/// [`keep_skill_as_local_internal`].
#[tauri::command]
pub async fn keep_skill_as_local(
    skill_id: String,
    store: State<'_, Arc<SkillStore>>,
) -> Result<ManagedSkillDto, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        keep_skill_as_local_internal(&store, &skill_id, false)?;
        managed_skill_by_id(&store, &skill_id)
    })
    .await?
}

fn managed_skill_to_dto(
    store: &SkillStore,
    skill: SkillRecord,
    all_targets: &[SkillTargetRecord],
    deployments: Vec<SkillDeploymentDto>,
    tags_map: &std::collections::HashMap<String, Vec<String>>,
    in_any_preset: bool,
    curation_note: Option<String>,
) -> ManagedSkillDto {
    let targets = all_targets
        .iter()
        .filter(|target| target.skill_id == skill.id)
        .map(|target| TargetDto {
            id: target.id.clone(),
            skill_id: target.skill_id.clone(),
            tool: target.tool.clone(),
            target_path: target.target_path.clone(),
            mode: target.mode.clone(),
            status: target.status.clone(),
            synced_at: target.synced_at,
        })
        .collect();

    let preset_ids = store.get_scenarios_for_skill(&skill.id).unwrap_or_default();
    let tags = tags_map.get(&skill.id).cloned().unwrap_or_default();
    let suggested_sources = source_state::switch_suggestions(&skill);
    let pack = crate::core::packs::derive_skill_pack(&skill);

    // Prefer description from SKILL.md so the list view reflects edits made
    // directly on disk (file watcher emits a change event; this read serves
    // the fresh value). Keep `name` on the DB value to avoid drift with
    // sync target directory names.
    let description = skill_metadata::parse_skill_md(Path::new(&skill.central_path))
        .description
        .filter(|s| !s.trim().is_empty())
        .or(skill.description);
    let pin = crate::core::pinning::active_for(&skill.id, &skill.source_type);

    ManagedSkillDto {
        id: skill.id,
        name: skill.name,
        description,
        source_type: skill.source_type,
        source_ref: skill.source_ref,
        source_ref_resolved: skill.source_ref_resolved,
        source_subpath: skill.source_subpath,
        source_branch: skill.source_branch,
        source_revision: skill.source_revision,
        remote_revision: skill.remote_revision,
        update_status: skill.update_status,
        last_checked_at: skill.last_checked_at,
        last_check_error: skill.last_check_error,
        central_path: skill.central_path,
        enabled: skill.enabled,
        created_at: skill.created_at,
        updated_at: skill.updated_at,
        status: skill.status,
        targets,
        deployments,
        preset_ids,
        tags,
        pin,
        suggested_sources,
        pack_key: pack.pack_key,
        pack_label: pack.pack_label,
        pack_kind: pack.pack_kind.as_str().to_string(),
        curation_note,
        in_any_preset,
    }
}

pub fn managed_skill_by_id(
    store: &SkillStore,
    skill_id: &str,
) -> Result<ManagedSkillDto, AppError> {
    crate::commands::projects::ensure_projects_reconciled_if_needed(store);
    let skill = store
        .get_skill_by_id(skill_id)
        .map_err(AppError::db)?
        .ok_or_else(|| AppError::not_found("Skill not found"))?;
    let all_targets = store.get_all_targets().map_err(AppError::db)?;
    let deployments: Vec<SkillDeploymentDto> = store
        .list_skill_deployment_projections_for_skill(&skill.id)
        .map_err(AppError::db)?
        .into_iter()
        .map(Into::into)
        .collect();
    let tags_map = store.get_tags_map().map_err(AppError::db)?;
    let in_any_preset = crate::core::packs::compute_skills_in_any_preset(store)
        .map_err(AppError::db)?
        .contains(&skill.id);
    let curation_note = match crate::core::curation_notes::get_curation_note(
        crate::core::curation_notes::CurationNoteScope::Skill,
        &skill.id,
    ) {
        Ok(Some(rec)) => Some(rec.note),
        Ok(None) => None,
        Err(err) => {
            log::warn!(
                "managed_skill_by_id: failed to load curation note for {}: {err:#}",
                skill.id
            );
            None
        }
    };
    Ok(managed_skill_to_dto(
        store,
        skill,
        &all_targets,
        deployments,
        &tags_map,
        in_any_preset,
        curation_note,
    ))
}

/// Update an installed git-sourced skill.
///
/// `approved_removals` carries back the token from a previous call that
/// declined, approving exactly the list it reported at exactly that revision.
/// Without it — or with a stale one — an update that would take away files the
/// new version does not have stops and reports them instead, having changed
/// nothing. See [`crate::core::removals`].
///
/// Unattended callers pass `None` and simply do not update: nobody is there to
/// be asked, and applying anyway is what #256 was.
pub fn update_git_skill_internal(
    store: &SkillStore,
    skill_id: &str,
    proxy_url: Option<&str>,
    cancel: Option<&Arc<AtomicBool>>,
    approved_removals: Option<&str>,
) -> Result<UpdateSkillResult, AppError> {
    use crate::core::skill_update_merge::MergeMode;
    update_git_skill_with(store, skill_id, proxy_url, cancel, approved_removals, MergeMode::Never)
}

/// [`update_git_skill_internal`], merging local changes onto the new version
/// when `merge` allows it (sm-69q.6). Only callers acting for a person who
/// asked for this update pass `MergeMode::WhenLocallyChanged`.
///
/// Every update comes through here, the automatic round included, so each
/// attempt is audited once, here (sm-2eo.2).
pub fn update_git_skill_with(
    store: &SkillStore,
    skill_id: &str,
    proxy_url: Option<&str>,
    cancel: Option<&Arc<AtomicBool>>,
    approved_removals: Option<&str>,
    merge: crate::core::skill_update_merge::MergeMode,
) -> Result<UpdateSkillResult, AppError> {
    let mut started = None;
    let outcome = attempt_git_update(store, skill_id, proxy_url, cancel, approved_removals, merge, &mut started);
    log_update_outcome(store, skill_id, "git", outcome.as_ref(), started.as_ref());
    outcome
}

/// The update behind [`update_git_skill_with`]; `started` is set when it
/// starts, for the audit entry of an attempt that fails.
fn attempt_git_update(
    store: &SkillStore,
    skill_id: &str,
    proxy_url: Option<&str>,
    cancel: Option<&Arc<AtomicBool>>,
    approved_removals: Option<&str>,
    merge: crate::core::skill_update_merge::MergeMode,
    started: &mut Option<DecidedAt>,
) -> Result<UpdateSkillResult, AppError> {
    // Taken under the lock, before the network: whoever saves anything for
    // the skill while its source is read owns it from then on.
    let (skill, binding) = {
        let _lock = RepoLock::acquire_foreground("read skill for update").map_err(AppError::db)?;
        let skill = store
            .get_skill_by_id(skill_id)
            .map_err(AppError::db)?
            .ok_or_else(|| AppError::not_found("Skill not found"))?;
        let binding = Binding::of(store, &skill)?;
        *started = audit_policy::decide(store, skill_id);
        (skill, binding)
    };

    library_dir(&skill.central_path)?;
    if !matches!(skill.source_type.as_str(), "git" | "skillssh") {
        return Err(AppError::invalid_input(
            "Only git-based skills can be updated",
        ));
    }
    crate::core::pinning::refuse_update_if_pinned(&skill)?; // sm-69q.5

    let git_source = git_source_from_skill(&skill)?;
    git_fetcher::validate_git_url(&git_source.clone_url).map_err(AppError::git)?;
    let remote_revision = match git_fetcher::resolve_remote_revision(
        &git_source.clone_url,
        git_source.branch.as_deref(),
        proxy_url,
    ) {
        Ok(revision) => revision,
        Err(e) => {
            let previous = skill.remote_revision.as_deref();
            return repository_read_failed(store, &skill, &binding, previous, UpdatingMarker::NotSet, AppError::git(e.to_string()));
        }
    };

    mark_updating(store, &skill, &binding)?;

    let temp_dir = match git_fetcher::clone_repo_ref_scoped(
        &git_source.clone_url,
        git_source.branch.as_deref(),
        git_source.subpath.as_deref(),
        cancel,
        proxy_url,
        None,
    ) {
        Ok(dir) => dir,
        Err(e) => {
            let err = AppError::classify_git_error(e);
            if matches!(err.kind, crate::core::error::ErrorKind::Cancelled) {
                restore_cancelled(store, &skill, &binding)?;
                return Err(err);
            }
            return repository_read_failed(
                store,
                &skill,
                &binding,
                Some(&remote_revision),
                UpdatingMarker::Set,
                err,
            );
        }
    };
    let result = apply_git_skill_update(
        store,
        &skill,
        &binding,
        &git_source,
        &temp_dir,
        &remote_revision,
        approved_removals,
        merge,
        proxy_url,
    );
    git_fetcher::cleanup_temp(&temp_dir);
    result
}

/// What an update attempt reads its skill's source for (sm-2eo.4): the
/// source binding, the revision installed from it, the held merge, if any,
/// and how many answers were saved for the skill so far. Whoever changes one
/// of them while the source is read (keeping the skill as local, pointing it
/// elsewhere, a newer held merge, or a newer attempt that saved any answer,
/// even at the same revision, in this process or another) owns the skill
/// from then on, and the attempt's answer is dropped unwritten.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Binding {
    source_type: String,
    source_ref: Option<String>,
    source_ref_resolved: Option<String>,
    source_branch: Option<String>,
    source_subpath: Option<String>,
    source_revision: Option<String>,
    central_path: String,
    held_merge: Option<String>,
    saved_answers: u64,
}

impl Binding {
    fn of(store: &SkillStore, skill: &SkillRecord) -> Result<Self, AppError> {
        Ok(Self {
            source_type: skill.source_type.clone(),
            source_ref: skill.source_ref.clone(),
            source_ref_resolved: skill.source_ref_resolved.clone(),
            source_branch: skill.source_branch.clone(),
            source_subpath: skill.source_subpath.clone(),
            source_revision: skill.source_revision.clone(),
            central_path: skill.central_path.clone(),
            held_merge: crate::core::skill_update_merge::pending::fingerprint(&skill.id)
                .map_err(AppError::io)?,
            saved_answers: source_state::generation::current(store, &skill.id).map_err(AppError::db)?,
        })
    }

    /// The stored row of `skill_id`, if it is still bound to this. Call with
    /// the repo lock held, so the answer still holds for the write after it.
    fn bound_row(&self, store: &SkillStore, skill_id: &str) -> Result<Option<SkillRecord>, AppError> {
        let Some(current) = store.get_skill_by_id(skill_id).map_err(AppError::db)? else {
            return Ok(None);
        };
        Ok((Self::of(store, &current)? == *self).then_some(current))
    }

    /// Count the answer the attempt holding this is about to save, and
    /// return what the skill is bound to once it does. Call with the repo
    /// lock held, after [`Self::bound_row`] found the skill still bound.
    fn answered(&self, store: &SkillStore, skill_id: &str) -> Result<Self, AppError> {
        let saved_answers = source_state::generation::advance(store, skill_id).map_err(AppError::db)?;
        Ok(Self { saved_answers, ..self.clone() })
    }
}

fn binding_changed(skill: &SkillRecord) -> AppError {
    AppError::invalid_input(format!(
        "{} was removed, re-pointed, made local or updated again while its source was being read; nothing was recorded",
        skill.name
    ))
}

/// Mark `skill` as updating, if it is still bound to what this attempt reads.
fn mark_updating(store: &SkillStore, skill: &SkillRecord, binding: &Binding) -> Result<(), AppError> {
    let _lock = RepoLock::acquire_foreground("start skill update").map_err(AppError::db)?;
    if binding.bound_row(store, &skill.id)?.is_none() {
        return Err(binding_changed(skill));
    }
    store
        .update_skill_update_status(&skill.id, "updating")
        .map_err(AppError::db)
}

/// The update of `skill` was cancelled while its source was read: the status
/// it started from comes back, unless the skill has a new owner by now.
fn restore_cancelled(store: &SkillStore, skill: &SkillRecord, binding: &Binding) -> Result<(), AppError> {
    let _lock = RepoLock::acquire_foreground("restore cancelled update").map_err(AppError::db)?;
    let Some(current) = binding.bound_row(store, &skill.id)? else {
        return Err(binding_changed(skill));
    };
    if current.update_status == "updating" {
        store
            .update_skill_update_status(&skill.id, &skill.update_status)
            .map_err(AppError::db)?;
    }
    Ok(())
}

/// Whether an update attempt had marked its skill `updating` when reading
/// its repository failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UpdatingMarker {
    /// Not yet: the remote revision could not be looked up.
    NotSet,
    /// Set: the revision could not be fetched.
    Set,
}

/// Reading the repository of `skill` failed with `err`, before anything but
/// the `marker` was changed. A repository that did not answer leaves the
/// skill `source_unreachable` (sm-2eo.4): the update has an answer, not a
/// failure, so the caller can report the state, as read back under the lock
/// it is recorded under. Anything else is an error, and so is a state that
/// cannot be recorded; the skill is then not left `updating` (sm-2eo.2).
fn repository_read_failed(
    store: &SkillStore,
    skill: &SkillRecord,
    binding: &Binding,
    remote_revision: Option<&str>,
    marker: UpdatingMarker,
    err: AppError,
) -> Result<UpdateSkillResult, AppError> {
    if source_state::status_for_contact_failure(&err.message) != source_state::SOURCE_UNREACHABLE {
        if !record_failed_update(store, skill, binding, remote_revision, &err)? {
            return Err(binding_changed(skill));
        }
        return Err(err);
    }
    let unreachable = {
        let _lock = RepoLock::acquire_foreground("record unreachable source").map_err(AppError::db)?;
        if binding.bound_row(store, &skill.id)?.is_none() {
            return Err(binding_changed(skill));
        }
        let recorded = record_unreachable_unlocked(store, skill, binding, remote_revision, &err);
        if recorded.is_err() && marker == UpdatingMarker::Set {
            if let Err(restore_err) = unmark_updating_unlocked(store, skill) {
                log::warn!(
                    "could not take back the updating marker of {}: {}",
                    skill.id,
                    restore_err.message
                );
            }
        }
        recorded?
    };
    #[cfg(test)]
    if let Some(hook) = AFTER_UNREACHABLE_RECORDED.take() {
        hook();
    }
    Ok(unreachable)
}

#[cfg(test)]
thread_local! {
    /// Run by the next attempt on this thread that records an unreachable
    /// source, once it has let go of the repo lock and before it returns: a
    /// test records another answer for the skill there (sm-2eo.2).
    pub(crate) static AFTER_UNREACHABLE_RECORDED: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::Cell::new(None) };
}

/// Record that the repository of `skill` did not answer with `err`: its
/// audit row reserved first, then the state, read back before the lock is
/// let go, so the attempt reports its own diagnosis, never a later one's
/// (sm-2eo.2). Call with the repo lock held, the skill still bound to
/// `binding`.
fn record_unreachable_unlocked(
    store: &SkillStore,
    skill: &SkillRecord,
    binding: &Binding,
    remote_revision: Option<&str>,
    err: &AppError,
) -> Result<UpdateSkillResult, AppError> {
    let mut unreachable = decided_result(store, &skill.id, binding, remote_revision)?;
    unreachable.skill.update_status = source_state::SOURCE_UNREACHABLE.to_string();
    unreachable.skill.last_check_error = Some(err.message.clone());
    let decided = reserve_audit_row(store, &unreachable)?;
    let recorded = (|| -> Result<ManagedSkillDto, AppError> {
        source_state::generation::advance(store, &skill.id).map_err(AppError::db)?;
        store
            .update_skill_check_state(
                &skill.id,
                remote_revision,
                source_state::SOURCE_UNREACHABLE,
                Some(&err.message),
            )
            .map_err(AppError::db)?;
        managed_skill_by_id(store, &skill.id)
    })();
    match recorded {
        Ok(recorded) => Ok(UpdateSkillResult {
            skill: recorded,
            attempted: AttemptedSource::of(binding, remote_revision, Some(decided)),
            ..unreachable
        }),
        Err(write_err) => {
            audit_policy::abandon(store, &skill.id, &decided);
            Err(write_err)
        }
    }
}

/// Put back the status `skill` had before this attempt marked it updating,
/// if that marker is still there. Call with the repo lock held, the skill
/// still bound to what the attempt read.
fn unmark_updating_unlocked(store: &SkillStore, skill: &SkillRecord) -> Result<(), AppError> {
    let current = store.get_skill_by_id(&skill.id).map_err(AppError::db)?;
    if current.is_some_and(|current| current.update_status == "updating") {
        store
            .update_skill_update_status(&skill.id, &skill.update_status)
            .map_err(AppError::db)?;
    }
    Ok(())
}

/// What an attempt at `skill_id` that decided against `binding` and
/// `remote_revision` reports, as far as it knows when it decides under the
/// lock: nothing changed or held yet, and the skill as on record. Each
/// decision fills in its outcome before it reserves its row (sm-2eo.2).
fn decided_result(
    store: &SkillStore,
    skill_id: &str,
    binding: &Binding,
    remote_revision: Option<&str>,
) -> Result<UpdateSkillResult, AppError> {
    Ok(UpdateSkillResult {
        skill: managed_skill_by_id(store, skill_id)?,
        content_changed: false,
        pending_removals: Vec::new(),
        removal_approval: None,
        pending_overwrites: Vec::new(),
        overwrite_reason: None,
        merge: None,
        attempted: AttemptedSource::of(binding, remote_revision, None),
    })
}

/// Settle the audit hold of the skill an attempt decided `decided` for, and
/// reserve the row that outcome deserves, before the attempt changes
/// anything for it ([`audit_policy::reserve`]). An error stops the attempt
/// there (sm-2eo.2).
fn reserve_audit_row(
    store: &SkillStore,
    decided: &UpdateSkillResult,
) -> Result<DecidedAt, AppError> {
    let row = audit_policy::update_entry("git", decided);
    audit_policy::reserve(store, &decided.skill.id, row, None).map_err(AppError::db)
}

/// [`reserve_audit_row`] for an update that replaces the skill's folder with
/// `lands`, whose `.gitignore` files are `ignore_files`: its row is true only
/// once the folder has both its content and those (sm-21g).
fn reserve_applied_audit_row(
    store: &SkillStore,
    decided: &UpdateSkillResult,
    lands: crate::core::audit_log::AppliedUpdate,
    ignore_files: &[crate::core::baseline::BaselineFile],
) -> Result<DecidedAt, AppError> {
    let row = audit_policy::update_entry("git", decided).map(|row| AuditDraft {
        lands_ignore_files: Some(crate::core::baseline::ignore_manifest_digest(ignore_files)),
        ..row
    });
    audit_policy::reserve(store, &decided.skill.id, row, Some(lands)).map_err(AppError::db)
}

/// An update of `skill` failed with `err` before it changed anything, without
/// an answer about its source. `Ok(false)` when the skill has a new owner by
/// now, and nothing was written. Otherwise the failure is recorded, unless a
/// newer answer was recorded meanwhile.
fn record_failed_update(
    store: &SkillStore,
    skill: &SkillRecord,
    binding: &Binding,
    remote_revision: Option<&str>,
    err: &AppError,
) -> Result<bool, AppError> {
    let _lock = RepoLock::acquire_foreground("record failed update").map_err(AppError::db)?;
    let Some(current) = binding.bound_row(store, &skill.id)? else {
        return Ok(false);
    };
    // Only this update's own marker, or the state it started from, is ours to
    // replace; anything else is a newer answer recorded meanwhile.
    if current.update_status == "updating" || current.update_status == skill.update_status {
        source_state::generation::advance(store, &skill.id).map_err(AppError::db)?;
        write_failed_update(store, skill, remote_revision, err)?;
    }
    Ok(true)
}

/// [`record_failed_update`] for an update that failed holding the repo lock
/// it took while the skill was still bound to what it read; `binding` is the
/// one it left by counting its answer, if it got that far. Whatever changed
/// the binding since is this update's own doing, so the failure is recorded.
fn record_failed_update_locked(
    store: &SkillStore,
    skill: &SkillRecord,
    binding: &Binding,
    remote_revision: &str,
    err: &AppError,
) -> Result<(), AppError> {
    if binding.bound_row(store, &skill.id)?.is_some() {
        return write_failed_update(store, skill, Some(remote_revision), err);
    }
    let safe_msg = crate::core::backup_health::sanitize(&err.message);
    store
        .update_skill_check_state(&skill.id, Some(remote_revision), "error", Some(&safe_msg))
        .map_err(AppError::db)
}

/// A skill already in a source state keeps it, since only a new diagnosis
/// replaces the owner's state (sm-2eo.4); any other skill records the error.
fn write_failed_update(
    store: &SkillStore,
    skill: &SkillRecord,
    remote_revision: Option<&str>,
    err: &AppError,
) -> Result<(), AppError> {
    if source_state::is_source_state(&skill.update_status) {
        store.update_skill_update_status(&skill.id, &skill.update_status)
    } else {
        let safe_msg = crate::core::backup_health::sanitize(&err.message);
        store.update_skill_check_state(&skill.id, remote_revision, "error", Some(&safe_msg))
    }
    .map_err(AppError::db)
}

/// Whether the failed lookup `err` in a fetched checkout proves the skill was
/// removed upstream; see [`source_state::absence`].
fn upstream_absence_is_certain(repo_dir: &Path, source: &GitSkillSource, err: &AppError) -> bool {
    use crate::core::error::ErrorKind;
    matches!(err.kind, ErrorKind::NotFound | ErrorKind::Git)
        && source_state::absence::proves_skill_gone(
            repo_dir,
            source.subpath.as_deref(),
            source.locator_skill_id.as_deref(),
        )
}

/// Record that `skill`'s source is gone, its held merge included. A held
/// merge can never finish against a source that is gone, so it goes with the
/// write: a merge left behind would be orphaned (owner's decision, detail 3).
/// Call with the repo lock held, the skill still bound to what this attempt
/// read (its held merge included) and the answer counted.
fn record_source_gone_unlocked(
    store: &SkillStore,
    skill: &SkillRecord,
    remote_revision: &str,
) -> Result<UpdateOutcome, AppError> {
    source_state::drop_held_merge_unlocked(store, skill, || {
        store
            .update_skill_check_state(&skill.id, Some(remote_revision), source_state::SOURCE_GONE, None)
            .map_err(AppError::db)
    })?;
    Ok(UpdateOutcome::SourceGone)
}

/// Apply a fetched revision; separated from transport so local Git fixtures
/// exercise the same resolution, status writes and file guards as an update.
#[allow(clippy::too_many_arguments)]
fn apply_git_skill_update(
    store: &SkillStore,
    skill: &SkillRecord,
    binding: &Binding,
    git_source: &GitSkillSource,
    temp_dir: &Path,
    remote_revision: &str,
    approved_removals: Option<&str>,
    merge: crate::core::skill_update_merge::MergeMode,
    proxy_url: Option<&str>,
) -> Result<UpdateSkillResult, AppError> {
    crate::core::target_registry::hermes_profiles::with_wsl_probe_pass(|| {
        apply_git_skill_update_in_pass(
            store,
            skill,
            binding,
            git_source,
            temp_dir,
            remote_revision,
            approved_removals,
            merge,
            proxy_url,
        )
    })
}

#[allow(clippy::too_many_arguments)]
fn apply_git_skill_update_in_pass(
    store: &SkillStore,
    skill: &SkillRecord,
    binding: &Binding,
    git_source: &GitSkillSource,
    temp_dir: &Path,
    remote_revision: &str,
    approved_removals: Option<&str>,
    merge: crate::core::skill_update_merge::MergeMode,
    proxy_url: Option<&str>,
) -> Result<UpdateSkillResult, AppError> {
    let skill_id = skill.id.as_str();
    let mut merge_report = None;
    // Held from the final checks to the last write, and kept past a failure
    // there until it is recorded.
    let mut held_lock: Option<RepoLock> = None;
    // What the skill is bound to once this attempt counted its answer.
    let mut answered: Option<Binding> = None;
    // When it decided, with the audit row it reserved then (sm-2eo.2).
    let mut decided = None;
    // What it reports as it decides, before the outcome is filled in.
    let decided_result = || decided_result(store, skill_id, binding, Some(remote_revision));
    let update_result = (|| -> Result<UpdateOutcome, AppError> {
        git_fetcher::checkout_revision(temp_dir, remote_revision).map_err(AppError::git)?;
        let skill_dir = match resolve_skill_dir(
            temp_dir,
            git_source.subpath.as_deref(),
            git_source.locator_skill_id.as_deref(),
        ) {
            Ok(dir) => dir,
            Err(err) if upstream_absence_is_certain(temp_dir, git_source, &err) => {
                // As for an update below: locked, checked and counted before
                // the write, so a write that fails is recorded under the lock.
                held_lock = Some(RepoLock::acquire_foreground("record removed source").map_err(AppError::db)?);
                if binding.bound_row(store, skill_id)?.is_none() {
                    return Ok(UpdateOutcome::Superseded(binding_changed(skill)));
                }
                answered = Some(binding.answered(store, skill_id)?);
                let mut gone = decided_result()?;
                gone.skill.update_status = source_state::SOURCE_GONE.to_string();
                gone.skill.last_check_error = None;
                decided = Some(reserve_audit_row(store, &gone)?);
                return record_source_gone_unlocked(store, skill, remote_revision);
            }
            Err(err) => return Err(err),
        };

        let new_hash =
            crate::core::content_hash::hash_directory(&skill_dir).map_err(AppError::io)?;
        let library = Path::new(&skill.central_path);
        // sm-21g: the content hash leaves `.gitignore` out, so upstream
        // changing only its ignore rules is a change too.
        let content_changed = skill.content_hash.as_deref() != Some(new_hash.as_str())
            || !crate::core::baseline::same_ignore_files(library, &skill_dir)
                .map_err(AppError::io)?;
        let source_subpath = git_fetcher::relative_subpath(temp_dir, &skill_dir);
        // sm-69q.6: off the lock, merge local changes onto the new tree.
        let prepared = match merge {
            crate::core::skill_update_merge::MergeMode::WhenLocallyChanged => {
                crate::core::skill_update_merge::prepare(store, skill, &skill_dir, remote_revision, proxy_url)
                    .map_err(AppError::internal)?
            }
            crate::core::skill_update_merge::MergeMode::Never => None,
        };
        merge_report = prepared.as_ref().map(|p| p.report.clone());
        let content_changed = prepared.as_ref().map_or(content_changed, |p| p.changes_library());
        // sm-69q.11: upstream still matches the baseline; the differences are all local.
        let upstream_unchanged = prepared.is_none()
            && content_changed
            && crate::core::baseline::upstream_unchanged_since_baseline(
                store, skill, &new_hash, &skill_dir,
            );
        let content_changed = content_changed && !upstream_unchanged;
        let staged_source = prepared.as_ref().map_or(skill_dir.as_path(), |p| p.merged_dir());
        held_lock = Some(RepoLock::acquire_foreground("update installed skill").map_err(AppError::db)?);
        if binding.bound_row(store, skill_id)?.is_none() {
            return Ok(UpdateOutcome::Superseded(binding_changed(skill)));
        }
        // Whatever this attempt saves from here answers for the skill, so an
        // attempt that started before it is out of date.
        answered = Some(binding.answered(store, skill_id)?);
        if let Some(prepared) = &prepared {
            prepared.verify_library_unchanged().map_err(AppError::internal)?;
        }
        // sm-21g: before the library is written or a held merge keeps copies
        // of its files, nothing it would write may replace or uncover a file
        // that no backup holds.
        if prepared.is_some() || content_changed {
            use crate::core::skill_update_merge::exposure::{self, Written};
            let held_copies = prepared
                .as_ref()
                .map(|p| p.conflict_paths())
                .unwrap_or_default();
            let (upstream_tree, written) = match &prepared {
                Some(prepared) if prepared.is_held() => {
                    (prepared.upstream_dir(), Written::HeldCopies(&held_copies))
                }
                Some(prepared) => (
                    prepared.upstream_dir(),
                    Written::Tree(prepared.merged_dir()),
                ),
                None => (skill_dir.as_path(), Written::Tree(&skill_dir)),
            };
            let baseline_files = crate::core::baseline::load(skill_id)
                .ok()
                .flatten()
                .map(|b| b.files);
            exposure::ensure_update_keeps_local_only(
                library,
                upstream_tree,
                written,
                baseline_files.as_deref(),
            )
            .map_err(|err| AppError::invalid_input(err.to_string()))?;
        }
        if let Some(prepared) = &prepared {
            if prepared.is_held() {
                let held = UpdateSkillResult {
                    merge: merge_report.clone(),
                    ..decided_result()?
                };
                decided = Some(reserve_audit_row(store, &held)?);
                prepared.save_pending(skill).map_err(AppError::internal)?;
                store
                    .update_skill_check_state(&skill.id, Some(remote_revision), "update_available", None)
                    .map_err(AppError::db)?;
                crate::core::auto_round_state::remember_manual_merge_hold_unlocked(skill, &prepared.report.target_revision); // sm-2eo.7
                return Ok(UpdateOutcome::MergeHeld);
            }
        }

        // Stage first, then compare. The tree that lands in the library is the
        // installer's output, not the raw checkout — it drops `.git` and every
        // symlink — so comparing against the checkout would report a path as
        // surviving that the swap then removes.
        let staged_install = if content_changed {
            let stage = StagedSkill::new(&skill.central_path)?;
            let result = installer::install_skill_dir_to_destination(staged_source, &skill.name, &stage.contents())
                .map_err(AppError::io)?;
            Some((stage, result))
        } else {
            None
        };
        let staged_path = staged_install.as_ref().map(|(stage, _)| stage.contents());
        let copy_plan = build_copy_resync_preflight_plan(store, &skill.id)?;
        let pending = pending_removals_for_with_plan(skill, staged_path.as_deref(), &copy_plan)?;
        // A merged tree carries over local changes, and a metadata-only update
        // never replaces them.
        let overwrites = match staged_path.as_deref() {
            Some(path) if prepared.is_none() => crate::core::baseline::pending_overwrites(store, skill, path)
                .map_err(AppError::internal)?,
            _ => Default::default(),
        };

        // A confirmation answers one exact question: this revision, this list
        // as shown. It closes the window while the dialog is open — a push, or
        // a file that changes the list, re-asks. Note a directory the new
        // version drops is one entry, so a file created *inside* it afterwards
        // does not change the list; approving `outputs/` approves the subtree. It cannot close the window
        // between this scan and the removal itself: the repo lock holds off
        // Skills Manager, not the agent processes writing into these very
        // directories. Narrowing that further needs the directories frozen
        // before the scan, not another scan.
        let approval = held_approval_token(remote_revision, &pending, &overwrites.files);
        if (!pending.is_empty() || !overwrites.is_empty()) && approved_removals != Some(approval.as_str()) {
            // Declining is not a failure: nothing was touched and the update is
            // still waiting. Clear the `updating` marker here, inside the lock,
            // rather than after releasing it — doing it later lets a concurrent
            // update overwrite the state, and swallowing the error would leave
            // the skill showing "updating" forever.
            let held = UpdateSkillResult {
                pending_removals: pending.clone(),
                removal_approval: Some(approval.clone()),
                pending_overwrites: overwrites.files.clone(),
                overwrite_reason: overwrites.reason,
                merge: merge_report.clone(),
                ..decided_result()?
            };
            decided = Some(reserve_audit_row(store, &held)?);
            store
                .update_skill_check_state(
                    &skill.id,
                    Some(remote_revision),
                    "update_available",
                    None,
                )
                .map_err(AppError::db)?;
            crate::core::auto_round_state::remember_hold_unlocked(skill, remote_revision, &pending); // sm-2eo.3: what this staged
            crate::core::auto_round_state::remember_manual_hold_unlocked(skill, remote_revision, &pending); // sm-2eo.7
            return Ok(UpdateOutcome::Held { pending, approval, overwrites });
        }

        if let Some((stage, install_result)) = staged_install {
            let applied = UpdateSkillResult {
                content_changed: true,
                merge: merge_report.clone(),
                ..decided_result()?
            };
            let lands = crate::core::audit_log::AppliedUpdate {
                skill_dir: skill.central_path.clone(),
                content_hash: install_result.content_hash.clone(),
            };
            let ignore_files_before =
                crate::core::baseline::ignore_manifest_of(library).map_err(AppError::io)?;
            let ignore_files_after = crate::core::baseline::ignore_manifest_of(&stage.contents())
                .map_err(AppError::io)?;
            decided = Some(reserve_applied_audit_row(
                store,
                &applied,
                lands,
                &ignore_files_after,
            )?);
            // sm-21g: until every copy has the new `.gitignore` files, even
            // past a failure below, the old ones mark the copies behind.
            if ignore_files_after != ignore_files_before {
                crate::core::baseline::remember_replaced_ignore_files(
                    skill_id,
                    &ignore_files_before,
                    &ignore_files_after,
                )
                .map_err(AppError::io)?;
            }
            swap_skill_directory(&stage.contents(), Path::new(&skill.central_path))?;
            // Its row is true from here, whatever replaces the folder later.
            if let Some(decided) = &decided {
                audit_policy::note_landed(store, decided);
            }
            store
                .update_skill_source_metadata(
                    &skill.id,
                    Some(&git_source.clone_url),
                    source_subpath.as_deref(),
                    git_source.branch.as_deref(),
                    Some(remote_revision),
                )
                .map_err(AppError::db)?;
            store
                .update_skill_after_install(
                    &skill.id,
                    &skill.name,
                    install_result.description.as_deref(),
                    Some(remote_revision),
                    Some(remote_revision),
                    Some(&install_result.content_hash),
                    "up_to_date",
                )
                .map_err(AppError::db)?;
            resync_copies_after_update_with_plan(store, &skill.id, library, Some(&copy_plan))?;
            // sm-2eo.7 R11: accepting a revision is no choice of source.
            let fetched = SkillEdit::FetchedUpdate { before: skill };
            sync_metadata::write_skill_edit_unlocked(store, &skill.id, fetched)
                .map_err(AppError::db)?;
        } else {
            let unchanged = UpdateSkillResult {
                merge: merge_report.clone(),
                ..decided_result()?
            };
            decided = Some(reserve_audit_row(store, &unchanged)?);
            store
                .update_skill_source_metadata(
                    &skill.id,
                    Some(&git_source.clone_url),
                    source_subpath.as_deref(),
                    git_source.branch.as_deref(),
                    Some(remote_revision),
                )
                .map_err(AppError::db)?;
            store
                .update_skill_check_state(&skill.id, Some(remote_revision), "up_to_date", None)
                .map_err(AppError::db)?;
            resync_copies_after_update_with_plan(store, &skill.id, library, Some(&copy_plan))?;
            let fetched = SkillEdit::FetchedUpdate { before: skill };
            sync_metadata::write_skill_edit_unlocked(store, &skill.id, fetched)
                .map_err(AppError::db)?;
        }
        let origin = match prepared {
            Some(_) => crate::core::baseline::Origin::Merge,
            None => crate::core::baseline::Origin::Update,
        };
        if !prepared.as_ref().is_some_and(|p| p.is_noop()) && !upstream_unchanged {
            crate::core::baseline::on_upstream_accepted_unlocked(&skill.id, &skill.name, remote_revision, origin, &skill_dir);
        } else {
            crate::core::auto_round_state::forget_hold_unlocked(&skill.id); // sm-2eo.3: as the baseline hook does
        }
        // The held merge this applied is done with. Removed under the lock,
        // so a newer one saved later is not taken with it.
        if prepared.is_some() {
            if let Err(err) = crate::core::skill_update_merge::pending::remove(&skill.id) {
                log::warn!("could not remove the applied pending merge of {skill_id}: {err:#}");
            }
        }
        Ok(UpdateOutcome::Applied { content_changed })
    })();

    let failed_under_lock = update_result.is_err() && held_lock.is_some();
    if let (true, Err(err)) = (failed_under_lock, &update_result) {
        let own_binding = answered.as_ref().unwrap_or(binding);
        if let Err(write_err) = record_failed_update_locked(store, skill, own_binding, remote_revision, err) {
            log::warn!("could not record the failed update of {skill_id}: {}", write_err.message);
        }
        // Still under the lock: the failure it reports stands for what it
        // reserved (sm-2eo.2).
        if let Some(decided) = &decided {
            audit_policy::abandon(store, skill_id, decided);
        }
    }

    match update_result {
        Ok(UpdateOutcome::Superseded(err)) => Err(err),
        Ok(outcome) => {
            let applied = matches!(outcome, UpdateOutcome::Applied { .. });
            let (content_changed, pending_removals, removal_approval, mut overwrites) = match outcome {
                UpdateOutcome::Applied { content_changed } => (content_changed, Vec::new(), None, Default::default()),
                UpdateOutcome::Held { pending, approval, overwrites } => (false, pending, Some(approval), overwrites),
                UpdateOutcome::MergeHeld | UpdateOutcome::SourceGone | UpdateOutcome::Superseded(_) => {
                    (false, Vec::new(), None, Default::default())
                }
            };
            let mut result = UpdateSkillResult {
                skill: managed_skill_by_id(store, skill_id)?,
                content_changed,
                pending_removals,
                removal_approval,
                pending_overwrites: overwrites.files.clone(),
                overwrite_reason: overwrites.reason,
                merge: merge_report,
                // Checked under the lock to be what the skill was bound to.
                attempted: AttemptedSource::of(binding, Some(remote_revision), decided),
            };
            drop(held_lock);
            // Off the lock: may probe upstream for the baseline's revision.
            crate::core::baseline::refine_unknown_reason(&mut overwrites, skill, proxy_url);
            result.overwrite_reason = overwrites.reason;
            // A held merge is recorded as the update's hold, and a merge that
            // carried the same local edits again merged nothing (sm-2eo.2).
            let merged = crate::core::update_outcome::UpdateOutcome::from_git_update(&result)
                == crate::core::update_outcome::UpdateOutcome::Merged;
            if let Some(report) = result.merge.as_ref().filter(|_| merged) {
                crate::core::skill_update_merge::log_merge(store, skill, report, applied);
            }
            Ok(result)
        }
        Err(e) if failed_under_lock => Err(e),
        // Only a failure under the lock still holds it, so this is recorded off it.
        Err(e) => match record_failed_update(store, skill, binding, Some(remote_revision), &e) {
            Ok(true) => Err(e),
            Ok(false) => Err(binding_changed(skill)),
            Err(write_err) => {
                log::warn!("could not record the failed update of {skill_id}: {}", write_err.message);
                Err(e)
            }
        },
    }
}

#[derive(Debug, Serialize)]
pub struct SetSourceResult {
    pub skill_id: String,
    pub name: String,
    /// Source type before the change (`local`, `import`, `git`, `skillssh`).
    pub previous_source_type: String,
    pub previous_source_ref: Option<String>,
    pub clone_url: String,
    pub subpath: Option<String>,
    pub branch: Option<String>,
    pub revision: String,
    /// Whether the new source's content differs from the hash recorded for the
    /// library copy. False means the re-point is metadata-only — no file is
    /// rewritten. Compared against the recorded hash, not a fresh hash of the
    /// central directory, so hand-edits made after install do not count as a
    /// difference (and are left in place, since no file work runs).
    pub content_changed: bool,
    pub dry_run: bool,
}

/// Resolve the skill directory inside a fresh checkout, strictly.
///
/// Unlike [`resolve_skill_dir`], an explicit subpath that does not land on a
/// valid skill directory inside `repo_dir` is an error rather than a silent
/// fallback to repo-wide discovery. Re-pointing establishes a *new* source of
/// truth for an already-installed skill, so guessing is worse than failing: a
/// typo would otherwise install some unrelated directory — or the whole repo —
/// over the existing central copy.
fn resolve_repoint_skill_dir(repo_dir: &Path, subpath: Option<&str>) -> Result<PathBuf, AppError> {
    let Some(subpath) = subpath else {
        return if is_valid_skill_dir(repo_dir) {
            Ok(repo_dir.to_path_buf())
        } else {
            Err(AppError::invalid_input(
                "Repository root is not a skill directory (no SKILL.md); pass --subpath",
            ))
        };
    };

    // `Path::join` returns the argument verbatim when it is absolute, and `..`
    // segments climb out, so the candidate must be checked before it is used.
    // `is_path_safe` canonicalizes both sides, which also catches symlinks that
    // point outside the checkout.
    let candidate = repo_dir.join(subpath);
    if !path_guard::is_path_safe(repo_dir, &candidate) {
        return Err(AppError::invalid_input(format!(
            "Subpath '{subpath}' resolves outside the repository"
        )));
    }
    if !candidate.is_dir() {
        return Err(AppError::not_found(format!(
            "Subpath '{subpath}' does not exist in the repository"
        )));
    }
    if !is_valid_skill_dir(&candidate) {
        return Err(AppError::invalid_input(format!(
            "Subpath '{subpath}' is not a skill directory (no SKILL.md)"
        )));
    }
    Ok(candidate)
}

/// Re-point an installed skill at a git source **in place**.
///
/// The skill row is updated by id, so the skill id, tags, preset membership and
/// deployment targets all survive. This is the only safe way to convert a
/// `local` skill to a `git` one: `install` reuses a central directory only when
/// the content hash matches exactly (see `installer::unique_skill_dest`) and
/// otherwise silently allocates `<name>-2`, while `remove` + `install` drops the
/// id and everything keyed to it.
///
/// When the new source's content differs from the current central copy the
/// command refuses unless `force` is set. Re-pointing is not an update: the
/// remote is not yet known to be the authoritative copy, so overwriting local
/// content that may exist nowhere else has to be a deliberate choice.
#[allow(clippy::too_many_arguments)]
pub fn set_git_source_internal(
    store: &SkillStore,
    skill_id: &str,
    git_url: &str,
    subpath: Option<&str>,
    branch: Option<&str>,
    proxy_url: Option<&str>,
    force: bool,
    dry_run: bool,
) -> Result<SetSourceResult, AppError> {
    let skill = store
        .get_skill_by_id(skill_id)
        .map_err(AppError::db)?
        .ok_or_else(|| AppError::not_found("Skill not found"))?;

    library_dir(&skill.central_path)?;
    // Validate before parsing: resolving a GitHub tree URL runs `ls-remote`, so
    // an unvalidated URL would reach the network first. `install` validates its
    // raw input the same way.
    git_fetcher::validate_git_url(git_url).map_err(AppError::git)?;
    let parsed = git_fetcher::parse_git_source_resolved(git_url, proxy_url);

    // An explicit flag wins over whatever the URL encodes. `--subpath ""` is the
    // caller saying "the skill is at the repo root", which is distinct from
    // omitting the flag and letting the URL decide.
    let branch = branch.map(str::to_string).or_else(|| parsed.branch.clone());
    let subpath = match subpath {
        Some("") => None,
        Some(value) => Some(value.to_string()),
        None => parsed.subpath.clone(),
    };

    let remote_revision =
        git_fetcher::resolve_remote_revision(&parsed.clone_url, branch.as_deref(), proxy_url)
            .map_err(|e| AppError::git(e.to_string()))?;

    let temp_dir = git_fetcher::clone_repo_ref_scoped(
        &parsed.clone_url,
        branch.as_deref(),
        subpath.as_deref(),
        None,
        proxy_url,
        None,
    )
    .map_err(AppError::classify_git_error)?;

    // Nothing before this point has written to the store, so a failure during
    // the network phase leaves no state to unwind — in particular the skill is
    // never left stuck in `updating`.
    let marked_updating = std::cell::Cell::new(false);
    let source_committed = std::cell::Cell::new(false);
    let outcome = (|| -> Result<(String, bool), AppError> {
        git_fetcher::checkout_revision(&temp_dir, &remote_revision).map_err(AppError::git)?;
        let skill_dir = resolve_repoint_skill_dir(&temp_dir, subpath.as_deref())?;
        let resolved_subpath = git_fetcher::relative_subpath(&temp_dir, &skill_dir);

        let new_hash =
            crate::core::content_hash::hash_directory(&skill_dir).map_err(AppError::io)?;
        // sm-21g: other ignore rules are other content, which only --force replaces.
        let content_changed = skill.content_hash.as_deref() != Some(new_hash.as_str())
            || !crate::core::baseline::same_ignore_files(
                Path::new(&skill.central_path),
                &skill_dir,
            )
            .map_err(AppError::io)?;

        // Report before refusing: inspecting a skill whose content differs is
        // exactly what --dry-run is for, so it must not need --force to run.
        if dry_run {
            return Ok((resolved_subpath.unwrap_or_default(), content_changed));
        }
        if content_changed && !force {
            return Err(AppError::invalid_input(
                "New source content differs from the current library copy; \
                 re-run with --dry-run to inspect, or --force to overwrite",
            ));
        }

        let _lock = RepoLock::acquire_foreground("set skill source").map_err(AppError::db)?;

        // The clone happened outside the lock, so the skill may have been
        // removed or re-pointed meanwhile. Re-read and refuse to apply a
        // decision made against a stale snapshot.
        let current = store
            .get_skill_by_id(skill_id)
            .map_err(AppError::db)?
            .ok_or_else(|| AppError::not_found("Skill was removed while fetching the source"))?;
        if current.central_path != skill.central_path
            || current.content_hash != skill.content_hash
            || current.source_type != skill.source_type
            || current.source_ref != skill.source_ref
        {
            return Err(AppError::invalid_input(
                "Skill changed while fetching the source; re-run the command",
            ));
        }
        // Counted before anything is written: the new source answers for the
        // skill, so an update that started before it is out of date.
        source_state::generation::advance(store, &skill.id).map_err(AppError::db)?;

        store
            .update_skill_update_status(skill_id, "updating")
            .map_err(AppError::db)?;
        marked_updating.set(true);

        // Identical content needs no file work — swapping would rewrite the
        // central copy for a metadata-only change, and `installer` does not
        // copy exactly the set of files `content_hash` covers, so the rewrite
        // could alter files while still reporting `content_changed: false`.
        let description = if content_changed {
            let stage = StagedSkill::new(&skill.central_path)?;
            let staged_path = stage.contents();
            let install_result =
                installer::install_skill_dir_to_destination(&skill_dir, &skill.name, &staged_path)
                    .map_err(AppError::io)?;
            ensure_replacement_keeps_local_only("Re-point", &skill, &staged_path, false)?;
            swap_skill_directory(&staged_path, Path::new(&skill.central_path))?;
            install_result.description
        } else {
            skill.description.clone()
        };

        store
            .update_skill_after_reinstall(
                &skill.id,
                &skill.name,
                description.as_deref(),
                "git",
                Some(&parsed.original_url),
                Some(&parsed.clone_url),
                resolved_subpath.as_deref(),
                branch.as_deref(),
                Some(&remote_revision),
                Some(&remote_revision),
                Some(&new_hash),
                "up_to_date",
            )
            .map_err(AppError::db)?;
        source_committed.set(true);
        // A hold against the old source is over (sm-2eo.2).
        audit_policy::end_hold(store, &skill.id);
        crate::core::target_registry::hermes_profiles::with_wsl_probe_pass(|| {
            resync_copy_targets(store, &skill.id)
        })?;
        sync_metadata::write_skill_edit_unlocked(store, &skill.id, SkillEdit::Source)
            .map_err(AppError::db)?;
        crate::core::baseline::on_upstream_accepted_unlocked(&skill.id, &skill.name, &remote_revision, crate::core::baseline::Origin::Install, &skill_dir);
        Ok((resolved_subpath.unwrap_or_default(), content_changed))
    })();

    git_fetcher::cleanup_temp(&temp_dir);

    match outcome {
        Ok((resolved_subpath, content_changed)) => Ok(SetSourceResult {
            skill_id: skill.id,
            name: skill.name,
            previous_source_type: skill.source_type,
            previous_source_ref: skill.source_ref,
            clone_url: parsed.clone_url,
            subpath: (!resolved_subpath.is_empty()).then_some(resolved_subpath),
            branch,
            revision: remote_revision,
            content_changed,
            dry_run,
        }),
        Err(e) => {
            // Only clear `updating` if this call actually set it. A refusal
            // (bad subpath, content differs without --force) touched nothing,
            // so marking the skill as errored would be a lie.
            //
            // `update_skill_check_state` always writes the revision column, so
            // it has to be given the one that matches whichever source the row
            // now describes: the new source's revision once the re-point
            // committed, otherwise the revision the old source already had.
            // Passing the newly resolved revision unconditionally would file a
            // commit from the new repo under a skill still pointing at the old
            // one; passing None would blank a revision that is still valid.
            if marked_updating.get() {
                let revision = if source_committed.get() {
                    Some(remote_revision.as_str())
                } else {
                    skill.remote_revision.as_deref()
                };
                let _ = store.update_skill_check_state(
                    skill_id,
                    revision,
                    "error",
                    Some(&e.message),
                );
            }
            Err(e)
        }
    }
}

/// What keeping a skill as a local skill did, or would do with `dry_run`.
#[derive(Debug, Serialize)]
pub struct KeepLocalResult {
    pub skill_id: String,
    pub name: String,
    /// Source type before the change (`git` or `skillssh`), or `local` when
    /// an earlier keep-local already changed it.
    pub previous_source_type: String,
    /// What it was installed from, else the URL it was fetched from, without
    /// credentials, query or fragment.
    pub previous_source_ref: Option<String>,
    pub previous_update_status: String,
    pub dry_run: bool,
}

/// Keep a git or skills.sh skill's library copy as a local skill, in place:
/// the owner's way out of `source_gone` or `source_unreachable` when no other
/// source will do (sm-2eo.4). `skills set-source --local` and the app's "Keep
/// as local skill" both come here.
///
/// The id, name, library folder and its files, deployments, presets, tags,
/// notes and watched upstreams all stay. What only meant something against
/// the old source goes: its URL, branch, subpath and revisions, the update
/// status, a held merge, the baseline, and a pin (a pin holds a revision of
/// that source). Those files are removed only once the skill is saved as
/// local, so a run stopped before that leaves the git skill it was, whole. A
/// run stopped after leaves files that a skill with no source ignores; the
/// next start removes them, and so does keeping the skill as local again.
pub fn keep_skill_as_local_internal(
    store: &SkillStore,
    skill_id: &str,
    dry_run: bool,
) -> Result<KeepLocalResult, AppError> {
    let _lock = RepoLock::acquire_foreground("keep skill as local").map_err(AppError::db)?;
    let skill = store
        .get_skill_by_id(skill_id)
        .map_err(AppError::db)?
        .ok_or_else(|| AppError::not_found("Skill not found"))?;
    let already_local = source_state::has_no_source(&skill);
    if !already_local && !matches!(skill.source_type.as_str(), "git" | "skillssh") {
        return Err(AppError::invalid_input(format!(
            "{} is not a git or skills.sh skill; only those can be kept as local skills",
            skill.name
        )));
    }
    let library = library_dir(&skill.central_path)?;
    if !library.is_dir() {
        return Err(AppError::not_found(format!(
            "The library copy of {} is missing ({}); there is nothing to keep",
            skill.name, skill.central_path
        )));
    }
    let previous_source_ref = skill
        .source_ref
        .as_deref()
        .or(skill.source_ref_resolved.as_deref())
        .map(source_state::redacted_source);
    let result = KeepLocalResult {
        skill_id: skill.id.clone(),
        name: skill.name.clone(),
        previous_source_type: skill.source_type.clone(),
        previous_source_ref: previous_source_ref.clone(),
        previous_update_status: skill.update_status.clone(),
        dry_run,
    };
    if dry_run {
        return Ok(result);
    }

    let source_files = source_state::source_files(&skill.id)?;
    if already_local {
        // A run that stopped before writing the metadata is finished here.
        sync_metadata::write_skill_edit_unlocked(store, &skill.id, SkillEdit::Source)
            .map_err(AppError::db)?;
        // If a prior keep-local stopped or failed before converting its
        // upstream baseline into a durable checkpoint (keeping_local marker
        // still present), finish conversion before deleting source files
        // (CODEX-7). Always call `convert_to_checkpoint_unlocked` rather than
        // checking file existence so a blocking/corrupt checkpoint path fails closed.
        let marker_present = crate::core::skill_update_merge::pending::keeping_local_marker_for(&skill.id)
            .is_ok_and(|path| std::fs::symlink_metadata(&path).is_ok());
        let has_upstream_file =
            crate::core::fork_files::path_for(crate::core::fork_files::ForkConcern::Baseline, &skill.id)
                .is_ok_and(|path| std::fs::symlink_metadata(&path).is_ok());
        if marker_present || has_upstream_file {
            crate::core::baseline::convert_to_checkpoint_unlocked(&skill.id, &library)
                .map_err(AppError::io)?;
        }
    } else {
        // Noted before the row changes, so a hard stop between the row and
        // the synced metadata leaves the next start a note to finish from;
        // see `source_state::recover_at_startup`.
        source_state::note_keeping_local(&skill.id)?;
        if let Err(err) = save_as_local(store, &skill) {
            source_state::clear_keeping_local(&skill.id);
            return Err(err);
        }
        // Convert the upstream baseline into a durable `fork-checkpoint.<id>.json`
        // BEFORE deleting `fork-baseline.<id>.json` or clearing the keeping-local
        // transition marker (CODEX-7/CODEX-8). On error, preserve the upstream
        // baseline, base ref, and marker so retry or startup recovery can finish it.
        crate::core::baseline::convert_to_checkpoint_unlocked(&skill.id, &library)
            .map_err(AppError::io)?;
    }
    source_state::forget_source_files_unlocked(&skill.id, &source_files);
    source_state::clear_keeping_local(&skill.id);
    // With no source, nothing holds it (sm-2eo.2).
    audit_policy::end_hold(store, &skill.id);

    let detail = if !already_local {
        let previous = previous_source_ref.as_deref().unwrap_or("an unrecorded source");
        format!("was {} from {previous} ({})", skill.source_type, skill.update_status)
    } else if !source_files.is_empty() {
        "finished: removed what an earlier keep-local left behind".to_string()
    } else {
        return Ok(result);
    };
    store.log_audit(
        AuditDraft::new("keep_local")
            .skill(skill.id.clone(), skill.name.clone())
            .detail(detail)
            .ok(),
    );
    Ok(result)
}

/// Save `skill` as a local skill with no source, in the database and then in
/// the synced metadata. When either write fails, the row is put back so the
/// skill stays the git skill it was; its source files were never touched.
/// While a reindex is put off, the change is kept before this returns, and
/// so before the caller removes the source files (sm-2eo.7 R10).
fn save_as_local(store: &SkillStore, skill: &SkillRecord) -> Result<(), AppError> {
    source_state::generation::advance(store, &skill.id).map_err(AppError::db)?;
    store
        .update_skill_after_reinstall(
            &skill.id,
            &skill.name,
            skill.description.as_deref(),
            "local",
            None,
            None,
            None,
            None,
            None,
            None,
            skill.content_hash.as_deref(),
            "local_only",
        )
        .map_err(AppError::db)?;
    let write_metadata = || {
        sync_metadata::write_skill_edit_unlocked(store, &skill.id, SkillEdit::Source)
    };
    let Err(err) = write_metadata() else {
        return Ok(());
    };
    if let Err(undo_err) = store.upsert_skill(skill) {
        log::error!("could not restore the source of {}: {undo_err:#}", skill.id);
    } else if let Err(rewrite_err) = write_metadata() {
        log::warn!("could not rewrite the metadata of {}: {rewrite_err:#}", skill.id);
    }
    Err(AppError::db(err))
}

/// Re-import a local skill from its recorded source path.
///
/// `approved_removals` mirrors the git path: without it — or with one that no
/// longer matches the recomputed list — a re-import that would take away files
/// the source does not have stops and reports them.
///
/// Every re-import comes through here, so each attempt is audited once, here
/// (sm-2eo.2).
pub fn reimport_local_skill_internal(
    store: &SkillStore,
    skill_id: &str,
    approved_removals: Option<&str>,
) -> Result<ReimportSkillResult, AppError> {
    let mut started = None;
    let outcome = attempt_reimport(store, skill_id, approved_removals, &mut started);
    log_reimport_outcome(store, skill_id, outcome.as_ref(), started.as_ref());
    outcome
}

/// The re-import behind [`reimport_local_skill_internal`]; `started` is set
/// when it starts, for the audit entry of an attempt that fails.
fn attempt_reimport(
    store: &SkillStore,
    skill_id: &str,
    approved_removals: Option<&str>,
    started: &mut Option<DecidedAt>,
) -> Result<ReimportSkillResult, AppError> {
    let skill = store
        .get_skill_by_id(skill_id)
        .map_err(AppError::db)?
        .ok_or_else(|| AppError::not_found("Skill not found"))?;
    *started = audit_policy::decide(store, skill_id);

    library_dir(&skill.central_path)?;
    if !matches!(skill.source_type.as_str(), "local" | "import") {
        return Err(AppError::invalid_input(
            "Only local skills can be reimported",
        ));
    }

    if source_state::has_no_source(&skill) {
        return Err(AppError::invalid_input(format!(
            "{} is a local skill with no source folder; there is nothing to refresh it from",
            skill.name
        )));
    }
    let source_path = skill
        .source_ref
        .clone()
        .ok_or_else(|| AppError::not_found("Local skill is missing its original source path"))?;
    let path = PathBuf::from(&source_path);
    if !path.exists() {
        store
            .update_skill_check_state(
                &skill.id,
                None,
                "source_missing",
                Some("Original source path no longer exists"),
            )
            .map_err(AppError::db)?;
        return Err(AppError::not_found("Original source path no longer exists"));
    }

    store
        .update_skill_update_status(skill_id, "updating")
        .map_err(AppError::db)?;

    // When it decided, for its audit entry (sm-2eo.2).
    let mut decided = None;
    let result = crate::core::target_registry::hermes_profiles::with_wsl_probe_pass(|| {
        (|| -> Result<(Vec<PendingRemoval>, Option<String>, bool), AppError> {
            let _lock =
                RepoLock::acquire_foreground("reimport local skill").map_err(AppError::db)?;
            decided = audit_policy::decide(store, skill_id);
            let stage = StagedSkill::new(&skill.central_path)?;
            let staged_path = stage.contents();
            let install_result = installer::install_from_local_to_destination(
                &path,
                Some(&skill.name),
                &staged_path,
            )
            .map_err(AppError::io)?;
            ensure_replacement_keeps_local_only("Re-import", &skill, &staged_path, true)?;

            // Same replacement, same guard. Re-importing is explicit about the
            // *source*, not about discarding whatever has accumulated in the
            // library since — and for a local skill the "update" button runs this,
            // so leaving it uncovered would guard one path and not its twin.
            let copy_plan = build_copy_resync_preflight_plan(store, &skill.id)?;
            let pending = pending_removals_for_with_plan(&skill, Some(&staged_path), &copy_plan)?;
            // Bound to the set itself, not to a constant. A constant would match on
            // the approving call no matter what the recomputed list said, so a file
            // written while the dialog was open would be deleted having never been
            // shown — which is the whole failure this is here to prevent.
            let approval = removal_approval_token(REIMPORT_APPROVAL_DOMAIN, &pending);
            if !pending.is_empty() && approved_removals != Some(approval.as_str()) {
                // Restore the status this started from rather than asserting one:
                // declining changed nothing, so nothing about the skill's state
                // should read differently afterwards.
                store
                    .update_skill_update_status(&skill.id, &skill.update_status)
                    .map_err(AppError::db)?;
                return Ok((pending, Some(approval), false));
            }

            // A source that matches the library copy exactly leaves the copy in
            // place, and the re-import changed something only if it put a drifted
            // deployed copy right (sm-2eo.2).
            let library = Path::new(&skill.central_path);
            let library_changed = !trees_match(&staged_path, library);
            if library_changed {
                swap_skill_directory(&staged_path, library)?;
            }
            store
                .update_skill_after_install(
                    &skill.id,
                    &skill.name,
                    install_result.description.as_deref(),
                    None,
                    None,
                    Some(&install_result.content_hash),
                    "local_only",
                )
                .map_err(AppError::db)?;
            let copies_rewritten =
                resync_stale_copies_with_plan(store, &skill.id, Some(&copy_plan))?;
            sync_metadata::write_all_from_db_unlocked(store).map_err(AppError::db)?;
            Ok((Vec::new(), None, library_changed || copies_rewritten > 0))
        })()
    });

    match result {
        Ok((pending_removals, removal_approval, content_changed)) => Ok(ReimportSkillResult {
            skill: managed_skill_by_id(store, skill_id)?,
            content_changed,
            pending_removals,
            removal_approval,
            attempted: AttemptedSource::local(&source_path, decided),
        }),
        Err(e) => {
            let _ = store.update_skill_check_state(skill_id, None, "error", Some(&e.message));
            Err(e)
        }
    }
}

pub fn store_installed_skill_unlocked(
    store: &SkillStore,
    result: &installer::InstallResult,
    metadata: &InstallSourceMetadata,
    active_scenario_id: Option<&str>,
) -> Result<String, AppError> {
    // A failed registration takes back the row and folder this install
    // created, so neither is left without the other (sm-69q.20).
    let central_path = result.central_path.to_string_lossy().to_string();
    let had_record = store
        .get_skill_by_central_path(&central_path)
        .map_err(AppError::db)?
        .is_some();
    let skill_id = store_installed_skill_inner(store, result, metadata, active_scenario_id).inspect_err(|_| {
        let inserted = (!had_record)
            .then(|| store.get_skill_by_central_path(&central_path).ok().flatten())
            .flatten();
        // A row inserted here has a new id (`Uuid::new_v4`): no metadata file
        // of it was there before.
        let inserted = inserted.as_ref().map(|skill| InsertedRow {
            id: &skill.id,
            record_was_there: false,
        });
        crate::core::skill_placement::undo_new_install(
            store,
            inserted,
            &result.central_path,
            result.created_folder,
        );
    })?;
    // Installed afresh: any hold from before is over (sm-2eo.2).
    audit_policy::end_hold(store, &skill_id);
    Ok(skill_id)
}

fn store_installed_skill_inner(
    store: &SkillStore,
    result: &installer::InstallResult,
    metadata: &InstallSourceMetadata,
    active_scenario_id: Option<&str>,
) -> Result<String, AppError> {
    let now = chrono::Utc::now().timestamp_millis();
    let central_path = result.central_path.to_string_lossy().to_string();

    if let Some(existing) = store
        .get_skill_by_central_path(&central_path)
        .map_err(AppError::db)?
    {
        store
            .update_skill_after_reinstall(
                &existing.id,
                &result.name,
                result.description.as_deref(),
                &metadata.source_type,
                metadata.source_ref.as_deref(),
                metadata.source_ref_resolved.as_deref(),
                metadata.source_subpath.as_deref(),
                metadata.source_branch.as_deref(),
                metadata.source_revision.as_deref(),
                metadata.remote_revision.as_deref(),
                Some(&result.content_hash),
                &metadata.update_status,
            )
            .map_err(AppError::db)?;
        if let Some(scenario_id) = active_scenario_id {
            store
                .add_skill_to_scenario(scenario_id, &existing.id)
                .map_err(AppError::db)?;
        }
        sync_metadata::write_skill_edit_unlocked(store, &existing.id, SkillEdit::Source)
            .map_err(AppError::db)?;
        crate::core::baseline::on_installed_unlocked(&existing.id, &metadata.source_type, metadata.source_revision.as_deref(), &result.central_path);

        if let Some(scenario_id) = active_scenario_id {
            if let Err(e) =
                super::presets::sync_skill_to_active_preset(store, scenario_id, &existing.id)
            {
                log::warn!("Failed to sync reinstalled skill to preset: {e}");
            }
        }

        return Ok(existing.id);
    }

    let id = uuid::Uuid::new_v4().to_string();

    let record = SkillRecord {
        id: id.clone(),
        name: result.name.clone(),
        description: result.description.clone(),
        source_type: metadata.source_type.clone(),
        source_ref: metadata.source_ref.clone(),
        source_ref_resolved: metadata.source_ref_resolved.clone(),
        source_subpath: metadata.source_subpath.clone(),
        source_branch: metadata.source_branch.clone(),
        source_revision: metadata.source_revision.clone(),
        remote_revision: metadata.remote_revision.clone(),
        central_path,
        content_hash: Some(result.content_hash.clone()),
        enabled: true,
        created_at: now,
        updated_at: now,
        status: "ok".to_string(),
        update_status: metadata.update_status.clone(),
        last_checked_at: Some(now),
        last_check_error: None,
    };

    store.insert_skill(&record).map_err(AppError::db)?;
    if let Some(scenario_id) = active_scenario_id {
        store
            .add_skill_to_scenario(scenario_id, &id)
            .map_err(AppError::db)?;
    }
    // This skill's own file first: the full rewrite below fsyncs every file,
    // and a crash during it must not leave the new folder without one.
    crate::core::skill_placement::write_skill_metadata_unlocked(store, &id)
        .map_err(AppError::db)?;
    sync_metadata::write_all_from_db_unlocked(store).map_err(AppError::db)?;
    crate::core::baseline::on_installed_unlocked(&id, &metadata.source_type, metadata.source_revision.as_deref(), &result.central_path);

    if let Some(scenario_id) = active_scenario_id {
        if let Err(e) = super::presets::sync_skill_to_active_preset(store, scenario_id, &id) {
            log::warn!("Failed to sync newly installed skill to preset: {e}");
        }
    }

    Ok(id)
}

/// Check one skill end to end: resolve its remote, then write the status.
///
/// The caller must **not** hold the central-repo lock — the resolution here is
/// a network call. Paths that need the lock take it around
/// [`check_skill_update_internal_with_remote`] only, after prefetching.
pub fn check_skill_update_internal(
    store: &SkillStore,
    skill_id: &str,
    force: bool,
    proxy_url: Option<&str>,
) -> Result<ManagedSkillDto, AppError> {
    let prefetched = prefetch_skill_remote(store, skill_id, force, proxy_url);
    check_with_fresh_reads(store, skill_id, force, proxy_url, prefetched, || {
        RepoLock::acquire_foreground("check skill update").map_err(AppError::db)
    })
}

/// How writing one skill's update status from a read went.
#[derive(Debug)]
pub enum ApplyPrefetchedOutcome {
    /// Recorded, or there was nothing to record: the skill as it is now.
    Applied(ManagedSkillDto),
    /// Nothing was written: the skill's row is no longer as the read was
    /// made for (a repoint, an update or a newer check meanwhile), or no
    /// read was made for it. Read its remote again, off the lock.
    StaleStamp,
}

impl ApplyPrefetchedOutcome {
    #[cfg(test)]
    pub(crate) fn expect_applied(self) -> ManagedSkillDto {
        match self {
            Self::Applied(dto) => dto,
            Self::StaleStamp => panic!("the check was not applied: its read was stale"),
        }
    }
}

/// Write one skill's update status from an already-resolved remote revision.
///
/// This never touches the network — [`prefetch_skill_remote`] does that off the
/// central-repo lock, and callers hold the lock only for this write. What the
/// check found is written in one transaction, and only while the skill's row
/// is still as it was read: never over a newer check that wrote first.
pub fn check_skill_update_internal_with_remote(
    store: &SkillStore,
    skill_id: &str,
    force: bool,
    prefetched: Option<PrefetchedRemote>,
) -> Result<ApplyPrefetchedOutcome, AppError> {
    let skill = store
        .get_skill_by_id(skill_id)
        .map_err(AppError::db)?
        .ok_or_else(|| AppError::not_found("Skill not found"))?;
    let applied = || managed_skill_by_id(store, skill_id).map(ApplyPrefetchedOutcome::Applied);

    // A check not yet made waits out the skill's last one; a read already
    // made is never thrown away for it: what it read is written, or read
    // again, as the skill's row says (sm-2eo.7 R7).
    let skip_force = force || prefetched.is_some();
    if should_skip_update_check(store, &skill, skip_force)? {
        return applied();
    }

    let (record, failure) = match skill.source_type.as_str() {
        "git" | "skillssh" => {
            let git_source = git_source_from_skill(&skill)?;
            // Apply the revision resolved off the lock — but only if the skill
            // still points at the remote it was resolved for, as it was. A
            // reinstall keeps the row and repoints its source, so a stale
            // prefetch would record a status computed against the wrong remote.
            //
            // Nothing usable is never resolved here: every caller of this
            // function holds the central-repo lock, and a network call under
            // that lock is the 20s "busy" failure the off-lock split exists to
            // remove (#315). The caller reads again off the lock.
            let Some(prefetched) =
                prefetched.filter(|prefetched| prefetched.applies_to(&skill, &git_source))
            else {
                log::debug!("check update: no usable prefetched remote for {}", skill.id);
                return Ok(ApplyPrefetchedOutcome::StaleStamp);
            };
            git_check_record(&skill, git_source, prefetched.read)
        }
        "local" | "import" => (local_check_record(&skill), None),
        // A website snapshot has no revision to compare against; it stays
        // `local_only` rather than turning `unknown` on every check.
        "well-known" => return applied(),
        _ => (check_record(None, "unknown", None), None),
    };

    let read_as = SkillReadStamp::of(&skill);
    match store
        .record_check_if_unchanged(&skill.id, &read_as, &record)
        .map_err(AppError::db)?
    {
        CheckWriteOutcome::Applied => {}
        CheckWriteOutcome::StampMismatch => return Ok(ApplyPrefetchedOutcome::StaleStamp),
        CheckWriteOutcome::SkillMissing => return Err(AppError::not_found("Skill not found")),
    }
    match failure {
        Some(err) => Err(err),
        None => applied(),
    }
}

/// A check's finding with nothing but its status: no source or revision of
/// the skill's own to record.
fn check_record(remote_revision: Option<String>, status: &str, error: Option<String>) -> CheckRecord {
    CheckRecord {
        source: None,
        source_revision: None,
        remote_revision,
        update_status: status.to_string(),
        last_check_error: error,
    }
}

/// What a git skill's check found from `read`, and the error the check ends
/// with, once that is recorded.
fn git_check_record(
    skill: &SkillRecord,
    git_source: GitSkillSource,
    read: RemoteRead,
) -> (CheckRecord, Option<AppError>) {
    let RemoteRead {
        result,
        unchanged,
        comparison_error,
        ..
    } = read;
    let installed = installed_subtree(skill, &git_source);
    let names_another_source = skill.source_ref_resolved.as_deref()
        != Some(git_source.clone_url.as_str())
        || skill.source_subpath.as_deref() != git_source.subpath.as_deref()
        || skill.source_branch.as_deref() != git_source.branch.as_deref();
    let source = names_another_source.then(|| CheckedSource {
        clone_url: git_source.clone_url,
        subpath: git_source.subpath,
        branch: git_source.branch,
    });

    let remote_revision = match result {
        Ok(remote_revision) => remote_revision,
        Err(message) => {
            let status = source_state::status_for_contact_failure(&message);
            let record = CheckRecord {
                source,
                ..check_record(skill.remote_revision.clone(), status, Some(message.clone()))
            };
            return (record, Some(AppError::git(message)));
        }
    };
    // The repo moved, and the comparison that answers for this skill's
    // directory failed (#582). That says nothing about the skill, so it is
    // not an update: record a failed check, as for a head that could not be
    // resolved, and let the next round ask again.
    let moved = skill.source_revision.as_deref() != Some(remote_revision.as_str());
    if let Some(message) = comparison_error.filter(|_| moved && installed.is_some()) {
        let record = CheckRecord {
            source,
            ..check_record(Some(remote_revision), "error", Some(message.clone()))
        };
        return (record, Some(AppError::git(message)));
    }
    let (update_status, source_revision) = match skill.source_revision.as_deref() {
        Some(current) if current == remote_revision => ("up_to_date", None),
        // The repo moved but this skill's directory did not (#561). Record
        // the new head as its source, as an update that changed nothing
        // would, so the next check compares from there without fetching again.
        Some(_) if installed.is_some_and(|installed| unchanged.contains(&installed)) => {
            ("up_to_date", Some(remote_revision.clone()))
        }
        Some(_) => ("update_available", None),
        None => ("unknown", None),
    };
    let record = CheckRecord {
        source,
        source_revision,
        ..check_record(Some(remote_revision), update_status, None)
    };
    (record, None)
}

/// What a local or imported skill's check finds in its source folder.
fn local_check_record(skill: &SkillRecord) -> CheckRecord {
    let (status, error): (&str, Option<String>) = match skill.source_ref.as_deref() {
        Some(path) => {
            let source_path = Path::new(path);
            if !source_path.exists() {
                (
                    "source_missing",
                    Some("Original source path no longer exists".to_string()),
                )
            } else {
                match installer::hash_local_source(source_path) {
                    Ok(live_hash) => local_source_status(skill, source_path, &live_hash),
                    Err(err) => ("error", Some(err.to_string())),
                }
            }
        }
        None => ("local_only", None),
    };
    check_record(None, status, error)
}

/// Classify a `local`/`import` skill against its freshly hashed source.
fn local_source_status(
    skill: &SkillRecord,
    source: &Path,
    live_hash: &str,
) -> (&'static str, Option<String>) {
    match skill.content_hash.as_deref() {
        None => ("local_only", None),
        Some(stored) if stored == live_hash => ("up_to_date", None),
        // The byte hashes disagree. Before offering an update, rule out the one
        // difference that is not one — see [`differs_only_by_line_endings`].
        Some(_) if differs_only_by_line_endings(source, Path::new(&skill.central_path)) => {
            ("up_to_date", None)
        }
        Some(_) => ("update_available", None),
    }
}

/// True when the original source and the library copy hold the same content in
/// two line-ending encodings, and nothing else.
///
/// A `local`/`import` skill is checked by hashing the user's own source path,
/// which is theirs to keep however they like — commonly a git working tree.
/// Git for Windows defaults to `core.autocrlf=true`, so on a Windows + macOS
/// pair the same checkout is CRLF on one machine and LF on the other while the
/// library copy (our own byte copy, or a copy synced from the other machine)
/// keeps the other encoding. Byte hashes then disagree forever and the skill
/// sits at "update available"; re-importing rewrites the library in the local
/// encoding, the other machine sees *its* copy drift, and the two devices push
/// the same skill back and forth. Nothing changed, so nothing should be offered.
///
/// Deliberately compares the two live trees rather than the stored hash: the
/// stored hash answers "what did we install?", and the question here is "do
/// these two directories differ right now?". Any failure to read either side
/// answers `false`, leaving the byte-hash verdict standing — this may only ever
/// suppress a false update, never assert sameness it could not establish.
fn differs_only_by_line_endings(source: &Path, central: &Path) -> bool {
    let (Ok(source_hash), Ok(central_hash)) = (
        installer::hash_local_source_eol_insensitive(source),
        crate::core::content_hash::hash_directory_eol_insensitive(central),
    ) else {
        return false;
    };
    source_hash == central_hash
}

fn should_skip_update_check(
    store: &SkillStore,
    skill: &SkillRecord,
    force: bool,
) -> Result<bool, AppError> {
    // Unlike upstream 2962ed0, even a forced check leaves a source state
    // alone: only an owner's act ends one (sm-2eo.4).
    if source_state::is_source_state(&skill.update_status) {
        return Ok(true);
    }
    if force {
        return Ok(false);
    }

    let ttl_minutes = store
        .get_setting("update_check_ttl_minutes")
        .map_err(AppError::db)?
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(60);
    let ttl_ms = ttl_minutes * 60 * 1000;
    let stable_status = !matches!(
        skill.update_status.as_str(),
        "unknown" | "checking" | "updating" | "error"
    );

    Ok(stable_status
        && skill
            .last_checked_at
            .map(|checked| chrono::Utc::now().timestamp_millis() - checked < ttl_ms)
            .unwrap_or(false))
}

pub fn git_source_from_skill(skill: &SkillRecord) -> Result<GitSkillSource, AppError> {
    let locator_skill_id = skill_ssh_id(skill);
    if let Some(id) = &locator_skill_id {
        validate_install_id(id)?;
    }
    if let Some(resolved) = &skill.source_ref_resolved {
        return Ok(GitSkillSource {
            clone_url: resolved.clone(),
            branch: skill.source_branch.clone(),
            subpath: skill.source_subpath.clone(),
            locator_skill_id,
        });
    }

    match skill.source_type.as_str() {
        "git" => {
            let source_ref = skill
                .source_ref
                .as_ref()
                .ok_or_else(|| AppError::invalid_input("Git skill is missing its source URL"))?;
            let parsed = git_fetcher::parse_git_source(source_ref);
            Ok(GitSkillSource {
                clone_url: parsed.clone_url,
                // Prefer the branch resolved at install time — it survives
                // slash-branch tree URLs that the sync parse can't disambiguate.
                branch: skill.source_branch.clone().or(parsed.branch),
                subpath: skill.source_subpath.clone().or(parsed.subpath),
                locator_skill_id: None,
            })
        }
        "skillssh" => {
            let source_ref = skill.source_ref.as_ref().ok_or_else(|| {
                AppError::invalid_input("skills.sh skill is missing its source reference")
            })?;
            let (repo_source, fallback_skill_id) = source_ref
                .rsplit_once('/')
                .ok_or_else(|| AppError::invalid_input("Invalid skills.sh source reference"))?;
            Ok(GitSkillSource {
                clone_url: format!("https://github.com/{}.git", skillssh_api::encoded_repo_path(repo_source)?),
                branch: skill.source_branch.clone(),
                subpath: skill.source_subpath.clone(),
                locator_skill_id: Some(fallback_skill_id.to_string()),
            })
        }
        _ => Err(AppError::invalid_input(
            "Skill does not support git-based updates",
        )),
    }
}

fn skill_ssh_id(skill: &SkillRecord) -> Option<String> {
    if skill.source_type != "skillssh" {
        return None;
    }

    skill.source_ref.as_deref().and_then(|source_ref| {
        source_ref
            .rsplit_once('/')
            .map(|(_, skill_id)| skill_id.to_string())
    })
}

/// Return the list of individual skill directories to install from a resolved repo dir.
/// If `skill_dir` is itself a valid skill, returns `[skill_dir]`.
/// Otherwise recursively walks for skill dirs (e.g. `category/<skill>` layouts).
/// Returns an empty Vec when nothing is found — callers must handle that.
pub fn collect_git_skill_dirs(skill_dir: &Path) -> Vec<PathBuf> {
    if is_valid_skill_dir(skill_dir) {
        return vec![skill_dir.to_path_buf()];
    }
    let mut dirs = scanner::collect_skill_dirs(skill_dir);
    dirs.sort();
    dirs
}

/// Stable identifier for a discovered skill within a preview/confirm cycle.
/// Uses forward slashes regardless of platform so the frontend sees consistent keys.
pub fn skill_rel_key(skill_dir: &Path, dir: &Path) -> String {
    let rel = dir.strip_prefix(skill_dir).unwrap_or(dir);
    if rel.as_os_str().is_empty() {
        dir.file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default()
    } else {
        rel.to_string_lossy().replace('\\', "/")
    }
}

/// Validate and canonicalize a temp directory path used by the git preview/install flow.
/// Returns the canonicalized path if it passes security checks.
pub fn validate_clone_temp_path(temp_dir: &str) -> Result<PathBuf, AppError> {
    let raw_path = PathBuf::from(temp_dir);
    if !raw_path.exists() {
        return Err(AppError::invalid_input(
            "Clone session expired, please try again",
        ));
    }
    // Canonicalize to resolve symlinks and `..` segments before checking prefix.
    let temp_path = raw_path
        .canonicalize()
        .map_err(|_| AppError::invalid_input("Invalid temp directory"))?;

    // Preview confirmation must operate on an isolated checkout, never the repo cache.
    let expected_prefix = std::env::temp_dir()
        .canonicalize()
        .unwrap_or_else(|_| std::env::temp_dir());
    if temp_path.starts_with(&expected_prefix) {
        let dir_name_str = temp_path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        if dir_name_str.starts_with(git_fetcher::CLONE_TEMP_PREFIX)
            || dir_name_str.starts_with(well_known::TEMP_DIR_PREFIX)
        {
            return Ok(temp_path);
        }
    }

    Err(AppError::invalid_input("Invalid temp directory"))
}

/// Resolve which directory of a fresh checkout holds the skill.
///
/// Both inputs are attacker-reachable. `subpath` comes from the path segment of
/// a `…/tree/<branch>/<path>` URL the user pasted, and `skill_id` from the part
/// after `@` in a skills.sh shorthand or from a stored locator. `Path::join`
/// returns an absolute argument verbatim and `..` segments climb out of the checkout, so both are checked for
/// containment: without that, `install` copies the resolved directory into the
/// library — which for a git-backed library can then be pushed to the user's
/// backup remote.
///
/// A subpath that stays inside the checkout but does not exist is a different
/// case: it is only recoverable when a skills.sh locator can find the skill by
/// id, which is how a skill that moved upstream is picked up again (#278).
/// Without a locator, falling through to repo-wide discovery would install or
/// update whatever that discovery happens to return — in a repository that
/// groups its skills, the entire `skills/` container.
pub fn resolve_skill_dir(
    repo_dir: &Path,
    subpath: Option<&str>,
    skill_id: Option<&str>,
) -> Result<PathBuf, AppError> {
    if let Some(subpath) = subpath {
        let candidate = repo_dir.join(subpath);
        if !path_guard::is_path_safe(repo_dir, &candidate) {
            return Err(AppError::invalid_input(format!(
                "Path '{subpath}' resolves outside the repository"
            )));
        }
        // With a locator to fall back on, the stored path is only taken when it
        // still holds a skill. An upstream reorganization can leave the path
        // occupied by a container or an unrelated directory, and copying that
        // over the installed skill is the same mistake as guessing — let the
        // locator look the skill up at its new home instead.
        let usable = if skill_id.is_some() {
            is_valid_skill_dir(&candidate)
        } else {
            candidate.is_dir()
        };
        if usable {
            return Ok(candidate);
        }
        if skill_id.is_none() {
            return Err(AppError::not_found(format!(
                "Path '{subpath}' does not exist in the repository"
            )));
        }
    }

    // `find_skill_dir` joins the locator id onto the checkout in several places
    // before falling back to a recursive search, so its answer is checked too.
    let resolved = git_fetcher::find_skill_dir(repo_dir, skill_id).map_err(AppError::git)?;
    if !path_guard::is_path_safe(repo_dir, &resolved) {
        return Err(AppError::invalid_input(
            "Resolved skill directory is outside the repository",
        ));
    }
    Ok(resolved)
}

pub fn resolve_skillssh_install_target(
    store: &SkillStore,
    source_ref: &str,
    skill_id: &str,
) -> Result<(String, PathBuf), AppError> {
    resolve_install_target(store, "skillssh", source_ref, skill_id)
}

/// A reinstall keeps the directory its record already owns; a new skill takes
/// the first name that is neither another record's (even with identical
/// content) nor an existing folder, which installing would replace.
fn resolve_install_target(
    store: &SkillStore,
    source_type: &str,
    source_ref: &str,
    skill_id: &str,
) -> Result<(String, PathBuf), AppError> {
    validate_install_id(skill_id)?;

    if let Some(existing) = store
        .get_skill_by_source_ref(source_type, source_ref)
        .map_err(AppError::db)?
    {
        // The installer replaces this directory wholesale.
        let central_path = library_dir(&existing.central_path)?;
        return Ok((existing.name, central_path));
    }

    let mut attempt = 1;
    loop {
        let candidate_name = if attempt == 1 {
            skill_id.to_string()
        } else {
            format!("{skill_id}-{attempt}")
        };
        let candidate_path = central_repo::skills_dir().join(&candidate_name);
        let candidate_path_str = candidate_path.to_string_lossy().to_string();
        let has_entry = match std::fs::symlink_metadata(&candidate_path) {
            Ok(_) => true, // A dangling link also owns its name.
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
            Err(err) => return Err(AppError::io(err)),
        };
        let occupied = has_entry
            || store
                .get_skill_by_central_path(&candidate_path_str)
                .map_err(AppError::db)?
                .is_some();

        if !occupied {
            return Ok((candidate_name, candidate_path));
        }

        attempt += 1;
    }
}

/// The library directory a record names, for an operation about to replace
/// or delete it. A record that points outside the library (possible before
/// skill ids were checked, #422) is refused, never followed. The CLI's
/// `skills remove --dry-run` refuses it the same way (sm-1pg.3 A7).
pub fn library_dir(central_path: &str) -> Result<PathBuf, AppError> {
    let path = PathBuf::from(central_path);
    if central_repo::is_strictly_inside(&path, &central_repo::skills_dir()) {
        Ok(path)
    } else {
        Err(AppError::invalid_input(format!(
            "This skill is recorded outside the library ({central_path}); Skills Manager will not modify that folder"
        )))
    }
}

/// Where a replacement is built before it is swapped in: next to the
/// library directory being replaced, which must lie inside the library.
pub fn staged_path_for(central_path: &str) -> Result<PathBuf, AppError> {
    let path = library_dir(central_path)?;
    Ok(crate::core::skill_placement::staged_sibling(&path))
}

pub fn swap_skill_directory(staged_path: &Path, current_path: &Path) -> Result<(), AppError> {
    let backup_path = current_path.with_file_name(format!(
        ".{}.backup-{}",
        current_path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_else(|| "skill".to_string()),
        uuid::Uuid::new_v4()
    ));

    if let Err(err) = keep_folder_mode(current_path, staged_path) {
        let _ = remove_path_if_exists(staged_path);
        return Err(err.into());
    }
    if current_path.exists() {
        std::fs::rename(current_path, &backup_path)?;
    }
    crate::core::fail_points::crash("swap.between_renames"); // sm-69q.23

    let placed = crate::core::fail_points::hit("swap.rename")
        .and_then(|()| std::fs::rename(staged_path, current_path));
    if let Err(err) = placed {
        if backup_path.exists() {
            let _ = std::fs::rename(&backup_path, current_path);
        }
        let _ = remove_path_if_exists(staged_path);
        return Err(err.into());
    }

    // The new folder is in place: the caller must go on to record it. Failing
    // here returned before the record was updated, and left the backup (with
    // its SKILL.md) in the library anyway (sm-69q.20).
    let removed = crate::core::fail_points::hit("swap.remove_backup")
        .map_err(AppError::from)
        .and_then(|()| remove_path_if_exists(&backup_path));
    if let Err(err) = removed {
        log::warn!(
            "updated {} but could not remove the old copy {}: {}",
            current_path.display(),
            backup_path.display(),
            err
        );
    }
    Ok(())
}

/// Give the folder at `staged` the permission bits of the skill folder at
/// `current` it is about to replace, so a swap never opens up a folder its
/// owner closed (Codex #11). A `current` that is no folder has none to keep.
#[cfg(unix)]
fn keep_folder_mode(current: &Path, staged: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(current) {
        Ok(meta) if meta.is_dir() => std::fs::set_permissions(staged, meta.permissions()),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

#[cfg(not(unix))]
fn keep_folder_mode(_current: &Path, _staged: &Path) -> std::io::Result<()> {
    Ok(())
}

/// Whether two skill folders hold exactly the same tree: the same paths,
/// each the same kind of entry, files with the same bytes and permissions
/// and links with the same target. Anything that cannot be read counts as a
/// difference.
fn trees_match(left: &Path, right: &Path) -> bool {
    let (Ok(left_entries), Ok(right_entries)) = (tree_entries(left), tree_entries(right)) else {
        return false;
    };
    left_entries == right_entries
        && left_entries.iter().all(|(path, entry)| {
            let (left_file, right_file) = (left.join(path), right.join(path));
            *entry != TreeEntry::File
                || (same_bytes(&left_file, &right_file) && same_permissions(&left_file, &right_file))
        })
}

#[derive(Debug, PartialEq, Eq)]
enum TreeEntry {
    Dir,
    File,
    Link(PathBuf),
}

/// Every entry under `root`, by its path relative to `root`.
fn tree_entries(root: &Path) -> std::io::Result<std::collections::BTreeMap<PathBuf, TreeEntry>> {
    let mut entries = std::collections::BTreeMap::new();
    for entry in walkdir::WalkDir::new(root).min_depth(1).follow_links(false) {
        let entry = entry.map_err(std::io::Error::from)?;
        let kind = entry.file_type();
        let tree_entry = if kind.is_symlink() {
            TreeEntry::Link(std::fs::read_link(entry.path())?)
        } else if kind.is_dir() {
            TreeEntry::Dir
        } else {
            TreeEntry::File
        };
        let relative = entry.path().strip_prefix(root).unwrap_or(entry.path());
        entries.insert(relative.to_path_buf(), tree_entry);
    }
    Ok(entries)
}

fn same_bytes(left: &Path, right: &Path) -> bool {
    match (std::fs::read(left), std::fs::read(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

fn same_permissions(left: &Path, right: &Path) -> bool {
    match (std::fs::metadata(left), std::fs::metadata(right)) {
        (Ok(left), Ok(right)) => permissions_match(&left.permissions(), &right.permissions()),
        _ => false,
    }
}

/// Whether two files carry the same permissions, as far as the installer
/// copies them with a file: its read, write and execute bits on Unix, so a
/// script made executable is a change, and its read-only flag elsewhere.
fn permissions_match(left: &std::fs::Permissions, right: &std::fs::Permissions) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        left.mode() & 0o777 == right.mode() & 0o777
    }
    #[cfg(not(unix))]
    {
        left.readonly() == right.readonly()
    }
}

pub fn resync_copy_targets(store: &SkillStore, skill_id: &str) -> Result<(), AppError> {
    resync_copy_targets_with_plan(store, skill_id, None)
}

fn resync_copy_targets_with_plan(
    store: &SkillStore,
    skill_id: &str,
    preflight_plan: Option<&CopyResyncPreflightPlan>,
) -> Result<(), AppError> {
    resync_stale_copies_with_plan(store, skill_id, preflight_plan).map(|_| ())
}

/// [`resync_copy_targets`] after an update of the library copy at `library`
/// (sm-21g). The content hash leaves `.gitignore` files out, so a copy that
/// is current by the hash still gets the library's when it holds ones an
/// update replaced and that copies are still behind on
/// ([`replaced_ignore_files`](crate::core::baseline::replaced_ignore_files)),
/// also when that update stopped part way and this is its retry. A copy with
/// any other `.gitignore` files was edited where it is deployed, and keeps
/// them. The record of replaced files is kept until every copy could be
/// read and checked or rewritten (Codex #21).
#[cfg(test)]
fn resync_copies_after_update(
    store: &SkillStore,
    skill_id: &str,
    library: &Path,
) -> Result<(), AppError> {
    resync_copies_after_update_with_plan(store, skill_id, library, None)
}

fn resync_copies_after_update_with_plan(
    store: &SkillStore,
    skill_id: &str,
    library: &Path,
    preflight_plan: Option<&CopyResyncPreflightPlan>,
) -> Result<(), AppError> {
    use crate::core::baseline::{
        forget_replaced_ignore_files, ignore_manifest_of, replaced_ignore_files,
    };
    let replaced = replaced_ignore_files(skill_id).map_err(AppError::io)?;
    if replaced.is_empty() {
        return resync_copy_targets_with_plan(store, skill_id, preflight_plan);
    }
    let current = ignore_manifest_of(library).map_err(AppError::io)?;
    let outcome = resync_copies_where_with_plan(store, skill_id, preflight_plan, |target| {
        Ok(copy_ignore_manifest(target)?
            .is_some_and(|rules| rules != current && replaced.contains(&rules)))
    })?;
    // Keep the replaced-ignore-files record if any offline/deferred copy target
    // was skipped so it is still checked once its WSL distro or root returns.
    if outcome.skipped_offline == 0 {
        forget_replaced_ignore_files(skill_id).map_err(AppError::io)?;
    }
    Ok(())
}

/// The `.gitignore` files of the deployed copy at `target`, `None` when they
/// are gone since it was found current.
fn copy_ignore_manifest(
    target: &Path,
) -> Result<Option<crate::core::baseline::IgnoreManifest>, AppError> {
    let read = crate::core::fail_points::hit("resync.read_copy_rules")
        .map_err(anyhow::Error::from)
        .and_then(|()| crate::core::baseline::ignore_manifest_of(target));
    match read {
        Ok(rules) => Ok(Some(rules)),
        Err(err) if is_not_found(&err) => Ok(None),
        Err(err) => Err(AppError::io(err)),
    }
}

/// Whether `err` comes from a file or folder that is not there.
fn is_not_found(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound)
    })
}

enum CopyTargetAccessVerdict {
    /// Every ancestor and leaf was validated online, non-WSL-blocked, and
    /// within `MAX_LINK_HOPS` (either resolved or proven safe missing tail).
    Eligible,
    /// Offline root, stopped/timed-out/unavailable WSL, or over-budget symlink
    /// chain (`HopLimitOrLoop`) — defer cleanly without touching disk.
    Defer(String),
    /// Broken link or indeterminate I/O error — refuse directly without
    /// falling back to raw OS filesystem traversal (`CODEX-SMA9X-2`).
    Refuse(String),
}

struct CopyResyncPreflightPlan {
    eligible_targets: Vec<SkillTargetRecord>,
    excluded_target_ids: HashSet<String>,
}

impl CopyResyncPreflightPlan {
    fn is_excluded(&self, target_id: &str) -> bool {
        self.excluded_target_ids.contains(target_id)
    }

    fn has_exclusions(&self) -> bool {
        !self.excluded_target_ids.is_empty()
    }
}

struct ResyncCopiesOutcome {
    rewritten: usize,
    skipped_offline: usize,
}

/// Strict non-waking eligibility check for copy-mode deployment targets
/// (`CODEX-SMA9X-2`). Permits OS inspection/writes ONLY when `resolve_path_non_waking`
/// confirms a validated online resolution or proven safe missing tail; defers
/// offline/stopped WSL and over-budget symlink chains (`HopLimitOrLoop`), and
/// refuses indeterminate `IoError` / broken links directly without raw OS fallback.
fn classify_copy_target_access(target_path: &Path) -> CopyTargetAccessVerdict {
    let raw = target_path.to_string_lossy();
    if let Some(reason) = crate::core::skill_identity::is_offline_or_stopped_wsl_path(&raw) {
        return CopyTargetAccessVerdict::Defer(reason);
    }
    match crate::core::skill_identity::resolve_path_non_waking(target_path, true, true) {
        crate::core::skill_identity::NonWakingPathStatus::Resolved { .. }
        | crate::core::skill_identity::NonWakingPathStatus::MissingTail { .. } => {
            CopyTargetAccessVerdict::Eligible
        }
        crate::core::skill_identity::NonWakingPathStatus::UnavailableOffline { reason } => {
            CopyTargetAccessVerdict::Defer(reason)
        }
        crate::core::skill_identity::NonWakingPathStatus::HopLimitOrLoop { .. } => {
            CopyTargetAccessVerdict::Defer(format!(
                "copy target '{}' exceeded symlink hop limit or looped; deferring without raw traversal",
                target_path.display()
            ))
        }
        crate::core::skill_identity::NonWakingPathStatus::Broken { .. } => {
            CopyTargetAccessVerdict::Refuse(format!(
                "Cannot inspect copy target '{}': path is a broken symlink",
                target_path.display()
            ))
        }
        crate::core::skill_identity::NonWakingPathStatus::IoError(msg) => {
            CopyTargetAccessVerdict::Refuse(format!(
                "Cannot inspect copy target '{}': {msg}",
                target_path.display()
            ))
        }
    }
}

/// Partition legacy `copy` targets into eligible vs deferred BEFORE
/// `pending_removals_for_with_plan` runs so offline/unverifiable copies are
/// never touched during removal inspection and cannot be written later in the
/// same operation without having been reviewed (`CODEX-SMA9X-1`).
fn build_copy_resync_preflight_plan(
    store: &SkillStore,
    skill_id: &str,
) -> Result<CopyResyncPreflightPlan, AppError> {
    let targets = store
        .get_targets_for_skill(skill_id)
        .map_err(AppError::db)?;
    let mut eligible_targets = Vec::new();
    let mut excluded_target_ids = HashSet::new();

    for target in targets {
        if target.mode != "copy" {
            continue;
        }
        match classify_copy_target_access(Path::new(&target.target_path)) {
            CopyTargetAccessVerdict::Eligible => eligible_targets.push(target),
            CopyTargetAccessVerdict::Defer(reason) => {
                log::warn!(
                    "Excluding offline/unverifiable copy target '{}' for skill '{}' from removal check and resync: {}",
                    target.target_path,
                    skill_id,
                    reason
                );
                excluded_target_ids.insert(target.id);
            }
            CopyTargetAccessVerdict::Refuse(reason) => return Err(AppError::io(reason)),
        }
    }

    Ok(CopyResyncPreflightPlan {
        eligible_targets,
        excluded_target_ids,
    })
}

/// [`resync_copy_targets`], returning how many deployed copies it rewrote.
fn resync_stale_copies_with_plan(
    store: &SkillStore,
    skill_id: &str,
    preflight_plan: Option<&CopyResyncPreflightPlan>,
) -> Result<usize, AppError> {
    Ok(resync_copies_where_with_plan(store, skill_id, preflight_plan, |_| Ok(false))?.rewritten)
}

/// Rewrite the deployed copies of `skill_id` that are not current, and those
/// `outdated_rules` names although they are current by the content hash.
fn resync_copies_where_with_plan(
    store: &SkillStore,
    skill_id: &str,
    preflight_plan: Option<&CopyResyncPreflightPlan>,
    outdated_rules: impl Fn(&Path) -> Result<bool, AppError>,
) -> Result<ResyncCopiesOutcome, AppError> {
    let skill = store
        .get_skill_by_id(skill_id)
        .map_err(AppError::db)?
        .ok_or_else(|| AppError::not_found("Skill not found"))?;
    let source = PathBuf::from(&skill.central_path);
    let targets = store
        .get_targets_for_skill(skill_id)
        .map_err(AppError::db)?;

    let mut rewritten = 0;
    let mut skipped_offline = 0;
    for target in targets {
        if target.mode != "copy" {
            continue;
        }
        if preflight_plan.is_some_and(|plan| plan.is_excluded(&target.id)) {
            skipped_offline += 1;
            continue;
        }
        let target_path = Path::new(&target.target_path);
        match classify_copy_target_access(target_path) {
            CopyTargetAccessVerdict::Eligible => {}
            CopyTargetAccessVerdict::Defer(reason) => {
                log::warn!(
                    "Skipping copy resync for skill '{}' at offline target '{}': {}",
                    skill.name,
                    target.target_path,
                    reason
                );
                skipped_offline += 1;
                continue;
            }
            CopyTargetAccessVerdict::Refuse(reason) => return Err(AppError::io(reason)),
        }

        // An update that changed no content leaves the copies alone.
        if scenario_service::recorded_target_is_current(
            Some(&target),
            &source,
            target_path,
            sync_engine::SyncMode::Copy,
            skill.content_hash.as_deref(),
        ) && !outdated_rules(target_path)?
        {
            continue;
        }

        // Recheck non-waking safety immediately before mutating disk so a target
        // that went offline or was swapped to an over-budget link chain cannot
        // be touched (`CODEX-SMA9X-1`, `CODEX-SMA9X-2`).
        match classify_copy_target_access(target_path) {
            CopyTargetAccessVerdict::Eligible => {}
            CopyTargetAccessVerdict::Defer(reason) => {
                log::warn!(
                    "Skipping copy write for skill '{}' at offline target '{}': {}",
                    skill.name,
                    target.target_path,
                    reason
                );
                skipped_offline += 1;
                continue;
            }
            CopyTargetAccessVerdict::Refuse(reason) => return Err(AppError::io(reason)),
        }

        // Recorded: this walks existing rows, so each path is one we wrote.
        // The row's mode is filtered to "copy" above, and sync_engine still
        // refuses if what is on disk no longer matches that record.
        sync_engine::sync_skill(
            &source,
            target_path,
            sync_engine::SyncMode::Copy,
            sync_engine::ReplacePolicy::Recorded {
                mode: target.mode.as_str(),
            },
        )
        .map_err(AppError::io)?;

        let updated_target = SkillTargetRecord {
            synced_at: Some(chrono::Utc::now().timestamp_millis()),
            status: "ok".to_string(),
            last_error: None,
            // Refresh the hash so the startup freshness check (#153)
            // sees this resync as up-to-date instead of stale.
            source_hash: skill.content_hash.clone(),
            ..target
        };
        store.insert_target(&updated_target).map_err(AppError::db)?;
        rewritten += 1;
    }

    if preflight_plan.is_some_and(CopyResyncPreflightPlan::has_exclusions) && skipped_offline == 0 {
        skipped_offline = 1;
    }

    Ok(ResyncCopiesOutcome {
        rewritten,
        skipped_offline,
    })
}

#[tauri::command]
pub async fn get_all_tags(store: State<'_, Arc<SkillStore>>) -> Result<Vec<String>, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || store.get_all_tags().map_err(AppError::db)).await?
}

#[tauri::command]
pub async fn set_skill_tags(
    skill_id: String,
    tags: Vec<String>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<(), AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || set_skill_tags_internal(&store, &skill_id, &tags))
        .await?
}

/// Shared implementation for GUI and CLI tag writes. Keeping the DB row and
/// its backup metadata under one repo lock prevents another process from
/// reindexing the half-written state between those two operations.
pub fn set_skill_tags_internal(
    store: &SkillStore,
    skill_id: &str,
    tags: &[String],
) -> Result<(), AppError> {
    let mut normalized = Vec::new();
    for tag in tags {
        let tag = tag.trim();
        if !tag.is_empty() && !normalized.iter().any(|existing| existing == tag) {
            normalized.push(tag.to_string());
        }
    }

    sync_metadata::with_repo_lock("set skill tags", || {
        store.set_tags_for_skill(skill_id, &normalized)?;
        sync_metadata::write_skill_edit_unlocked(store, skill_id, SkillEdit::Tags)
    })
    .map_err(AppError::db)
}

/// Globally rename a tag across all skills (used by the tag filter bar). If the
/// new name already exists, the tags are merged.
#[tauri::command]
pub async fn rename_tag(
    old_name: String,
    new_name: String,
    store: State<'_, Arc<SkillStore>>,
) -> Result<(), AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        rename_tag_internal(&store, &old_name, &new_name).map(|_| ())
    })
    .await?
}

pub fn rename_tag_internal(
    store: &SkillStore,
    old_name: &str,
    new_name: &str,
) -> Result<Vec<String>, AppError> {
    let old_name = old_name.trim();
    let new_name = new_name.trim();
    if old_name.is_empty() || new_name.is_empty() {
        return Err(AppError::invalid_input("Tag name cannot be empty"));
    }
    if new_name == old_name {
        return Ok(Vec::new());
    }
    let change = TagChange::Renamed { from: old_name, to: new_name };
    sync_metadata::with_repo_lock("rename tag", || {
        let affected = store.rename_tag(old_name, new_name)?;
        // sm-2eo.7 R16: with no skill affected too, as on a retry after a
        // record could not be written.
        sync_metadata::write_tag_change_unlocked(store, change, &affected)?;
        Ok(affected)
    })
    .map_err(AppError::db)
}

/// Globally delete a tag from all skills (used by the tag filter bar).
#[tauri::command]
pub async fn delete_tag(name: String, store: State<'_, Arc<SkillStore>>) -> Result<(), AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || delete_tag_internal(&store, &name).map(|_| ()))
        .await?
}

pub fn delete_tag_internal(store: &SkillStore, name: &str) -> Result<Vec<String>, AppError> {
    let name = name.trim();
    if name.is_empty() {
        return Err(AppError::invalid_input("Tag name cannot be empty"));
    }
    sync_metadata::with_repo_lock("delete tag", || {
        let affected = store.delete_tag(name)?;
        // sm-2eo.7 R16: with no skill affected too, as on a retry after a
        // record could not be written.
        sync_metadata::write_tag_change_unlocked(store, TagChange::Deleted(name), &affected)?;
        Ok(affected)
    })
    .map_err(AppError::db)
}

#[tauri::command]
pub async fn cancel_install(
    key: String,
    cancel_registry: State<'_, Arc<InstallCancelRegistry>>,
) -> Result<bool, AppError> {
    Ok(cancel_registry.cancel(&key))
}

#[derive(Debug, Serialize)]
pub struct BatchImportResult {
    pub imported: usize,
    pub skipped: usize,
    pub errors: Vec<String>,
}

#[tauri::command]
pub async fn batch_import_folder(
    folder_path: String,
    store: State<'_, Arc<SkillStore>>,
    app_handle: tauri::AppHandle,
) -> Result<BatchImportResult, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        use tauri::Emitter;

        let root = PathBuf::from(&folder_path);
        if !root.is_dir() {
            return Err(AppError::invalid_input("Selected path is not a directory"));
        }

        // Collect valid skill subdirectories (depth=1)
        let mut skill_dirs: Vec<PathBuf> = Vec::new();
        let entries = std::fs::read_dir(&root)?;
        for entry in entries.flatten() {
            let path = entry.path();
            if is_valid_skill_dir(&path) {
                skill_dirs.push(path);
            }
        }

        if skill_dirs.is_empty() {
            return Ok(BatchImportResult {
                imported: 0,
                skipped: 0,
                errors: vec![],
            });
        }

        let total = skill_dirs.len();
        let mut imported = 0usize;
        let mut skipped = 0usize;
        let mut errors = Vec::new();

        for (i, dir) in skill_dirs.iter().enumerate() {
            let name = skill_metadata::infer_skill_name(dir);

            app_handle
                .emit(
                    "batch-import-progress",
                    serde_json::json!({
                        "current": i + 1,
                        "total": total,
                        "name": &name,
                    }),
                )
                .ok();

            // Check if already imported by prospective central path
            let prospective_central = central_repo::skills_dir().join(&name);
            let central_str = prospective_central.to_string_lossy().to_string();
            if let Ok(Some(_)) = store.get_skill_by_central_path(&central_str) {
                skipped += 1;
                continue;
            }

            let install_result = (|| -> Result<String, AppError> {
                let _lock =
                    RepoLock::acquire_foreground("batch import skill").map_err(AppError::db)?;
                let result =
                    installer::install_from_local(dir, Some(&name)).map_err(AppError::io)?;
                let metadata = InstallSourceMetadata {
                    source_type: "local".to_string(),
                    source_ref: Some(dir.to_string_lossy().to_string()),
                    source_ref_resolved: None,
                    source_subpath: None,
                    source_branch: None,
                    source_revision: None,
                    remote_revision: None,
                    update_status: "local_only".to_string(),
                };
                store_installed_skill_unlocked(&store, &result, &metadata, None)
            })();

            match install_result {
                Ok(_) => imported += 1,
                Err(e) => errors.push(format!("{}: {}", name, e)),
            }
        }

        Ok(BatchImportResult {
            imported,
            skipped,
            errors,
        })
    })
    .await?
}

fn remove_path_if_exists(path: &Path) -> Result<(), AppError> {
    if path.is_dir() {
        std::fs::remove_dir_all(path)?;
    } else if path.exists() {
        std::fs::remove_file(path)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::{tempdir, TempDir};

    struct TestRepo {
        _lock: std::sync::MutexGuard<'static, ()>,
        _tmp: TempDir,
        store: SkillStore,
    }

    impl Drop for TestRepo {
        fn drop(&mut self) {
            central_repo::set_test_config_path_override(None);
            central_repo::set_test_home_dir_override(None);
            central_repo::set_test_base_dir_override(None);
        }
    }

    fn test_repo() -> TestRepo {
        let lock = central_repo::test_base_dir_lock();
        let tmp = tempdir().unwrap();
        let base = tmp.path().join("repo");
        central_repo::set_test_home_dir_override(Some(tmp.path().join("home")));
        central_repo::set_test_config_path_override(Some(tmp.path().join("config.json")));
        central_repo::set_test_base_dir_override(Some(base.clone()));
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

    fn sample_skill(id: &str, name: &str, central_path: &Path) -> SkillRecord {
        SkillRecord {
            id: id.to_string(),
            name: name.to_string(),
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

    #[test]
    fn batch_delete_removes_skills_targets_and_stale_metadata_once() {
        let repo = test_repo();
        let skill_one_dir = write_skill_dir("skill-one");
        let skill_two_dir = write_skill_dir("skill-two");
        repo.store
            .insert_skill(&sample_skill("skill-1", "skill-one", &skill_one_dir))
            .unwrap();
        repo.store
            .insert_skill(&sample_skill("skill-2", "skill-two", &skill_two_dir))
            .unwrap();

        let target_dir = repo._tmp.path().join("target-skill-one");
        fs::create_dir_all(&target_dir).unwrap();
        fs::write(target_dir.join("SKILL.md"), "# target").unwrap();
        // A real directory pairs with a copy record; a symlink record over a
        // real directory is the #435 data-loss shape and now preserves it
        // (see deleting_a_skill_preserves_user_content_...).
        repo.store
            .insert_target(&SkillTargetRecord {
                id: "target-1".to_string(),
                skill_id: "skill-1".to_string(),
                tool: "cursor".to_string(),
                target_path: target_dir.to_string_lossy().to_string(),
                mode: "copy".to_string(),
                status: "ok".to_string(),
                synced_at: Some(1),
                last_error: None,
                source_hash: None,
            })
            .unwrap();

        sync_metadata::write_all_from_db_unlocked(&repo.store).unwrap();
        assert!(sync_metadata::metadata_dir()
            .join("skills/skill-1.json")
            .exists());
        assert!(sync_metadata::metadata_dir()
            .join("skills/skill-2.json")
            .exists());

        let result = delete_managed_skills_by_ids(
            &repo.store,
            &["skill-1".to_string(), "missing-skill".to_string()],
        )
        .unwrap();

        assert_eq!(result.deleted, 1);
        assert_eq!(result.failed, vec!["missing-skill".to_string()]);
        assert!(repo.store.get_skill_by_id("skill-1").unwrap().is_none());
        assert!(repo.store.get_skill_by_id("skill-2").unwrap().is_some());
        assert!(!skill_one_dir.exists());
        assert!(skill_two_dir.exists());
        assert!(!target_dir.exists());
        assert!(!sync_metadata::metadata_dir()
            .join("skills/skill-1.json")
            .exists());
        assert!(sync_metadata::metadata_dir()
            .join("skills/skill-2.json")
            .exists());
    }

    /// The whole point of the preflight: it must see the user's file in the
    /// library *and* the one in an agent's deployed copy, and say which is
    /// which — a bare filename does not tell anyone where to go and rescue it.
    #[test]
    fn the_preflight_covers_the_library_and_every_deployed_copy() {
        let repo = test_repo();
        let central = write_skill_dir("ppt-master");
        fs::create_dir_all(central.join("templates")).unwrap();
        fs::write(central.join("templates/mine.pptx"), "user work").unwrap();
        repo.store
            .insert_skill(&sample_skill("skill-1", "ppt-master", &central))
            .unwrap();

        // A copy-mode deployment the user has also written into.
        let target_dir = repo._tmp.path().join("agent/ppt-master");
        fs::create_dir_all(&target_dir).unwrap();
        fs::write(target_dir.join("SKILL.md"), "x").unwrap();
        fs::write(target_dir.join("notes.md"), "notes in the agent copy").unwrap();
        repo.store
            .insert_target(&SkillTargetRecord {
                id: "t1".to_string(),
                skill_id: "skill-1".to_string(),
                tool: "claude_code".to_string(),
                target_path: target_dir.to_string_lossy().to_string(),
                mode: "copy".to_string(),
                status: "ok".to_string(),
                synced_at: Some(1),
                last_error: None,
                source_hash: None,
            })
            .unwrap();

        // The new version carries only SKILL.md.
        let staged = repo._tmp.path().join("staged");
        fs::create_dir_all(&staged).unwrap();
        fs::write(staged.join("SKILL.md"), "v2").unwrap();

        let skill = repo.store.get_skill_by_id("skill-1").unwrap().unwrap();
        let pending = pending_removals_for(&repo.store, &skill, Some(&staged)).unwrap();

        let found: Vec<(String, String)> = pending
            .iter()
            .map(|p| (p.location.clone(), p.path.replace('\\', "/")))
            .collect();
        assert!(
            found.contains(&(LIBRARY_LOCATION.to_string(), "templates/".to_string())),
            "the library's own directory must be reported: {found:?}"
        );
        assert!(
            found.contains(&("claude_code".to_string(), "notes.md".to_string())),
            "the agent copy is torn down and rebuilt too: {found:?}"
        );
    }

    /// With no content change nothing is swapped, so the library keeps what it
    /// has — but the deployments are still rebuilt from it, which is its own way
    /// to lose a file.
    #[test]
    fn a_metadata_only_update_still_checks_the_deployed_copies() {
        let repo = test_repo();
        let central = write_skill_dir("stable");
        repo.store
            .insert_skill(&sample_skill("skill-1", "stable", &central))
            .unwrap();

        let target_dir = repo._tmp.path().join("agent/stable");
        fs::create_dir_all(&target_dir).unwrap();
        fs::write(target_dir.join("SKILL.md"), "x").unwrap();
        fs::write(target_dir.join("mine.txt"), "only in the agent copy").unwrap();
        repo.store
            .insert_target(&SkillTargetRecord {
                id: "t1".to_string(),
                skill_id: "skill-1".to_string(),
                tool: "cursor".to_string(),
                target_path: target_dir.to_string_lossy().to_string(),
                mode: "copy".to_string(),
                status: "ok".to_string(),
                synced_at: Some(1),
                last_error: None,
                source_hash: None,
            })
            .unwrap();

        let skill = repo.store.get_skill_by_id("skill-1").unwrap().unwrap();
        // `None` staged: the library is unchanged, and is itself the baseline.
        let pending = pending_removals_for(&repo.store, &skill, None).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].location, "cursor");
        assert_eq!(pending[0].path, "mine.txt");
    }

    /// Symlink-mode deployments are not copied over, so they are not at risk and
    /// must not generate noise.
    #[test]
    fn symlink_deployments_are_not_reported() {
        let repo = test_repo();
        let central = write_skill_dir("linked");
        repo.store
            .insert_skill(&sample_skill("skill-1", "linked", &central))
            .unwrap();

        let target_dir = repo._tmp.path().join("agent/linked");
        fs::create_dir_all(&target_dir).unwrap();
        fs::write(target_dir.join("whatever.md"), "x").unwrap();
        repo.store
            .insert_target(&SkillTargetRecord {
                id: "t1".to_string(),
                skill_id: "skill-1".to_string(),
                tool: "grok".to_string(),
                target_path: target_dir.to_string_lossy().to_string(),
                mode: "symlink".to_string(),
                status: "ok".to_string(),
                synced_at: Some(1),
                last_error: None,
                source_hash: None,
            })
            .unwrap();

        let skill = repo.store.get_skill_by_id("skill-1").unwrap().unwrap();
        assert!(pending_removals_for(&repo.store, &skill, None)
            .unwrap()
            .is_empty());
    }

    /// An approval answers one exact question: this revision, this list.
    #[test]
    fn an_approval_does_not_carry_to_a_different_revision_or_list() {
        let a = vec![PendingRemoval {
            location: LIBRARY_LOCATION.to_string(),
            path: "templates/mine.pptx".to_string(),
        }];
        let mut b = a.clone();
        b.push(PendingRemoval {
            location: LIBRARY_LOCATION.to_string(),
            path: "templates/another.pptx".to_string(),
        });

        assert_eq!(
            removal_approval_token("rev1", &a),
            removal_approval_token("rev1", &a),
            "the same question must produce the same token"
        );
        assert_ne!(
            removal_approval_token("rev1", &a),
            removal_approval_token("rev2", &a),
            "upstream moved on"
        );
        assert_ne!(
            removal_approval_token("rev1", &a),
            removal_approval_token("rev1", &b),
            "the skill wrote another file while the dialog was open"
        );
    }

    /// sm-69q.4: one approval binds removals and overwrites together, and an
    /// overwrite is never mistaken for a removal of the same path.
    #[test]
    fn a_held_approval_binds_overwrites_too() {
        let removals = vec![PendingRemoval {
            location: LIBRARY_LOCATION.to_string(),
            path: "old.md".to_string(),
        }];
        let overwrite = |path: &str| crate::core::baseline::PendingOverwrite {
            location: LIBRARY_LOCATION.to_string(),
            path: path.to_string(),
            local: None,
        };
        assert_eq!(
            held_approval_token("rev1", &removals, &[]),
            removal_approval_token("rev1", &removals),
            "no overwrites: an existing removal approval still matches"
        );
        let one = held_approval_token("rev1", &removals, &[overwrite("SKILL.md")]);
        assert_ne!(one, removal_approval_token("rev1", &removals));
        assert_ne!(one, held_approval_token("rev2", &removals, &[overwrite("SKILL.md")]));
        assert_ne!(
            one,
            held_approval_token("rev1", &removals, &[overwrite("SKILL.md"), overwrite("b.md")])
        );
        assert_ne!(
            held_approval_token("rev1", &[], &[overwrite("old.md")]),
            removal_approval_token("rev1", &removals),
            "an overwrite of a path is a different question from its removal"
        );
    }

    /// Drives the real `reimport_local_skill_internal`, because the bug this
    /// guards against was in the wiring, not the hash: the approval was compared
    /// against a constant, so the recomputed list was never consulted. A test
    /// that only calls the token function twice passes either way.
    #[test]
    fn a_stale_reimport_approval_does_not_authorize_a_grown_list() {
        let repo = test_repo();
        let source = repo._tmp.path().join("source");
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("SKILL.md"), "---\nname: gen\n---\n").unwrap();

        let central = write_skill_dir("gen");
        fs::write(central.join("mine.txt"), "user work").unwrap();
        let mut record = sample_skill("skill-1", "gen", &central);
        record.source_ref = Some(source.to_string_lossy().to_string());
        repo.store.insert_skill(&record).unwrap();

        // First attempt: held, with a token for the list the user is shown.
        let first = reimport_local_skill_internal(&repo.store, "skill-1", None).unwrap();
        assert_eq!(first.pending_removals.len(), 1);
        let shown = first.removal_approval.clone().unwrap();
        assert!(central.join("mine.txt").is_file(), "nothing may be touched");

        // The skill writes another file while the dialog is open.
        fs::write(central.join("appeared-later.txt"), "also mine").unwrap();

        // The old approval must not cover it.
        let second =
            reimport_local_skill_internal(&repo.store, "skill-1", Some(&shown)).unwrap();
        assert_eq!(
            second.pending_removals.len(),
            2,
            "the grown list must be shown again, not silently applied"
        );
        assert!(central.join("appeared-later.txt").is_file());
        assert!(central.join("mine.txt").is_file());

        // Approving the list actually shown does go through.
        let approved = second.removal_approval.clone().unwrap();
        let third =
            reimport_local_skill_internal(&repo.store, "skill-1", Some(&approved)).unwrap();
        assert!(third.pending_removals.is_empty());
        assert!(!central.join("mine.txt").exists(), "the approved removal applies");
    }

    /// sm-21g: a re-import from a source without the rules the library
    /// copy's `.gitignore` gained stops before writing anything, naming the
    /// file and nothing of what its rules keep out of the backup.
    #[test]
    fn a_reimport_that_would_drop_added_ignore_rules_stops() {
        let repo = test_repo();
        let source = repo._tmp.path().join("source");
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("SKILL.md"), "---\nname: gen\n---\n").unwrap();
        fs::write(source.join(".gitignore"), "dist/\n").unwrap();

        let central = write_skill_dir("gen");
        fs::write(central.join(".gitignore"), "dist/\nprivate.md\n").unwrap();
        fs::write(central.join("private.md"), "TOP_SECRET_PRIVATE_SENTINEL").unwrap();
        let mut record = sample_skill("skill-1", "gen", &central);
        record.source_ref = Some(source.to_string_lossy().to_string());
        repo.store.insert_skill(&record).unwrap();

        let err = reimport_local_skill_internal(&repo.store, "skill-1", None).unwrap_err();
        assert!(
            err.message.starts_with("Re-import stopped"),
            "{}",
            err.message
        );
        assert!(err.message.contains(".gitignore"), "{}", err.message);
        assert!(!err.message.contains("TOP_SECRET"), "{}", err.message);
        assert_eq!(
            fs::read_to_string(central.join(".gitignore")).unwrap(),
            "dist/\nprivate.md\n"
        );
        assert!(central.join("private.md").is_file());
    }

    /// A local skill `gen` whose library copy keeps `private.md` out of the
    /// backup, recorded with the content hash a reindex gives it, which
    /// counts the ignored file; and its source folder holding `source_files`.
    fn reindexed_private_skill(repo: &TestRepo, source_files: &[(&str, &str)]) -> PathBuf {
        let source = repo._tmp.path().join("source");
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("SKILL.md"), "---\nname: gen\n---\n").unwrap();
        for (path, body) in source_files {
            fs::write(source.join(path), body).unwrap();
        }
        let central = write_skill_dir("gen");
        fs::write(central.join(".gitignore"), "private.md\n").unwrap();
        fs::write(central.join("private.md"), "TOP_SECRET_PRIVATE_SENTINEL").unwrap();
        let mut record = sample_skill("skill-1", "gen", &central);
        record.source_ref = Some(source.to_string_lossy().to_string());
        record.content_hash = Some(crate::core::content_hash::hash_directory(&central).unwrap());
        repo.store.insert_skill(&record).unwrap();
        central
    }

    /// AGY BLOCKER-1: a content hash that matches the folder says nothing
    /// about the files the rules ignore, so it skips no check.
    #[test]
    fn a_reimport_or_relink_over_a_reindexed_private_file_stops() {
        let repo = test_repo();
        let central = reindexed_private_skill(
            &repo,
            &[
                (".gitignore", "private.md\n"),
                ("private.md", "the source's own notes"),
            ],
        );
        let source = repo._tmp.path().join("source");

        let reimport = reimport_local_skill_internal(&repo.store, "skill-1", None).unwrap_err();
        let relink =
            relink_local_skill_internal(&repo.store, "skill-1", &source.to_string_lossy(), None)
                .unwrap_err();
        for (action, err) in [("Re-import", reimport), ("Relink", relink)] {
            assert!(
                err.message.starts_with(&format!("{action} stopped")),
                "{}",
                err.message
            );
            assert!(
                err.message
                    .contains("replace files that no backup holds: private.md"),
                "{}",
                err.message
            );
            assert!(!err.message.contains("TOP_SECRET"), "{}", err.message);
        }
        assert_eq!(
            fs::read_to_string(central.join("private.md")).unwrap(),
            "TOP_SECRET_PRIVATE_SENTINEL"
        );
    }

    /// Codex #12, AGY MINOR-6: without a recorded baseline every rule of the
    /// library copy is the owner's, and an exception that cancels one drops it,
    /// before the file it protects exists.
    #[test]
    fn a_reimport_whose_exception_cancels_an_added_rule_stops() {
        for incoming in ["private.md\n!private.md\n", "private.md\n!*.md\n"] {
            let repo = test_repo();
            let central = reindexed_private_skill(&repo, &[(".gitignore", incoming)]);
            fs::remove_file(central.join("private.md")).unwrap();

            let err = reimport_local_skill_internal(&repo.store, "skill-1", None).unwrap_err();
            assert!(
                err.message.starts_with("Re-import stopped") && err.message.contains(".gitignore"),
                "{incoming:?}: {}",
                err.message
            );
            assert_eq!(
                fs::read_to_string(central.join(".gitignore")).unwrap(),
                "private.md\n"
            );
        }
    }

    /// Codex #23: an update that changes only `.gitignore` files puts in
    /// place a folder whose content hash is there already. When the app stops
    /// after the update reserved its row, the next store logs it as applied
    /// only if the new rules are on disk.
    #[test]
    fn an_ignore_only_update_the_app_stopped_in_is_applied_only_once_its_rules_landed() {
        let repo = test_repo();
        let dir = write_skill_dir("rules");
        fs::write(dir.join(".gitignore"), "dist/\n").unwrap();
        let content_hash = crate::core::content_hash::hash_directory(&dir).unwrap();
        let skill = SkillRecord {
            content_hash: Some(content_hash.clone()),
            ..sample_skill("rules", "rules", &dir)
        };
        repo.store.upsert_skill(&skill).unwrap();
        let db = central_repo::base_dir().join("test.db");
        let new_rules = [crate::core::baseline::BaselineFile {
            path: ".gitignore".to_string(),
            sha256: crate::core::baseline::folded_sha256(b"dist/\nbuild/\n"),
        }];
        // The update decides and reserves its row in a store that then stops.
        let stopped_after_reserving = || {
            let app = SkillStore::new(&db).unwrap();
            let decided = UpdateSkillResult {
                skill: managed_skill_by_id(&app, "rules").unwrap(),
                content_changed: true,
                pending_removals: Vec::new(),
                removal_approval: None,
                pending_overwrites: Vec::new(),
                overwrite_reason: None,
                merge: None,
                attempted: AttemptedSource::default(),
            };
            let lands = crate::core::audit_log::AppliedUpdate {
                skill_dir: skill.central_path.clone(),
                content_hash: content_hash.clone(),
            };
            reserve_applied_audit_row(&app, &decided, lands, &new_rules).unwrap();
        };
        let update_rows_once_reopened = || {
            let reopened = SkillStore::new(&db).unwrap();
            let rows = reopened.list_audit(None).unwrap();
            rows.into_iter()
                .filter(|row| row.action == "update")
                .count()
        };

        stopped_after_reserving();
        assert_eq!(update_rows_once_reopened(), 0, "stopped before the swap");

        stopped_after_reserving();
        fs::write(dir.join(".gitignore"), "dist/\nbuild/\n").unwrap();
        assert_eq!(update_rows_once_reopened(), 1, "stopped after the swap");
    }

    /// Codex #21: a copy whose `.gitignore` files cannot be read was neither
    /// checked nor rewritten, so the record of the rules an update replaced
    /// stays for the retry that can read them.
    #[test]
    fn a_copy_whose_rules_cannot_be_read_keeps_the_replaced_rules_record() {
        use crate::core::baseline::{
            ignore_manifest_of, remember_replaced_ignore_files, replaced_ignore_files,
        };
        let repo = test_repo();
        let central = write_skill_dir("rules");
        fs::write(central.join(".gitignore"), "dist/\nbuild/\n").unwrap();
        let content_hash = crate::core::content_hash::hash_directory(&central).unwrap();
        repo.store
            .insert_skill(&SkillRecord {
                content_hash: Some(content_hash.clone()),
                ..sample_skill("skill-1", "rules", &central)
            })
            .unwrap();
        // Deployed before the update: current by the hash, behind on rules.
        let copy = repo._tmp.path().join("agent/rules");
        fs::create_dir_all(&copy).unwrap();
        fs::copy(central.join("SKILL.md"), copy.join("SKILL.md")).unwrap();
        fs::write(copy.join(".gitignore"), "dist/\n").unwrap();
        repo.store
            .insert_target(&SkillTargetRecord {
                id: "t1".to_string(),
                skill_id: "skill-1".to_string(),
                tool: "cursor".to_string(),
                target_path: copy.to_string_lossy().to_string(),
                mode: "copy".to_string(),
                status: "ok".to_string(),
                synced_at: Some(1),
                last_error: None,
                source_hash: Some(content_hash),
            })
            .unwrap();
        let replaced = ignore_manifest_of(&copy).unwrap();
        remember_replaced_ignore_files(
            "skill-1",
            &replaced,
            &ignore_manifest_of(&central).unwrap(),
        )
        .unwrap();

        {
            let _unreadable = crate::core::fail_points::arm("resync.read_copy_rules");
            resync_copies_after_update(&repo.store, "skill-1", &central).unwrap_err();
        }
        assert_eq!(replaced_ignore_files("skill-1").unwrap(), vec![replaced]);
        assert_eq!(
            fs::read_to_string(copy.join(".gitignore")).unwrap(),
            "dist/\n"
        );

        resync_copies_after_update(&repo.store, "skill-1", &central).unwrap();
        assert_eq!(
            fs::read_to_string(copy.join(".gitignore")).unwrap(),
            "dist/\nbuild/\n"
        );
        assert!(replaced_ignore_files("skill-1").unwrap().is_empty());
    }

    #[test]
    fn resync_copies_after_update_skips_offline_and_stopped_wsl_copy_targets_without_touching_disk() {
        use crate::core::baseline::{
            ignore_manifest_of, remember_replaced_ignore_files, replaced_ignore_files,
        };
        use crate::core::skill_identity::OfflineRootGuard;
        use crate::core::target_registry::{
            hermes_profiles, DeploymentRecord, DeploymentTargetRecord, TargetKind,
        };

        let repo = test_repo();
        let _wsl_guard = hermes_profiles::scoped_test_running_wsl_probe(Some(
            hermes_profiles::WslRunningProbeResult::Confirmed(vec!["openclaw".to_string()]),
        ));
        let central = write_skill_dir("wsl-copy-skill");
        fs::write(central.join("SKILL.md"), "---\nname: wsl-copy-skill\n---\nupdated body\n")
            .unwrap();
        fs::write(central.join(".gitignore"), "dist/\nbuild/\n").unwrap();
        let new_hash = crate::core::content_hash::hash_directory(&central).unwrap();
        repo.store
            .insert_skill(&SkillRecord {
                content_hash: Some(new_hash.clone()),
                ..sample_skill("skill-wsl-copy", "wsl-copy-skill", &central)
            })
            .unwrap();

        // 1. Online local copy target (positive control: MUST be updated).
        let online_copy = repo._tmp.path().join("online-agent/wsl-copy-skill");
        fs::create_dir_all(&online_copy).unwrap();
        fs::write(
            online_copy.join("SKILL.md"),
            "---\nname: wsl-copy-skill\n---\nstale body\n",
        )
        .unwrap();
        fs::write(online_copy.join(".gitignore"), "dist/\n").unwrap();

        // 2. Simulated offline root copy target (MUST NOT be modified on disk).
        let offline_root = repo._tmp.path().join("offline-wsl-root");
        let offline_copy = offline_root.join("wsl-copy-skill");
        fs::create_dir_all(&offline_copy).unwrap();
        fs::write(
            offline_copy.join("SKILL.md"),
            "---\nname: wsl-copy-skill\n---\nuntouched offline body\n",
        )
        .unwrap();
        fs::write(offline_copy.join(".gitignore"), "dist/\n").unwrap();
        let replaced = ignore_manifest_of(&offline_copy).unwrap();
        remember_replaced_ignore_files(
            "skill-wsl-copy",
            &replaced,
            &ignore_manifest_of(&central).unwrap(),
        )
        .unwrap();

        // 3. Stopped WSL UNC copy target (synthetic non-existent distro name so
        //    no real WSL distro is ever referenced in tests).
        let stopped_wsl_copy =
            r"\\wsl.localhost\stopped-test-distro-sm-a9x\home\u\.freehand\skills\wsl-copy-skill";

        repo.store
            .insert_target(&SkillTargetRecord {
                id: "t-offline".to_string(),
                skill_id: "skill-wsl-copy".to_string(),
                tool: "offline_sim".to_string(),
                target_path: offline_copy.to_string_lossy().to_string(),
                mode: "copy".to_string(),
                status: "ok".to_string(),
                synced_at: Some(1),
                last_error: None,
                source_hash: Some("old-hash".to_string()),
            })
            .unwrap();
        repo.store
            .insert_target(&SkillTargetRecord {
                id: "t-wsl-stopped".to_string(),
                skill_id: "skill-wsl-copy".to_string(),
                tool: "freehand".to_string(),
                target_path: stopped_wsl_copy.to_string(),
                mode: "copy".to_string(),
                status: "ok".to_string(),
                synced_at: Some(1),
                last_error: None,
                source_hash: Some("old-hash".to_string()),
            })
            .unwrap();
        repo.store
            .insert_target(&SkillTargetRecord {
                id: "t-online".to_string(),
                skill_id: "skill-wsl-copy".to_string(),
                tool: "cursor".to_string(),
                target_path: online_copy.to_string_lossy().to_string(),
                mode: "copy".to_string(),
                status: "ok".to_string(),
                synced_at: Some(1),
                last_error: None,
                source_hash: Some("old-hash".to_string()),
            })
            .unwrap();

        let _offline_guard = OfflineRootGuard::new(vec![offline_root]);
        resync_copies_after_update(&repo.store, "skill-wsl-copy", &central)
            .expect("resync should succeed while skipping offline/stopped WSL copy targets");

        // Positive control: online local copy was updated.
        assert!(
            fs::read_to_string(online_copy.join("SKILL.md"))
                .unwrap()
                .contains("updated body"),
            "online local copy target must still be resynced"
        );
        // Forbidden side effect check: offline copy was NOT touched on disk.
        assert!(
            fs::read_to_string(offline_copy.join("SKILL.md"))
                .unwrap()
                .contains("untouched offline body"),
            "offline copy target must not be touched on disk"
        );
        // DB state check: skipped targets retain their old source_hash (still marked stale).
        let stored = repo.store.get_targets_for_skill("skill-wsl-copy").unwrap();
        let wsl_row = stored.iter().find(|t| t.id == "t-wsl-stopped").unwrap();
        assert_eq!(wsl_row.source_hash.as_deref(), Some("old-hash"));
        let offline_row = stored.iter().find(|t| t.id == "t-offline").unwrap();
        assert_eq!(offline_row.source_hash.as_deref(), Some("old-hash"));
        let online_row = stored.iter().find(|t| t.id == "t-online").unwrap();
        assert_eq!(online_row.source_hash.as_deref(), Some(new_hash.as_str()));
        // Replaced ignore files record MUST be retained until offline copies are checked.
        assert_eq!(
            replaced_ignore_files("skill-wsl-copy").unwrap(),
            vec![replaced.clone()]
        );

        // Also verify fail-closed skip on an ISOLATED WSL-only skill with a
        // seeded non-null `deployments.deployed_tree_oid` when the WSL probe
        // itself times out (without any local offline sibling present).
        drop(_offline_guard);
        let iso_central = write_skill_dir("wsl-iso-skill");
        fs::write(iso_central.join("SKILL.md"), "---\nname: wsl-iso-skill\n---\nv2\n").unwrap();
        fs::write(iso_central.join(".gitignore"), "dist/\nbuild/\n").unwrap();
        let iso_hash = crate::core::content_hash::hash_directory(&iso_central).unwrap();
        repo.store
            .insert_skill(&SkillRecord {
                content_hash: Some(iso_hash),
                ..sample_skill("skill-wsl-iso", "wsl-iso-skill", &iso_central)
            })
            .unwrap();
        let iso_wsl_root = r"\\wsl.localhost\openclaw\home\u\.freehand\skills";
        let iso_wsl_slot = r"\\wsl.localhost\openclaw\home\u\.freehand\skills\wsl-iso-skill";
        repo.store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: "global:freehand".to_string(),
                kind: TargetKind::GlobalAgent,
                agent_key: "freehand".to_string(),
                instance_key: None,
                project_id: None,
                display_name: "Freehand".to_string(),
                skills_dir: iso_wsl_root.to_string(),
                disabled_dir: None,
                recursive_scan: false,
                sync_mode_override: Some("copy".to_string()),
                auto_link_identical: false,
                discovery_source: "custom_tool".to_string(),
                enabled: true,
                hidden: false,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();
        repo.store
            .upsert_deployment(&DeploymentRecord {
                id: "dep-wsl-iso".to_string(),
                skill_id: "skill-wsl-iso".to_string(),
                target_id: "global:freehand".to_string(),
                relative_path: "wsl-iso-skill".to_string(),
                target_path: iso_wsl_slot.to_string(),
                mode: "copy".to_string(),
                enabled: true,
                status: "ok".to_string(),
                synced_at: Some(1),
                last_error: None,
                source_hash: Some("iso-old-hash".to_string()),
                deployed_tree_oid: Some("deadbeef00000000000000000000000000000001".to_string()),
            })
            .unwrap();
        repo.store
            .insert_target(&SkillTargetRecord {
                id: "t-wsl-iso".to_string(),
                skill_id: "skill-wsl-iso".to_string(),
                tool: "freehand".to_string(),
                target_path: iso_wsl_slot.to_string(),
                mode: "copy".to_string(),
                status: "ok".to_string(),
                synced_at: Some(1),
                last_error: None,
                source_hash: Some("iso-old-hash".to_string()),
            })
            .unwrap();
        remember_replaced_ignore_files(
            "skill-wsl-iso",
            &replaced,
            &ignore_manifest_of(&iso_central).unwrap(),
        )
        .unwrap();

        let _timeout_guard = hermes_profiles::scoped_test_running_wsl_probe(Some(
            hermes_profiles::WslRunningProbeResult::TimedOut(
                hermes_profiles::WSL_RUNNING_PROBE_TIMEOUT,
            ),
        ));
        resync_copies_after_update(&repo.store, "skill-wsl-iso", &iso_central)
            .expect("isolated WSL copy target must skip cleanly on probe timeout");
        let iso_target = repo
            .store
            .get_targets_for_skill("skill-wsl-iso")
            .unwrap()
            .into_iter()
            .find(|t| t.id == "t-wsl-iso")
            .unwrap();
        assert_eq!(iso_target.source_hash.as_deref(), Some("iso-old-hash"));
        let iso_dep = repo.store.get_deployment("dep-wsl-iso").unwrap().unwrap();
        assert_eq!(
            iso_dep.deployed_tree_oid.as_deref(),
            Some("deadbeef00000000000000000000000000000001")
        );
        assert_eq!(
            replaced_ignore_files("skill-wsl-iso").unwrap(),
            vec![replaced]
        );
    }

    #[test]
    fn update_skill_skips_offline_copy_in_pending_removals_and_resync_including_unchanged_retry() {
        use crate::core::baseline::{
            ignore_manifest_of, remember_replaced_ignore_files, replaced_ignore_files, Origin,
        };
        use crate::core::skill_identity::{FsAccessLogGuard, OfflineRootGuard};
        use crate::core::target_registry::{
            self, DeploymentRecord, DeploymentTargetRecord, TargetKind,
        };

        let repo = test_repo();
        let (dir, url, first_rev) = monorepo(&repo);
        insert_monorepo_skill(&repo.store, "a", &url, Some("skills/a"), &first_rev);
        let central = central_repo::skills_dir().join("a");
        fs::write(central.join(".gitignore"), "dist/\n").unwrap();
        let v1_hash = crate::core::content_hash::hash_directory(&central).unwrap();
        repo.store
            .update_skill_after_install(
                "a",
                "a",
                None,
                Some(&first_rev),
                Some(&first_rev),
                Some(&v1_hash),
                "up_to_date",
            )
            .unwrap();
        crate::core::baseline::record("a", &first_rev, Origin::Install, &central).unwrap();

        // 1. Offline copy root with an EXTRA file (`user-note.txt`) that would
        //    trigger a spurious pending-removal approval if `pending_removals_for`
        //    inspected it, plus a seeded `deployed_tree_oid`.
        let offline_root = repo._tmp.path().join("offline-copy-root");
        let offline_copy = offline_root.join("a");
        fs::create_dir_all(&offline_copy).unwrap();
        fs::copy(central.join("SKILL.md"), offline_copy.join("SKILL.md")).unwrap();
        fs::write(offline_copy.join(".gitignore"), "dist/\n").unwrap();
        fs::write(offline_copy.join("user-note.txt"), "do not inspect or delete").unwrap();
        let old_ignore_manifest = ignore_manifest_of(&offline_copy).unwrap();

        // 2. Healthy stale local sibling copy (positive control: MUST update to v2).
        let healthy_copy = repo._tmp.path().join("healthy-agent/a");
        fs::create_dir_all(&healthy_copy).unwrap();
        fs::copy(central.join("SKILL.md"), healthy_copy.join("SKILL.md")).unwrap();
        fs::write(healthy_copy.join(".gitignore"), "dist/\n").unwrap();

        repo.store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: "global:offline_copy".to_string(),
                kind: TargetKind::GlobalAgent,
                agent_key: "offline_copy".to_string(),
                instance_key: None,
                project_id: None,
                display_name: "Offline Copy".to_string(),
                skills_dir: offline_root.to_string_lossy().to_string(),
                disabled_dir: None,
                recursive_scan: false,
                sync_mode_override: Some("copy".to_string()),
                auto_link_identical: false,
                discovery_source: "custom_tool".to_string(),
                enabled: true,
                hidden: false,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();
        repo.store
            .upsert_deployment(&DeploymentRecord {
                id: "dep-offline-update".to_string(),
                skill_id: "a".to_string(),
                target_id: "global:offline_copy".to_string(),
                relative_path: "a".to_string(),
                target_path: offline_copy.to_string_lossy().to_string(),
                mode: "copy".to_string(),
                enabled: true,
                status: "ok".to_string(),
                synced_at: Some(1),
                last_error: None,
                source_hash: Some(v1_hash.clone()),
                deployed_tree_oid: Some("cafebabe00000000000000000000000000000002".to_string()),
            })
            .unwrap();
        repo.store
            .insert_target(&SkillTargetRecord {
                id: "t-offline-update".to_string(),
                skill_id: "a".to_string(),
                tool: "offline_copy".to_string(),
                target_path: offline_copy.to_string_lossy().to_string(),
                mode: "copy".to_string(),
                status: "ok".to_string(),
                synced_at: Some(1),
                last_error: None,
                source_hash: Some(v1_hash.clone()),
            })
            .unwrap();
        repo.store
            .insert_target(&SkillTargetRecord {
                id: "t-healthy-update".to_string(),
                skill_id: "a".to_string(),
                tool: "cursor".to_string(),
                target_path: healthy_copy.to_string_lossy().to_string(),
                mode: "copy".to_string(),
                status: "ok".to_string(),
                synced_at: Some(1),
                last_error: None,
                source_hash: Some(v1_hash.clone()),
            })
            .unwrap();

        // Advance upstream monorepo to v2 (updating SKILL.md and .gitignore).
        fs::write(dir.join("skills/a/.gitignore"), "dist/\nbuild/\n").unwrap();
        let second_rev = commit_file(
            &dir,
            "skills/a/SKILL.md",
            "---\nname: a\ndescription: v2\n---\nv2 body\n",
        );
        git_in(&dir, &["add", "skills/a/.gitignore"]);
        git_in(&dir, &["commit", "-qm", "gitignore v2"]);
        let v2_rev = git_in(&dir, &["rev-parse", "HEAD"]);
        assert_ne!(second_rev, v2_rev);

        let new_ignore_manifest = ignore_manifest_of(&dir.join("skills/a")).unwrap();
        remember_replaced_ignore_files("a", &old_ignore_manifest, &new_ignore_manifest).unwrap();

        // Guard offline root + record every test FS access (`CODEX-SMA9X-1`).
        let _offline_guard = OfflineRootGuard::new(vec![offline_root.clone()]);
        let access_log = FsAccessLogGuard::start();

        // Run 1: content-changing `apply_git_skill_update` (v1 -> v2).
        let stored_v1 = stored_skill(&repo.store, "a");
        let source = git_source_from_skill(&stored_v1).unwrap();
        let res1 = apply_fetched(&repo.store, &stored_v1, &source, &dir, &v2_rev);
        assert!(
            res1.pending_removals.is_empty(),
            "offline copy must not produce spurious removal approval: {:?}",
            res1.pending_removals
        );
        assert!(res1.removal_approval.is_none());

        // Run 2: unchanged-content retry at the exact same v2 revision (`staged_path == None`).
        let stored_v2 = stored_skill(&repo.store, "a");
        let res2 = apply_fetched(&repo.store, &stored_v2, &source, &dir, &v2_rev);
        assert!(
            res2.pending_removals.is_empty(),
            "unchanged-content retry must not inspect offline copy: {:?}",
            res2.pending_removals
        );

        // Verify ZERO FS accesses touched the offline root across BOTH runs.
        let offline_str = offline_root.to_string_lossy();
        for probed in access_log.snapshot() {
            let ps = probed.to_string_lossy();
            assert!(
                !target_registry::same_platform_path(&ps, &offline_str)
                    && target_registry::strip_lexical_prefix(&ps, &offline_str).is_none(),
                "update/retry must record ZERO accesses inside offline root; saw {}",
                probed.display()
            );
        }

        // Also prove a copy excluded from preflight is NEVER written during resync
        // even if its offline root becomes reachable mid-operation (`CODEX-SMA9X-1`).
        let mid_op_plan = build_copy_resync_preflight_plan(&repo.store, "a").unwrap();
        assert!(mid_op_plan.is_excluded("t-offline-update"));

        // Release offline guard so the path is now reachable on disk.
        drop(_offline_guard);
        resync_copies_after_update_with_plan(&repo.store, "a", &central, Some(&mid_op_plan))
            .expect("resync with preflight exclusion must still skip newly reachable copy");
        assert_eq!(
            fs::read_to_string(offline_copy.join("user-note.txt")).unwrap(),
            "do not inspect or delete"
        );
        assert!(!fs::read_to_string(offline_copy.join("SKILL.md"))
            .unwrap()
            .contains("v2 body"));

        // Healthy sibling copy refreshed to v2!
        assert!(fs::read_to_string(healthy_copy.join("SKILL.md"))
            .unwrap()
            .contains("v2 body"));
        assert_eq!(
            fs::read_to_string(healthy_copy.join(".gitignore")).unwrap(),
            "dist/\nbuild/\n"
        );

        // Skipped offline row preserves old `source_hash`, `deployed_tree_oid`, and `replaced_ignore_files`.
        let targets_after = repo.store.get_targets_for_skill("a").unwrap();
        let off_row = targets_after
            .iter()
            .find(|t| t.id == "t-offline-update")
            .unwrap();
        assert_eq!(off_row.source_hash.as_deref(), Some(v1_hash.as_str()));
        let dep_after = repo
            .store
            .get_deployment("dep-offline-update")
            .unwrap()
            .unwrap();
        assert_eq!(
            dep_after.deployed_tree_oid.as_deref(),
            Some("cafebabe00000000000000000000000000000002")
        );
        assert_eq!(
            replaced_ignore_files("a").unwrap(),
            vec![old_ignore_manifest]
        );
    }

    #[test]
    fn copy_preflight_and_resync_defer_over_budget_17_hop_link_chain_without_touching_offline_root()
    {
        use crate::core::baseline::{
            ignore_manifest_of, remember_replaced_ignore_files, replaced_ignore_files,
        };
        use crate::core::skill_identity::{FsAccessLogGuard, OfflineRootGuard};
        use crate::core::target_registry;

        let repo = test_repo();
        let central = write_skill_dir("hop17-skill");
        fs::write(central.join("SKILL.md"), "---\nname: hop17-skill\n---\nv2\n").unwrap();
        fs::write(central.join(".gitignore"), "dist/\nbuild/\n").unwrap();
        let new_hash = crate::core::content_hash::hash_directory(&central).unwrap();
        repo.store
            .insert_skill(&SkillRecord {
                content_hash: Some(new_hash),
                ..sample_skill("skill-hop17", "hop17-skill", &central)
            })
            .unwrap();

        let offline_root = repo._tmp.path().join("offline-hop17-root");
        let offline_copy = offline_root.join("hop17-skill");
        fs::create_dir_all(&offline_copy).unwrap();
        fs::write(
            offline_copy.join("SKILL.md"),
            "---\nname: hop17-skill\n---\nuntouched v1\n",
        )
        .unwrap();
        fs::write(offline_copy.join("extra-user.txt"), "keep me").unwrap();
        fs::write(offline_copy.join(".gitignore"), "dist/\n").unwrap();
        let old_rules = ignore_manifest_of(&offline_copy).unwrap();
        remember_replaced_ignore_files(
            "skill-hop17",
            &old_rules,
            &ignore_manifest_of(&central).unwrap(),
        )
        .unwrap();

        // Build a 17-hop ancestor symlink/junction chain:
        // hop_0 -> offline_root, hop_1 -> hop_0, ..., hop_16 -> hop_15 (17 links total).
        let links_dir = repo._tmp.path().join("hop-chain");
        fs::create_dir_all(&links_dir).unwrap();
        let mut prev_target = offline_root.clone();
        for i in 0..17 {
            let link_path = links_dir.join(format!("hop_{i}"));
            #[cfg(windows)]
            {
                if std::os::windows::fs::symlink_dir(&prev_target, &link_path).is_err() {
                    junction::create(&prev_target, &link_path).unwrap();
                }
            }
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&prev_target, &link_path).unwrap();
            }
            prev_target = link_path;
        }
        let deep_copy_path = prev_target.join("hop17-skill");

        repo.store
            .insert_target(&SkillTargetRecord {
                id: "t-hop17".to_string(),
                skill_id: "skill-hop17".to_string(),
                tool: "deep_agent".to_string(),
                target_path: deep_copy_path.to_string_lossy().to_string(),
                mode: "copy".to_string(),
                status: "ok".to_string(),
                synced_at: Some(1),
                last_error: None,
                source_hash: Some("old-hop17-hash".to_string()),
            })
            .unwrap();

        let _offline_guard = OfflineRootGuard::new(vec![offline_root.clone()]);
        let access_log = FsAccessLogGuard::start();

        let skill = stored_skill(&repo.store, "skill-hop17");
        let copy_plan = build_copy_resync_preflight_plan(&repo.store, "skill-hop17")
            .expect("over-budget 17-hop chain must defer cleanly");
        assert!(copy_plan.is_excluded("t-hop17"));

        let pending = pending_removals_for_with_plan(&skill, None, &copy_plan)
            .expect("pending_removals must skip deferred 17-hop chain");
        assert!(pending.is_empty());

        resync_copies_after_update_with_plan(&repo.store, "skill-hop17", &central, Some(&copy_plan))
            .expect("resync must skip deferred 17-hop chain without raw OS fallback");

        // Zero raw accesses touched `offline_root`!
        let offline_str = offline_root.to_string_lossy();
        for probed in access_log.snapshot() {
            let ps = probed.to_string_lossy();
            assert!(
                !target_registry::same_platform_path(&ps, &offline_str)
                    && target_registry::strip_lexical_prefix(&ps, &offline_str).is_none(),
                "17-hop chain must never reach offline root; saw {}",
                probed.display()
            );
        }

        drop(_offline_guard);
        assert_eq!(
            fs::read_to_string(offline_copy.join("SKILL.md")).unwrap(),
            "---\nname: hop17-skill\n---\nuntouched v1\n"
        );
        assert_eq!(
            fs::read_to_string(offline_copy.join("extra-user.txt")).unwrap(),
            "keep me"
        );
        let row = repo
            .store
            .get_targets_for_skill("skill-hop17")
            .unwrap()
            .into_iter()
            .find(|t| t.id == "t-hop17")
            .unwrap();
        assert_eq!(row.source_hash.as_deref(), Some("old-hop17-hash"));
        assert_eq!(
            replaced_ignore_files("skill-hop17").unwrap(),
            vec![old_rules]
        );
    }

    /// Codex #11: updating an owner-only skill folder copies its private
    /// note once more, into a staging folder only this user can open, and
    /// the folder it swaps in is no more open than the one it replaces.
    #[cfg(unix)]
    #[test]
    fn an_update_keeps_an_owner_only_skill_folder_owner_only() {
        use std::fs::Permissions;
        use std::os::unix::fs::PermissionsExt;
        let mode_of = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let _repo = test_repo();
        let central = write_skill_dir("owner-only");
        fs::write(central.join(".gitignore"), "private.md\n").unwrap();
        fs::write(central.join("private.md"), "mine").unwrap();
        fs::set_permissions(central.join("private.md"), Permissions::from_mode(0o644)).unwrap();
        fs::set_permissions(&central, Permissions::from_mode(0o700)).unwrap();

        // The update's own steps: stage the new version, then swap it in.
        let stage = StagedSkill::new(&central.to_string_lossy()).unwrap();
        installer::install_skill_dir_to_destination(&central, "owner-only", &stage.contents())
            .unwrap();
        assert_eq!(mode_of(&stage.root), 0o700, "the staging folder");
        swap_skill_directory(&stage.contents(), &central).unwrap();

        assert_eq!(mode_of(&central), 0o700, "the skill folder");
        assert_eq!(
            fs::read_to_string(central.join("private.md")).unwrap(),
            "mine"
        );
    }

    fn write_skill_at(root: &Path, rel: &str) -> PathBuf {
        let dir = root.join(rel);
        fs::create_dir_all(&dir).unwrap();
        let basename = dir.file_name().unwrap().to_string_lossy().to_string();
        fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {basename}\n---\n"),
        )
        .unwrap();
        dir
    }

    #[test]
    fn collect_git_skill_dirs_finds_nested_categories() {
        // Mirrors mattpocock/skills layout: skills/<category>/<skill>/SKILL.md.
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        write_skill_at(root, "in-progress/foo");
        write_skill_at(root, "in-progress/bar");
        write_skill_at(root, "stable/baz");

        let dirs = collect_git_skill_dirs(root);
        let keys: Vec<String> = dirs.iter().map(|d| skill_rel_key(root, d)).collect();
        assert_eq!(dirs.len(), 3, "should find skills two levels deep");
        assert!(keys.contains(&"in-progress/foo".to_string()));
        assert!(keys.contains(&"in-progress/bar".to_string()));
        assert!(keys.contains(&"stable/baz".to_string()));
    }

    #[test]
    fn collect_git_skill_dirs_returns_self_when_root_is_skill() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        fs::write(root.join("SKILL.md"), "---\nname: x\n---").unwrap();
        let dirs = collect_git_skill_dirs(root);
        assert_eq!(dirs, vec![root.to_path_buf()]);
    }

    #[test]
    fn collect_git_skill_dirs_returns_empty_when_no_skills() {
        // Previously this case returned [skill_dir] as a bogus fallback,
        // which then surfaced a non-skill category dir as installable.
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("empty-category")).unwrap();
        let dirs = collect_git_skill_dirs(root);
        assert!(dirs.is_empty(), "no fallback to scan root when empty");
    }

    #[test]
    fn skill_rel_key_uses_forward_slashes() {
        let tmp = tempdir().unwrap();
        let root = tmp.path().join("repo");
        let nested = root.join("a").join("b");
        let key = skill_rel_key(&root, &nested);
        assert_eq!(key, "a/b");
    }

    #[test]
    fn skill_rel_key_disambiguates_same_basename_across_categories() {
        // Two skills with the same dir basename in different categories must
        // produce distinct rel keys — that's the point of using rel paths.
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        let a_foo = write_skill_at(root, "category-a/foo");
        let b_foo = write_skill_at(root, "category-b/foo");

        let dirs = collect_git_skill_dirs(root);
        assert_eq!(dirs.len(), 2);

        let k_a = skill_rel_key(root, &a_foo);
        let k_b = skill_rel_key(root, &b_foo);
        assert_ne!(k_a, k_b);
        assert_eq!(k_a, "category-a/foo");
        assert_eq!(k_b, "category-b/foo");
    }

    // ── RemoteKey dedup (batch check_all fan-out) ──

    fn source(clone_url: &str, branch: Option<&str>, subpath: Option<&str>) -> GitSkillSource {
        GitSkillSource {
            clone_url: clone_url.to_string(),
            branch: branch.map(str::to_string),
            subpath: subpath.map(str::to_string),
            locator_skill_id: None,
        }
    }

    /// The whole point of keying Phase A by `RemoteKey`: skills installed from
    /// different subdirectories of the same monorepo (same clone_url + branch)
    /// must collapse to one network query, while a different branch stays
    /// distinct. This is what turns 4 `mattpocock/skills` skills into 1
    /// `ls-remote` instead of 4.
    #[test]
    fn remote_key_dedups_by_url_and_branch_ignoring_subpath() {
        let mut per_remote: HashMap<RemoteKey, usize> = HashMap::new();
        let skills = [
            source("https://github.com/mattpocock/skills.git", None, Some("a")),
            source("https://github.com/mattpocock/skills.git", None, Some("b")),
            source("https://github.com/mattpocock/skills.git", None, None),
            source("https://github.com/vercel/ai.git", None, None),
            // Same repo, different branch → must NOT collapse with the None-branch group.
            source(
                "https://github.com/mattpocock/skills.git",
                Some("next"),
                None,
            ),
        ];
        for s in skills {
            *per_remote.entry(RemoteKey::from(s)).or_insert(0) += 1;
        }

        assert_eq!(per_remote.len(), 3, "distinct remotes to query");
        assert_eq!(
            per_remote[&RemoteKey {
                clone_url: "https://github.com/mattpocock/skills.git".to_string(),
                branch: None,
            }],
            3,
            "three subpaths of one repo/branch share a single query"
        );
        assert_eq!(
            per_remote[&RemoteKey {
                clone_url: "https://github.com/mattpocock/skills.git".to_string(),
                branch: Some("next".to_string()),
            }],
            1,
            "a different branch is a separate remote"
        );
    }

    fn remote(url: &str, branch: Option<&str>) -> RemoteKey {
        RemoteKey {
            clone_url: url.to_string(),
            branch: branch.map(|b| b.to_string()),
        }
    }

    /// Work-stealing must cover every remote exactly once and collect each
    /// resolver result under its own key — this exercises the real concurrent
    /// loop, not just `RemoteKey`'s hashing.
    #[test]
    fn resolve_concurrent_resolves_every_remote_exactly_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let remotes: Vec<RemoteKey> = (0..20)
            .map(|i| remote(&format!("https://example.test/r{i}"), None))
            .collect();
        let calls = AtomicUsize::new(0);

        let out = resolve_concurrent(remotes.clone(), |key| {
            calls.fetch_add(1, Ordering::Relaxed);
            Ok::<_, String>(format!("rev:{}", key.clone_url))
        });

        assert_eq!(
            calls.load(Ordering::Relaxed),
            remotes.len(),
            "each remote resolved exactly once"
        );
        assert_eq!(out.len(), remotes.len());
        for key in &remotes {
            assert!(matches!(out.get(key), Some(Ok(v)) if *v == format!("rev:{}", key.clone_url)));
        }
    }

    /// A single remote failing must be stored as `Err` for that key alone and
    /// never abort the batch (the "检查全部 both crawled and popped failures" fix
    /// depends on this isolation).
    #[test]
    fn resolve_concurrent_isolates_per_remote_failures() {
        let ok = remote("https://example.test/ok", None);
        let bad = remote("https://example.test/bad", Some("main"));

        let out = resolve_concurrent(vec![ok.clone(), bad.clone()], |key| {
            if key.clone_url.ends_with("/bad") {
                Err("boom".to_string())
            } else {
                Ok("rev".to_string())
            }
        });

        assert!(matches!(out.get(&ok), Some(Ok(v)) if v == "rev"));
        assert!(matches!(out.get(&bad), Some(Err(e)) if e == "boom"));
    }

    /// The resolutions must genuinely overlap: with several remotes and a
    /// resolver that lingers, more than one worker is inside `resolve` at once.
    /// Because `resolve_concurrent` holds no `RepoLock`, this is also the proof
    /// that the network step runs off the central-repo lock.
    #[test]
    fn resolve_concurrent_runs_remotes_in_parallel() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let remotes: Vec<RemoteKey> = (0..8).map(|i| remote(&format!("r{i}"), None)).collect();
        let in_flight = AtomicUsize::new(0);
        let peak = AtomicUsize::new(0);

        let out = resolve_concurrent(remotes, |_key| {
            let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            peak.fetch_max(now, Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis(20));
            in_flight.fetch_sub(1, Ordering::SeqCst);
            Ok::<_, String>("rev".to_string())
        });

        assert_eq!(out.len(), 8);
        assert!(
            peak.load(Ordering::SeqCst) >= 2,
            "expected concurrent resolution, peak in-flight was {}",
            peak.load(Ordering::SeqCst)
        );
    }

    // ── Applying a prefetched remote under the lock ──

    /// A git-backed skill pinned at `old-rev` on `remote_url`.
    fn insert_git_skill(store: &SkillStore, id: &str, remote_url: &str) {
        let dir = write_skill_dir(id);
        let mut skill = sample_skill(id, id, &dir);
        skill.source_type = "git".to_string();
        skill.source_ref = Some(remote_url.to_string());
        skill.source_ref_resolved = Some(remote_url.to_string());
        skill.source_revision = Some("old-rev".to_string());
        skill.update_status = "unknown".to_string();
        store.insert_skill(&skill).unwrap();
    }

    /// A read of `url` that found `result`, made for `skill_id` as the store
    /// holds it now.
    fn read_with(
        store: &SkillStore,
        skill_id: &str,
        url: &str,
        result: Result<String, String>,
    ) -> Option<PrefetchedRemote> {
        let skill = store.get_skill_by_id(skill_id).unwrap().unwrap();
        let read = RemoteRead {
            key: remote(url, None),
            result,
            unchanged: Default::default(),
            comparison_error: None,
        };
        Some(PrefetchedRemote::new(read, &skill))
    }

    /// A read of `url` at `revision`, made for `skill_id` as the store holds it.
    fn prefetch(
        store: &SkillStore,
        skill_id: &str,
        url: &str,
        revision: &str,
    ) -> Option<PrefetchedRemote> {
        read_with(store, skill_id, url, Ok(revision.to_string()))
    }

    /// The happy path: a prefetch resolved for the skill's own remote is applied.
    #[test]
    fn matching_prefetched_remote_is_applied() {
        let repo = test_repo();
        insert_git_skill(&repo.store, "skill-1", "https://example.test/a.git");

        let dto = check_skill_update_internal_with_remote(
            &repo.store,
            "skill-1",
            false,
            prefetch(
                &repo.store,
                "skill-1",
                "https://example.test/a.git",
                "new-rev",
            ),
        )
        .unwrap()
        .expect_applied();

        assert_eq!(dto.update_status, "update_available");
        let stored = repo.store.get_skill_by_id("skill-1").unwrap().unwrap();
        assert_eq!(stored.remote_revision.as_deref(), Some("new-rev"));
    }

    /// A reinstall between the off-lock resolve and this write keeps the skill's
    /// row but repoints its source. The revision resolved for the *old* remote
    /// must not be recorded against the new one — it would show a fabricated
    /// "up to date"/"update available" for a source it was never read from.
    #[test]
    fn prefetched_remote_for_a_different_source_is_discarded() {
        let repo = test_repo();
        insert_git_skill(&repo.store, "skill-1", "https://example.test/new.git");

        let applied = check_skill_update_internal_with_remote(
            &repo.store,
            "skill-1",
            false,
            prefetch(
                &repo.store,
                "skill-1",
                "https://example.test/old.git",
                "rev-of-old-remote",
            ),
        )
        .unwrap();

        assert!(
            matches!(applied, ApplyPrefetchedOutcome::StaleStamp),
            "the remote is to be read again"
        );
        let stored = repo.store.get_skill_by_id("skill-1").unwrap().unwrap();
        assert_eq!(
            stored.remote_revision, None,
            "no revision from a stale remote"
        );
        assert_eq!(stored.last_checked_at, None, "the check did not complete");
    }

    /// Insert a `local` skill whose library copy is `central_body` and whose
    /// original source path holds `source_body`, with the stored hash recorded
    /// from the library copy exactly as an install would leave it.
    fn insert_local_skill(repo: &TestRepo, id: &str, central_body: &str, source_body: &str) {
        let central = central_repo::skills_dir().join(id);
        fs::create_dir_all(&central).unwrap();
        fs::write(central.join("SKILL.md"), central_body).unwrap();

        let source = repo._tmp.path().join(format!("{id}-source"));
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("SKILL.md"), source_body).unwrap();

        let mut skill = sample_skill(id, id, &central);
        skill.source_type = "local".to_string();
        skill.source_ref = Some(source.to_string_lossy().to_string());
        skill.content_hash = Some(crate::core::content_hash::hash_directory(&central).unwrap());
        skill.update_status = "unknown".to_string();
        repo.store.insert_skill(&skill).unwrap();
    }

    /// Drives the real check, because the wiring is where this can go wrong:
    /// the tiebreaker can be correct and still never be consulted. A Windows
    /// checkout of the same skill is CRLF while the library copy synced from a
    /// Mac is LF — byte hashes disagree, but there is no update to offer, and
    /// offering one starts a re-import ping-pong between the two machines.
    #[test]
    fn a_local_source_that_differs_only_in_line_endings_is_up_to_date() {
        let repo = test_repo();
        insert_local_skill(
            &repo,
            "skill-1",
            "---\nname: skill-1\n---\nbody\n",
            "---\r\nname: skill-1\r\n---\r\nbody\r\n",
        );

        let dto = check_skill_update_internal_with_remote(&repo.store, "skill-1", true, None)
            .unwrap()
            .expect_applied();

        assert_eq!(dto.update_status, "up_to_date");
    }

    /// #502: `npm install` in a local skill's source is not an update.
    #[test]
    fn a_local_source_with_only_installed_dependencies_is_up_to_date() {
        let repo = test_repo();
        let body = "---\nname: skill-1\n---\nbody\n";
        insert_local_skill(&repo, "skill-1", body, body);
        let deps = repo._tmp.path().join("skill-1-source/node_modules/pkg");
        fs::create_dir_all(&deps).unwrap();
        fs::write(deps.join("index.js"), "module.exports = 1;\n").unwrap();

        let dto = check_skill_update_internal_with_remote(&repo.store, "skill-1", true, None)
            .unwrap()
            .expect_applied();

        assert_eq!(dto.update_status, "up_to_date");
    }

    /// A vanished library copy still has an update to offer. This is a
    /// regression guard on the end-to-end path, not proof of the empty-tree
    /// guard itself — a non-empty source cannot collide with an empty library,
    /// so what pins that collision is
    /// `content_hash::tests::an_empty_or_missing_directory_has_no_tiebreaker_hash`.
    #[test]
    fn a_missing_library_copy_is_not_up_to_date() {
        let repo = test_repo();
        insert_local_skill(
            &repo,
            "skill-1",
            "---\nname: skill-1\n---\nbody\n",
            "---\r\nname: skill-1\r\n---\r\nbody\r\n",
        );
        fs::remove_dir_all(central_repo::skills_dir().join("skill-1")).unwrap();

        let dto = check_skill_update_internal_with_remote(&repo.store, "skill-1", true, None)
            .unwrap()
            .expect_applied();

        assert_eq!(dto.update_status, "update_available");
    }

    /// The other half of the same wiring: the tiebreaker must not swallow a
    /// real edit. Without this, "always up to date" would pass the test above.
    #[test]
    fn a_local_source_with_a_real_edit_still_reports_an_update() {
        let repo = test_repo();
        insert_local_skill(
            &repo,
            "skill-1",
            "---\nname: skill-1\n---\nbody\n",
            "---\r\nname: skill-1\r\n---\r\nbody, rewritten\r\n",
        );

        let dto = check_skill_update_internal_with_remote(&repo.store, "skill-1", true, None)
            .unwrap()
            .expect_applied();

        assert_eq!(dto.update_status, "update_available");
    }

    /// A remote that failed to resolve off the lock still has to land as an
    /// `error` status here, not be swallowed as "nothing to apply" — the batch
    /// check counts that error and the card shows the reason.
    #[test]
    fn failed_prefetch_for_the_current_source_records_the_error() {
        let repo = test_repo();
        insert_git_skill(&repo.store, "skill-1", "https://example.test/a.git");

        let err = check_skill_update_internal_with_remote(
            &repo.store,
            "skill-1",
            false,
            read_with(
                &repo.store,
                "skill-1",
                "https://example.test/a.git",
                Err("could not read from remote".to_string()),
            ),
        )
        .unwrap_err();

        assert!(err.message.contains("could not read from remote"));
        let stored = repo.store.get_skill_by_id("skill-1").unwrap().unwrap();
        assert_eq!(stored.update_status, "error");
        assert_eq!(
            stored.last_check_error.as_deref(),
            Some("could not read from remote")
        );
    }

    /// A head that resolved for `skill_id`, followed by a failed comparison
    /// of the directories installed from it (#582).
    fn prefetch_comparison_error(
        store: &SkillStore,
        skill_id: &str,
        url: &str,
        revision: &str,
        reason: &str,
    ) -> Option<PrefetchedRemote> {
        let mut prefetched = prefetch(store, skill_id, url, revision).unwrap();
        prefetched.read.comparison_error = Some(reason.to_string());
        Some(prefetched)
    }

    /// The repo moved, but whether a subpath skill's directory moved with it
    /// was never established: the comparison failed. That
    /// is a failed check, like a head that could not be resolved — not an
    /// update, which the badge, the notification and auto-update would act on.
    /// The installed revision stays, so the next round compares again.
    #[test]
    fn a_failed_subtree_comparison_records_a_failed_check() {
        let repo = test_repo();
        let url = "https://example.test/a.git";
        insert_monorepo_skill(&repo.store, "a", url, Some("skills/a"), "old-rev");
        let reason = "fatal: unable to access: SSL_connect: SSL_ERROR_SYSCALL";

        let err = check_skill_update_internal_with_remote(
            &repo.store,
            "a",
            false,
            prefetch_comparison_error(&repo.store, "a", url, "new-rev", reason),
        )
        .unwrap_err();

        assert_eq!(err.message, reason);
        let stored = repo.store.get_skill_by_id("a").unwrap().unwrap();
        assert_eq!(stored.update_status, "error");
        assert_eq!(stored.last_check_error.as_deref(), Some(reason));
        assert_eq!(stored.source_revision.as_deref(), Some("old-rev"));
        assert_eq!(stored.remote_revision.as_deref(), Some("new-rev"));
    }

    /// The comparison only ever answers for a subpath skill whose revision is
    /// behind the head. A skill installed from the repository root still sees
    /// the moved head as its update, and a subpath skill already at the head
    /// is up to date, whatever became of the comparison.
    #[test]
    fn a_failed_comparison_leaves_skills_it_does_not_answer_for() {
        let repo = test_repo();
        let url = "https://example.test/a.git";
        insert_monorepo_skill(&repo.store, "root", url, None, "old-rev");
        insert_monorepo_skill(&repo.store, "current", url, Some("skills/b"), "new-rev");
        let check = |id: &str| {
            check_skill_update_internal_with_remote(
                &repo.store,
                id,
                false,
                prefetch_comparison_error(&repo.store, id, url, "new-rev", "remote unreachable"),
            )
            .unwrap()
            .expect_applied()
        };

        assert_eq!(check("root").update_status, "update_available");
        assert_eq!(check("current").update_status, "up_to_date");
    }

    /// Callers hold the central-repo lock across this write, so a git skill with
    /// nothing prefetched must be skipped rather than resolved inline — that
    /// inline call is the lock-held network round-trip behind the 20s "busy"
    /// failures (#315).
    #[test]
    fn missing_prefetch_never_resolves_under_the_lock() {
        let repo = test_repo();
        insert_git_skill(&repo.store, "skill-1", "https://example.test/a.git");

        let applied =
            check_skill_update_internal_with_remote(&repo.store, "skill-1", false, None).unwrap();

        assert!(matches!(applied, ApplyPrefetchedOutcome::StaleStamp));
        let stored = repo.store.get_skill_by_id("skill-1").unwrap().unwrap();
        assert_eq!(stored.update_status, "unknown");
        assert_eq!(stored.last_checked_at, None, "no network, no write");
    }

    // ── Subpath skills of one monorepo (#561) ──

    fn git_in(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.email=t@t", "-c", "user.name=t"])
            .args(args)
            .output()
            .expect("git must be runnable");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// `file://` wants forward slashes and, on Windows, a slash before the drive.
    fn file_url(path: &Path) -> String {
        let raw = path.display().to_string().replace('\\', "/");
        if raw.starts_with('/') {
            format!("file://{raw}")
        } else {
            format!("file:///{raw}")
        }
    }

    /// A repository holding a root skill and two sibling skills, `skills/a` and
    /// `skills/b`, served over `file://`. Returns its path, URL and first commit.
    fn monorepo(repo: &TestRepo) -> (PathBuf, String, String) {
        let dir = repo._tmp.path().join("monorepo");
        write_skill(&dir, "root");
        write_skill(&dir.join("skills/a"), "a");
        write_skill(&dir.join("skills/b"), "b");
        git_in(&dir, &["init", "-q"]);
        git_in(&dir, &["add", "-A"]);
        git_in(&dir, &["commit", "-qm", "init"]);
        // The blobless fetch is served by this repo, so the switch belongs here.
        git_in(&dir, &["config", "uploadpack.allowFilter", "true"]);
        let first = git_in(&dir, &["rev-parse", "HEAD"]);
        let url = file_url(&dir);
        (dir, url, first)
    }

    fn commit_file(dir: &Path, rel: &str, body: &str) -> String {
        fs::write(dir.join(rel), body).unwrap();
        git_in(dir, &["add", rel]);
        git_in(dir, &["commit", "-qm", rel]);
        git_in(dir, &["rev-parse", "HEAD"])
    }

    fn insert_monorepo_skill(
        store: &SkillStore,
        id: &str,
        url: &str,
        subpath: Option<&str>,
        revision: &str,
    ) {
        insert_git_skill(store, id, url);
        store
            .update_skill_source_metadata(id, Some(url), subpath, None, Some(revision))
            .unwrap();
    }

    // ── Upstream removal (2962ed0, #655, #608; sm-2eo.4) ──

    /// `apply_git_skill_update` as an unattended update calls it.
    fn apply_fetched(
        store: &SkillStore,
        skill: &SkillRecord,
        source: &GitSkillSource,
        dir: &Path,
        revision: &str,
    ) -> UpdateSkillResult {
        try_apply_fetched(store, skill, source, dir, revision).unwrap()
    }

    /// An attempt that read `skill` as it is passed in, starting now.
    fn try_apply_fetched(
        store: &SkillStore,
        skill: &SkillRecord,
        source: &GitSkillSource,
        dir: &Path,
        revision: &str,
    ) -> Result<UpdateSkillResult, AppError> {
        try_apply_read(store, skill, &Binding::of(store, skill).unwrap(), source, dir, revision)
    }

    /// An attempt that read `skill` and `binding` earlier, finishing now.
    fn try_apply_read(
        store: &SkillStore,
        skill: &SkillRecord,
        binding: &Binding,
        source: &GitSkillSource,
        dir: &Path,
        revision: &str,
    ) -> Result<UpdateSkillResult, AppError> {
        use crate::core::skill_update_merge::MergeMode;
        apply_git_skill_update(store, skill, binding, source, dir, revision, None, MergeMode::Never, None)
    }

    fn stored_skill(store: &SkillStore, id: &str) -> SkillRecord {
        store.get_skill_by_id(id).unwrap().unwrap()
    }

    /// A held merge for `skill`, filed under its id and naming `owner`.
    fn hold_merge(skill: &SkillRecord, owner: &str) {
        use crate::core::skill_update_merge::pending::{self, PendingMerge};
        let dir = pending::dir_for(&skill.id).unwrap();
        fs::create_dir_all(&dir).unwrap();
        let record = PendingMerge {
            skill_id: owner.to_string(),
            skill_name: skill.name.clone(),
            target_revision: "2".repeat(40),
            baseline_revision: "1".repeat(40),
            created_at: 1,
            updated_at: 1,
            merged: Vec::new(),
            conflicts: Vec::new(),
        };
        fs::write(dir.join("merge.json"), serde_json::to_vec(&record).unwrap()).unwrap();
    }

    #[test]
    fn upstream_lookup_follows_locator_before_declaring_removal() {
        let repo = test_repo();
        let (dir, url, first) = monorepo(&repo);
        insert_monorepo_skill(&repo.store, "a", &url, Some("skills/a"), &first);
        // Without the baseline an install records, this fork holds the update
        // over possible local edits (sm-69q.4).
        let central = central_repo::skills_dir().join("a");
        crate::core::baseline::record("a", &first, crate::core::baseline::Origin::Install, &central).unwrap();
        git_in(&dir, &["mv", "skills/a", "skills/moved"]);
        git_in(&dir, &["commit", "-qm", "move a"]);
        let stored = repo.store.get_skill_by_id("a").unwrap().unwrap();
        let mut source = git_source_from_skill(&stored).unwrap();
        source.locator_skill_id = Some("a".to_string());
        let head = git_in(&dir, &["rev-parse", "HEAD"]);
        let result = apply_fetched(&repo.store, &stored, &source, &dir, &head);
        assert_eq!(result.skill.update_status, "up_to_date");
        // Recorded with the platform's separator, so `skills\moved` on Windows.
        let subpath = result.skill.source_subpath.map(|path| path.replace('\\', "/"));
        assert_eq!(subpath.as_deref(), Some("skills/moved"));

        git_in(&dir, &["rm", "-r", "skills/moved"]);
        git_in(&dir, &["commit", "-qm", "retire a"]);
        // As every update does, from the row the last one left.
        let stored = repo.store.get_skill_by_id("a").unwrap().unwrap();
        let mut source = git_source_from_skill(&stored).unwrap();
        source.locator_skill_id = Some("a".to_string());
        let head = git_in(&dir, &["rev-parse", "HEAD"]);
        let result = apply_fetched(&repo.store, &stored, &source, &dir, &head);
        assert_eq!(result.skill.update_status, "source_gone");

        // An explicit retry can recover the same locator at another location.
        write_skill(&dir.join("restored"), "a");
        git_in(&dir, &["add", "restored"]);
        git_in(&dir, &["commit", "-qm", "restore a"]);
        let stored = repo.store.get_skill_by_id("a").unwrap().unwrap();
        let head = git_in(&dir, &["rev-parse", "HEAD"]);
        let result = apply_fetched(&repo.store, &stored, &source, &dir, &head);
        assert_eq!(result.skill.update_status, "up_to_date");
    }

    #[test]
    fn upstream_symlink_modes_are_not_removals_even_when_materialized_as_files() {
        let repo = test_repo();
        let (dir, url, first) = monorepo(&repo);
        insert_monorepo_skill(&repo.store, "a", &url, Some("skills/a"), &first);
        let stored = repo.store.get_skill_by_id("a").unwrap().unwrap();
        let mut source = git_source_from_skill(&stored).unwrap();
        source.subpath = Some("skills\\a".to_string());
        assert!(!upstream_absence_is_certain(&dir, &source, &AppError::not_found("path separator")));
        source.subpath = Some("skills/a".to_string());
        // Real Git mode 120000, but a plain file on disk, as on Windows with
        // core.symlinks=false. Cover both the leaf and its ancestor.
        git_in(&dir, &["rm", "-r", "skills"]);
        fs::write(dir.join("target"), "missing-target").unwrap();
        let blob = git_in(&dir, &["hash-object", "-w", "target"]);
        for path in ["skills/a", "skills"] {
            git_in(&dir, &["read-tree", "--empty"]);
            git_in(&dir, &["update-index", "--add", "--cacheinfo", "120000", &blob, path]);
            git_in(&dir, &["commit", "-qm", path]);
            let err = AppError::not_found("not materialized as a directory");
            assert!(!upstream_absence_is_certain(&dir, &source, &err), "{path}");
            source.locator_skill_id = Some("a".to_string());
            assert!(!upstream_absence_is_certain(&dir, &source, &err), "locator {path}");
            source.locator_skill_id = None;
        }
        // A regular file replacing the directory really does remove the skill.
        git_in(&dir, &["read-tree", "--empty"]);
        git_in(&dir, &["update-index", "--add", "--cacheinfo", "100644", &blob, "skills"]);
        git_in(&dir, &["commit", "-qm", "ordinary file"]);
        assert!(upstream_absence_is_certain(&dir, &source, &AppError::not_found("gone")));
        assert!(!upstream_absence_is_certain(&dir, &source, &AppError::invalid_input("unsafe path")));
        assert!(!upstream_absence_is_certain(&dir, &source, &AppError::io("unreadable")));
    }

    /// Makes `dir` unlistable, so a walk through it is incomplete. Returns
    /// `false` where that cannot be done (root on Unix lists anything).
    fn seal(dir: &Path, sealed: bool) -> bool {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = if sealed { 0o000 } else { 0o755 };
            fs::set_permissions(dir, fs::Permissions::from_mode(mode)).unwrap();
        }
        #[cfg(windows)]
        {
            // Everyone, by SID, so the locale's group name does not matter.
            let rule = if sealed { ["/deny", "*S-1-1-0:(RD)"] } else { ["/remove:d", "*S-1-1-0"] };
            let status = std::process::Command::new("icacls").arg(dir).args(rule).output().unwrap().status;
            assert!(status.success(), "icacls {rule:?}");
        }
        fs::read_dir(dir).is_err() == sealed
    }

    /// sm-2eo.4 acceptance: an incomplete walk of the checkout is not proof
    /// of removal either, so the update stays an ordinary, retryable error.
    #[test]
    fn an_incomplete_walk_is_not_a_removal() {
        let repo = test_repo();
        let (dir, url, first) = monorepo(&repo);
        insert_monorepo_skill(&repo.store, "a", &url, Some("skills/a"), &first);
        git_in(&dir, &["rm", "-rq", "skills/a"]);
        git_in(&dir, &["commit", "-qm", "retire a"]);
        let mut source = git_source_from_skill(&repo.store.get_skill_by_id("a").unwrap().unwrap()).unwrap();
        source.locator_skill_id = Some("a".to_string());
        let gone = AppError::not_found("gone");
        assert!(upstream_absence_is_certain(&dir, &source, &gone), "complete walk");

        let sealed = dir.join("sealed");
        fs::create_dir_all(sealed.join("inner")).unwrap();
        let walk_fails = seal(&sealed, true);
        let certain = upstream_absence_is_certain(&dir, &source, &gone);
        assert!(seal(&sealed, false));
        if walk_fails {
            assert!(!certain);
        }
    }

    #[test]
    fn deleted_upstream_skill_becomes_terminal_without_touching_library() {
        let repo = test_repo();
        let (dir, url, first) = monorepo(&repo);
        insert_monorepo_skill(&repo.store, "a", &url, Some("skills/a"), &first);
        let central = central_repo::skills_dir().join("a");
        fs::write(central.join("mine.txt"), "keep me").unwrap();
        git_in(&dir, &["rm", "-r", "skills/a"]);
        git_in(&dir, &["commit", "-qm", "retire a"]);

        let stored = repo.store.get_skill_by_id("a").unwrap().unwrap();
        let source = git_source_from_skill(&stored).unwrap();
        let head = git_in(&dir, &["rev-parse", "HEAD"]);
        let result = apply_fetched(&repo.store, &stored, &source, &dir, &head);
        assert_eq!(result.skill.update_status, "source_gone");
        assert!(!result.content_changed);
        assert!(result.pending_removals.is_empty());
        assert_eq!(fs::read_to_string(central.join("mine.txt")).unwrap(), "keep me");
        assert_eq!(result.skill.source_ref.as_deref(), Some(url.as_str()));
        assert_eq!(result.skill.source_revision.as_deref(), Some(first.as_str()));
        assert!(prefetch_skill_remote(&repo.store, "a", false, None).is_none());
        let read = prefetch(&repo.store, "a", &url, "another-head");
        let dto = check_skill_update_internal_with_remote(&repo.store, "a", false, read)
            .unwrap()
            .expect_applied();
        assert_eq!(dto.update_status, "source_gone");
        let stored = repo.store.get_skill_by_id("a").unwrap().unwrap();
        // Upstream lets a forced check through; here only the owner's act ends
        // the state (sm-2eo.4), so even a forced check passes over it.
        assert!(should_skip_update_check(&repo.store, &stored, true).unwrap());
        sync_metadata::write_all_from_db(&repo.store).unwrap();
        sync_metadata::reindex_from_metadata(&repo.store).unwrap();
        assert_eq!(repo.store.get_skill_by_id("a").unwrap().unwrap().update_status, "source_gone");
    }

    /// The resolver's search stops six levels down. A skill moved deeper is
    /// still upstream, so its failed lookup is a retryable error, and a manual
    /// retry of a skill in a source state keeps that state (review #1, #3).
    #[test]
    fn a_skill_moved_beyond_the_search_depth_is_not_gone() {
        let repo = test_repo();
        let (dir, url, first) = monorepo(&repo);
        insert_monorepo_skill(&repo.store, "a", &url, Some("skills/a"), &first);
        let deep = "l1/l2/l3/l4/l5/l6/l7/a";
        fs::create_dir_all(dir.join("l1/l2/l3/l4/l5/l6/l7")).unwrap();
        git_in(&dir, &["mv", "skills/a", deep]);
        git_in(&dir, &["commit", "-qm", "move a deep"]);
        let head = git_in(&dir, &["rev-parse", "HEAD"]);
        let mut source = git_source_from_skill(&stored_skill(&repo.store, "a")).unwrap();
        source.locator_skill_id = Some("a".to_string());
        let err = resolve_skill_dir(&dir, source.subpath.as_deref(), Some("a")).unwrap_err();
        assert!(!upstream_absence_is_certain(&dir, &source, &err));

        for (prior, error) in [
            ("up_to_date", None),
            (source_state::SOURCE_GONE, None),
            (source_state::SOURCE_UNREACHABLE, Some("offline")),
        ] {
            repo.store.update_skill_check_state("a", Some(&first), prior, error).unwrap();
            let snapshot = stored_skill(&repo.store, "a");
            // As `update_git_skill_with` marks it before the fetch.
            repo.store.update_skill_update_status("a", "updating").unwrap();

            let err = try_apply_fetched(&repo.store, &snapshot, &source, &dir, &head).unwrap_err();

            let after = stored_skill(&repo.store, "a");
            if prior == "up_to_date" {
                assert_eq!(after.update_status, "error");
                assert_eq!(after.last_check_error.as_deref(), Some(err.message.as_str()));
            } else {
                assert_eq!(after.update_status, prior);
                assert_eq!(after.last_check_error.as_deref(), error);
                assert_eq!(after.remote_revision.as_deref(), Some(first.as_str()));
            }
        }
    }

    /// A marker the resolver cannot read, or one that is a link, could be the
    /// skill's own, so neither is proof that the skill is gone (review #1).
    #[test]
    fn markers_the_lookup_cannot_read_are_not_proof_of_absence() {
        let repo = test_repo();
        let (dir, url, first) = monorepo(&repo);
        insert_monorepo_skill(&repo.store, "a", &url, Some("skills/a"), &first);
        git_in(&dir, &["rm", "-rq", "skills/a"]);
        git_in(&dir, &["commit", "-qm", "retire a"]);
        let mut source = git_source_from_skill(&stored_skill(&repo.store, "a")).unwrap();
        source.locator_skill_id = Some("a".to_string());
        let gone = AppError::not_found("gone");
        assert!(upstream_absence_is_certain(&dir, &source, &gone), "every marker names another skill");

        // Not UTF-8: the resolver cannot read the name this marker holds.
        fs::create_dir_all(dir.join("vendor/x")).unwrap();
        fs::write(dir.join("vendor/x/SKILL.md"), [0xff, 0xfe, b'a']).unwrap();
        git_in(&dir, &["add", "vendor"]);
        git_in(&dir, &["commit", "-qm", "unreadable marker"]);
        assert!(resolve_skill_dir(&dir, source.subpath.as_deref(), Some("a")).is_err());
        assert!(!upstream_absence_is_certain(&dir, &source, &gone), "unreadable marker");

        // A link (mode 120000) where a marker would be.
        git_in(&dir, &["rm", "-rq", "vendor"]);
        let target = repo._tmp.path().join("link-target");
        fs::write(&target, "../elsewhere/SKILL.md").unwrap();
        let blob = git_in(&dir, &["hash-object", "-w", target.to_str().unwrap()]);
        git_in(&dir, &["update-index", "--add", "--cacheinfo", "120000", &blob, "vendor/y/SKILL.md"]);
        git_in(&dir, &["commit", "-qm", "linked marker"]);
        assert!(!upstream_absence_is_certain(&dir, &source, &gone), "linked marker");
    }

    /// A stored path that is not plain proves nothing: a missing directory
    /// ahead of `..` says nothing about where the path ends (review #1).
    #[test]
    fn a_stored_path_that_is_not_plain_is_not_proof_of_absence() {
        let repo = test_repo();
        let (dir, url, first) = monorepo(&repo);
        insert_monorepo_skill(&repo.store, "a", &url, Some("skills/a"), &first);
        let mut source = git_source_from_skill(&stored_skill(&repo.store, "a")).unwrap();
        let gone = AppError::not_found("gone");
        source.subpath = Some("missing/x".to_string());
        assert!(upstream_absence_is_certain(&dir, &source, &gone), "a plain path that is missing");

        for path in ["missing/../x", "missing\\..\\x", "missing/./x", "./missing", "/missing", "missing//x", ""] {
            source.subpath = Some(path.to_string());
            assert!(!upstream_absence_is_certain(&dir, &source, &gone), "{path:?}");
            source.locator_skill_id = Some("x".to_string());
            assert!(!upstream_absence_is_certain(&dir, &source, &gone), "locator {path:?}");
            source.locator_skill_id = None;
        }
    }

    /// A set-source that lands while an update reads the old source wins:
    /// the stale diagnosis is not recorded and the held merge stays (review #2).
    #[test]
    fn a_repoint_during_an_update_survives_its_stale_diagnosis() {
        use crate::core::skill_update_merge::pending;
        let repo = test_repo();
        let (dir, url, first) = monorepo(&repo);
        insert_monorepo_skill(&repo.store, "a", &url, Some("skills/a"), &first);
        git_in(&dir, &["rm", "-rq", "skills/a"]);
        git_in(&dir, &["commit", "-qm", "retire a"]);
        let head = git_in(&dir, &["rev-parse", "HEAD"]);
        let snapshot = stored_skill(&repo.store, "a");
        let source = git_source_from_skill(&snapshot).unwrap();
        hold_merge(&snapshot, "a");

        // What `set-source` writes while the update is fetching.
        let fork = "https://example.test/fork.git";
        repo.store
            .update_skill_after_reinstall(
                "a", "a", None, "git", Some(fork), Some(fork), Some("skills/a"), None,
                Some(&first), Some(&first), None, "up_to_date",
            )
            .unwrap();
        let repointed = stored_skill(&repo.store, "a");
        let kept = |skill: &SkillRecord| {
            (skill.source_ref.clone(), skill.update_status.clone(), skill.last_check_error.clone(), skill.last_checked_at)
        };

        let err = try_apply_fetched(&repo.store, &snapshot, &source, &dir, &head).unwrap_err();
        assert!(err.message.contains("re-pointed"), "{}", err.message);
        assert_eq!(kept(&stored_skill(&repo.store, "a")), kept(&repointed));
        assert!(pending::load("a").unwrap().is_some());

        let read = Binding::of(&repo.store, &snapshot).unwrap();
        let unreachable = || AppError::git("fatal: unable to access: Could not resolve host: example.test");
        let err = repository_read_failed(&repo.store, &snapshot, &read, None, UpdatingMarker::NotSet, unreachable()).unwrap_err();
        assert!(err.message.contains("re-pointed"), "{}", err.message);
        assert_eq!(kept(&stored_skill(&repo.store, "a")), kept(&repointed));

        repo.store.delete_skill("a").unwrap();
        assert!(repository_read_failed(&repo.store, &snapshot, &read, None, UpdatingMarker::NotSet, unreachable()).is_err());
        assert!(repo.store.get_skill_by_id("a").unwrap().is_none());
    }

    /// Round 2, A1: an update that read the git skill before it was kept as
    /// local writes nothing when it finishes, whichever way it finishes: the
    /// local skill keeps its bytes, its type, no source and `local_only`.
    #[test]
    fn an_update_finishing_after_keep_local_leaves_the_local_skill_alone() {
        let repo = test_repo();
        let (dir, url, first) = monorepo(&repo);
        insert_monorepo_skill(&repo.store, "a", &url, Some("skills/a"), &first);
        let mut snapshot = stored_skill(&repo.store, "a");
        let read = Binding::of(&repo.store, &snapshot).unwrap();
        let source = git_source_from_skill(&snapshot).unwrap();
        keep_skill_as_local_internal(&repo.store, "a", false).unwrap();
        let central = Path::new(&snapshot.central_path).to_path_buf();
        let local = |store: &SkillStore| {
            let skill = stored_skill(store, "a");
            (
                fs::read(central.join("SKILL.md")).unwrap(),
                skill.source_type,
                skill.source_ref,
                skill.source_revision,
                skill.update_status,
                skill.last_check_error,
            )
        };
        let kept = local(&repo.store);
        assert_eq!((kept.1.as_str(), kept.4.as_str()), ("local", "local_only"));
        let superseded = |result: Result<UpdateSkillResult, AppError>, path: &str| {
            let err = result.err().unwrap_or_else(|| panic!("{path}: applied"));
            assert!(err.message.contains("made local"), "{path}: {}", err.message);
            assert_eq!(local(&repo.store), kept, "{path}");
        };

        let changed = commit_file(&dir, "skills/a/SKILL.md", "---\nname: a\n---\nchanged upstream\n");
        superseded(try_apply_read(&repo.store, &snapshot, &read, &source, &dir, &changed), "apply");
        snapshot.content_hash =
            Some(crate::core::content_hash::hash_directory(&dir.join("skills/a")).unwrap());
        superseded(try_apply_read(&repo.store, &snapshot, &read, &source, &dir, &changed), "identical content");
        let missing = "0123456789abcdef0123456789abcdef01234567";
        superseded(try_apply_read(&repo.store, &snapshot, &read, &source, &dir, missing), "error");
        let inconclusive = AppError::git("fatal: Remote branch dev not found in upstream origin");
        superseded(repository_read_failed(&repo.store, &snapshot, &read, None, UpdatingMarker::NotSet, inconclusive), "read error");
        let offline = AppError::git("fatal: unable to access: Could not resolve host: example.test");
        superseded(repository_read_failed(&repo.store, &snapshot, &read, None, UpdatingMarker::NotSet, offline), "unreachable");
        superseded(mark_updating(&repo.store, &snapshot, &read).map(|_| unreachable!()), "start");
        superseded(restore_cancelled(&repo.store, &snapshot, &read).map(|_| unreachable!()), "cancel");
    }

    /// Round 2, A1: an older attempt's gone answer, on the same URL, branch
    /// and subpath, loses to a newer attempt that recorded a newer revision or
    /// held a newer merge meanwhile; neither is overwritten or dropped.
    #[test]
    fn a_stale_gone_answer_leaves_a_newer_revision_and_merge_alone() {
        use crate::core::skill_update_merge::pending;
        let repo = test_repo();
        let (dir, url, first) = monorepo(&repo);
        insert_monorepo_skill(&repo.store, "a", &url, Some("skills/a"), &first);
        let older = stored_skill(&repo.store, "a");
        let older_read = Binding::of(&repo.store, &older).unwrap();
        let second = commit_file(&dir, "skills/a/SKILL.md", "---\nname: a\n---\nsecond\n");
        git_in(&dir, &["rm", "-rq", "skills/a"]);
        let gone = commit_file(&dir, "README.md", "a moved out\n");
        let source = git_source_from_skill(&older).unwrap();

        // A newer update installed `second` meanwhile.
        repo.store
            .update_skill_source_metadata("a", Some(&url), Some("skills/a"), None, Some(&second))
            .unwrap();
        repo.store.update_skill_check_state("a", Some(&second), "up_to_date", None).unwrap();
        let err = try_apply_read(&repo.store, &older, &older_read, &source, &dir, &gone).unwrap_err();
        assert!(err.message.contains("updated again"), "{}", err.message);
        let after = stored_skill(&repo.store, "a");
        assert_eq!(after.source_revision.as_deref(), Some(second.as_str()));
        assert_eq!(after.update_status, "up_to_date");

        // A newer attempt held a merge meanwhile.
        let newer = stored_skill(&repo.store, "a");
        let newer_read = Binding::of(&repo.store, &newer).unwrap();
        hold_merge(&newer, "a");
        repo.store.update_skill_check_state("a", Some(&second), "update_available", None).unwrap();
        let held = pending::fingerprint("a").unwrap();
        assert!(try_apply_read(&repo.store, &newer, &newer_read, &source, &dir, &gone).is_err());
        assert_eq!(pending::fingerprint("a").unwrap(), held);
        assert_eq!(stored_skill(&repo.store, "a").update_status, "update_available");

        // An attempt that read that very merge drops it with the answer.
        let current = stored_skill(&repo.store, "a");
        let result = apply_fetched(&repo.store, &current, &source, &dir, &gone);
        assert_eq!(result.skill.update_status, source_state::SOURCE_GONE);
        assert!(pending::fingerprint("a").unwrap().is_none());
    }

    /// The library copy of monorepo skill `a`, as installed: what lets an
    /// update of it at the same revision record without touching files.
    fn as_installed(dir: &Path, mut skill: SkillRecord) -> SkillRecord {
        skill.content_hash = Some(crate::core::content_hash::hash_directory(&dir.join("skills/a")).unwrap());
        skill
    }

    const SAME_REVISION_PROBE_ENV: &str = "SKILLS_MANAGER_SAME_REVISION_PROBE";

    /// Round 3 and Round 4, A1: two attempts read the same revision with
    /// nothing held, so the skill's row looks the same to both. The newer
    /// one, in another process (the CLI beside the desktop app), finds the
    /// source back and saves `up_to_date`. The older one answering
    /// afterwards, with a network failure, a gone source or another failure,
    /// saves nothing.
    #[test]
    fn a_stale_answer_at_the_same_revision_leaves_a_newer_up_to_date_from_another_process_alone() {
        let repo = test_repo();
        let (dir, url, first) = monorepo(&repo);
        insert_monorepo_skill(&repo.store, "a", &url, Some("skills/a"), &first);
        let source = git_source_from_skill(&stored_skill(&repo.store, "a")).unwrap();
        // Recorded as an update records it, so the row's source fields are
        // what the newer attempt writes again.
        apply_fetched(&repo.store, &as_installed(&dir, stored_skill(&repo.store, "a")), &source, &dir, &first);
        repo.store
            .update_skill_check_state("a", Some(&first), source_state::SOURCE_UNREACHABLE, Some("offline"))
            .unwrap();
        let older = as_installed(&dir, stored_skill(&repo.store, "a"));
        let older_read = Binding::of(&repo.store, &older).unwrap();

        let name = concat!(module_path!(), "::same_revision_answer_probe").split_once("::").unwrap().1;
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--ignored", "--nocapture", "--test-threads=1"])
            .env(SAME_REVISION_PROBE_ENV, repo._tmp.path())
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(stored_skill(&repo.store, "a").update_status, "up_to_date");
        let answer = |store: &SkillStore| {
            let skill = stored_skill(store, "a");
            (skill.update_status, skill.last_check_error, skill.remote_revision, skill.source_revision, skill.last_checked_at)
        };
        let recovered = answer(&repo.store);
        assert_eq!(recovered.1, None);
        let superseded = |result: Result<UpdateSkillResult, AppError>, path: &str| {
            let err = result.err().unwrap_or_else(|| panic!("{path}: recorded"));
            assert!(err.message.contains("updated again"), "{path}: {}", err.message);
            assert_eq!(answer(&repo.store), recovered, "{path}");
        };

        let offline = AppError::git("fatal: unable to access: Could not resolve host: example.test");
        superseded(repository_read_failed(&repo.store, &older, &older_read, Some(&first), UpdatingMarker::Set, offline), "unreachable");
        let inconclusive = AppError::git("fatal: Remote branch dev not found in upstream origin");
        superseded(repository_read_failed(&repo.store, &older, &older_read, Some(&first), UpdatingMarker::Set, inconclusive), "error");
        git_in(&dir, &["rm", "-rq", "skills/a"]);
        let gone = commit_file(&dir, "README.md", "a moved out\n");
        superseded(try_apply_read(&repo.store, &older, &older_read, &source, &dir, &gone), "gone");
    }

    /// The newer attempt of the test above, in a process of its own: the
    /// library is the parent test's, named by its temp folder.
    #[test]
    #[ignore = "run by a_stale_answer_at_the_same_revision_leaves_a_newer_up_to_date_from_another_process_alone in a child process"]
    fn same_revision_answer_probe() {
        let Some(root) = std::env::var_os(SAME_REVISION_PROBE_ENV).map(PathBuf::from) else {
            return;
        };
        let _lock = central_repo::test_base_dir_lock();
        central_repo::set_test_home_dir_override(Some(root.join("home")));
        central_repo::set_test_config_path_override(Some(root.join("config.json")));
        central_repo::set_test_base_dir_override(Some(root.join("repo")));
        let store = SkillStore::new(&root.join("repo").join("test.db")).unwrap();
        let dir = root.join("monorepo");
        let revision = git_in(&dir, &["rev-parse", "HEAD"]);
        let skill = as_installed(&dir, stored_skill(&store, "a"));
        let source = git_source_from_skill(&skill).unwrap();

        let newer = apply_fetched(&store, &skill, &source, &dir, &revision);
        assert_eq!(newer.skill.update_status, "up_to_date");
    }

    /// Round 2, A2: the held merge goes only once `source_gone` is saved. A
    /// write the database refuses puts it back, and the update stays a
    /// retryable failure.
    #[test]
    fn a_gone_answer_that_cannot_be_saved_keeps_the_held_merge() {
        use crate::core::skill_update_merge::pending;
        let repo = test_repo();
        let (dir, url, first) = monorepo(&repo);
        insert_monorepo_skill(&repo.store, "a", &url, Some("skills/a"), &first);
        git_in(&dir, &["rm", "-rq", "skills/a"]);
        git_in(&dir, &["commit", "-qm", "retire a"]);
        let head = git_in(&dir, &["rev-parse", "HEAD"]);
        let snapshot = stored_skill(&repo.store, "a");
        let source = git_source_from_skill(&snapshot).unwrap();
        hold_merge(&snapshot, "a");
        let held = pending::fingerprint("a").unwrap();

        let db = rusqlite::Connection::open(central_repo::base_dir().join("test.db")).unwrap();
        db.execute_batch(
            "CREATE TRIGGER refuse BEFORE UPDATE ON skills WHEN NEW.update_status = 'source_gone' \
             BEGIN SELECT RAISE(ABORT, 'refused by the test'); END;",
        )
        .unwrap();
        assert!(try_apply_fetched(&repo.store, &snapshot, &source, &dir, &head).is_err());
        assert_eq!(pending::fingerprint("a").unwrap(), held);
        assert_eq!(stored_skill(&repo.store, "a").update_status, "error");
        db.execute_batch("DROP TRIGGER refuse;").unwrap();

        let result = apply_fetched(&repo.store, &stored_skill(&repo.store, "a"), &source, &dir, &head);
        assert_eq!(result.skill.update_status, source_state::SOURCE_GONE);
        assert!(!pending::dir_for("a").unwrap().exists());
    }

    /// The held merge goes before the source is recorded gone. A record that
    /// cannot be dropped keeps the update a retryable failure (review #7).
    #[test]
    fn a_held_merge_that_cannot_be_dropped_keeps_the_update_retryable() {
        use crate::core::skill_update_merge::pending;
        let repo = test_repo();
        let (dir, url, first) = monorepo(&repo);
        insert_monorepo_skill(&repo.store, "a", &url, Some("skills/a"), &first);
        git_in(&dir, &["rm", "-rq", "skills/a"]);
        git_in(&dir, &["commit", "-qm", "retire a"]);
        let head = git_in(&dir, &["rev-parse", "HEAD"]);
        let snapshot = stored_skill(&repo.store, "a");
        let source = git_source_from_skill(&snapshot).unwrap();

        hold_merge(&snapshot, "another-skill");
        let err = try_apply_fetched(&repo.store, &snapshot, &source, &dir, &head).unwrap_err();
        let after = stored_skill(&repo.store, "a");
        assert_eq!(after.update_status, "error");
        assert_eq!(after.last_check_error.as_deref(), Some(err.message.as_str()));
        assert!(pending::dir_for("a").unwrap().join("merge.json").exists());

        hold_merge(&snapshot, "a");
        let result = apply_fetched(&repo.store, &stored_skill(&repo.store, "a"), &source, &dir, &head);
        assert_eq!(result.skill.update_status, source_state::SOURCE_GONE);
        assert!(!pending::dir_for("a").unwrap().exists());
    }

    /// A new diagnosis replaces a source state: an unreachable skill found
    /// gone is gone, and an inconclusive failure keeps the state (review #3).
    #[test]
    fn only_a_new_diagnosis_replaces_a_source_state() {
        let repo = test_repo();
        let (dir, url, first) = monorepo(&repo);
        insert_monorepo_skill(&repo.store, "a", &url, Some("skills/a"), &first);
        repo.store
            .update_skill_check_state("a", Some(&first), source_state::SOURCE_UNREACHABLE, Some("offline"))
            .unwrap();
        let snapshot = stored_skill(&repo.store, "a");

        let inconclusive = AppError::git("fatal: Remote branch dev not found in upstream origin");
        let read = Binding::of(&repo.store, &snapshot).unwrap();
        let err = repository_read_failed(&repo.store, &snapshot, &read, Some("other"), UpdatingMarker::Set, inconclusive).unwrap_err();
        assert!(err.message.contains("Remote branch"));
        let after = stored_skill(&repo.store, "a");
        assert_eq!(after.update_status, source_state::SOURCE_UNREACHABLE);
        assert_eq!(after.last_check_error.as_deref(), Some("offline"));
        assert_eq!(after.remote_revision.as_deref(), Some(first.as_str()));

        git_in(&dir, &["rm", "-rq", "skills/a"]);
        git_in(&dir, &["commit", "-qm", "retire a"]);
        let head = git_in(&dir, &["rev-parse", "HEAD"]);
        let source = git_source_from_skill(&snapshot).unwrap();
        let result = apply_fetched(&repo.store, &snapshot, &source, &dir, &head);
        assert_eq!(result.skill.update_status, source_state::SOURCE_GONE);
        assert!(result.skill.last_check_error.is_none());
    }

    /// The reported bug, end to end through the real check: a commit that only
    /// touches `skills/a` is an update for `a` and nothing else in that repo —
    /// except a skill installed from the repository root, which still sees
    /// every commit, exactly as before.
    #[test]
    fn a_monorepo_commit_flags_only_the_skill_it_touches() {
        let repo = test_repo();
        let (dir, url, first) = monorepo(&repo);
        insert_monorepo_skill(&repo.store, "a", &url, Some("skills/a"), &first);
        insert_monorepo_skill(&repo.store, "b", &url, Some("skills/b"), &first);
        insert_monorepo_skill(&repo.store, "root", &url, None, &first);

        let head = commit_file(&dir, "skills/a/SKILL.md", "---\nname: a\n---\nchanged\n");

        let check = |id: &str| check_skill_update_internal(&repo.store, id, true, None).unwrap();
        assert_eq!(check("a").update_status, "update_available");
        assert_eq!(check("b").update_status, "up_to_date");
        assert_eq!(check("root").update_status, "update_available");

        // `b`'s directory is the same tree at the new head, so that head is now
        // what it was installed from: the next check needs no fetch.
        let b = repo.store.get_skill_by_id("b").unwrap().unwrap();
        assert_eq!(b.source_revision.as_deref(), Some(head.as_str()));
        assert_eq!(b.remote_revision.as_deref(), Some(head.as_str()));
        let a = repo.store.get_skill_by_id("a").unwrap().unwrap();
        assert_eq!(a.source_revision.as_deref(), Some(first.as_str()));

        // A `.gitattributes` above the directory changes the bytes an update
        // writes into it — here every line ending — while its tree stays put.
        commit_file(&dir, ".gitattributes", "skills/b/** text eol=crlf\n");
        assert_eq!(check("b").update_status, "update_available");
        let b = repo.store.get_skill_by_id("b").unwrap().unwrap();
        assert_eq!(b.source_revision.as_deref(), Some(head.as_str()));
    }

    /// An installed revision the server no longer has cannot be compared.
    /// A successful head lookup does not establish an update for that subtree.
    #[test]
    fn an_unfetchable_installed_revision_records_a_failed_check() {
        let repo = test_repo();
        let (dir, url, _) = monorepo(&repo);
        let gone = "0123456789abcdef0123456789abcdef01234567";
        insert_monorepo_skill(&repo.store, "b", &url, Some("skills/b"), gone);
        commit_file(&dir, "skills/a/SKILL.md", "---\nname: a\n---\nchanged\n");

        let err = check_skill_update_internal(&repo.store, "b", true, None).unwrap_err();

        let b = repo.store.get_skill_by_id("b").unwrap().unwrap();
        assert_eq!(b.update_status, "error");
        assert_eq!(b.last_check_error.as_deref(), Some(err.message.as_str()));
        assert_eq!(b.source_revision.as_deref(), Some(gone));
    }

    /// "Check all" resolves each remote once. Its siblings — here installed at
    /// different revisions — are answered from that one resolution.
    #[test]
    fn one_resolution_answers_every_sibling_of_a_remote() {
        let repo = test_repo();
        let (dir, url, first) = monorepo(&repo);
        let second = commit_file(&dir, "SKILL.md", "---\nname: root\n---\nroot only\n");
        commit_file(&dir, "skills/a/SKILL.md", "---\nname: a\n---\nchanged\n");

        let key = remote(&url, None);
        let installed: HashSet<(String, String)> = [
            (first.clone(), "skills/a".to_string()),
            (second.clone(), "skills/b".to_string()),
        ]
        .into_iter()
        .collect();
        let out = resolve_remotes_concurrent(HashMap::from([(key.clone(), installed)]), None);

        assert_eq!(
            *out[&key].unchanged,
            HashSet::from([(second, "skills/b".to_string())])
        );
    }

    fn write_skill(dir: &Path, name: &str) {
        fs::create_dir_all(dir).unwrap();
        fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: d\n---\nbody\n"),
        )
        .unwrap();
    }

    #[test]
    fn repoint_accepts_a_valid_subpath() {
        let tmp = tempdir().unwrap();
        let repo = tmp.path();
        write_skill(&repo.join("note-manager"), "note-manager");

        let resolved = resolve_repoint_skill_dir(repo, Some("note-manager")).unwrap();
        assert_eq!(resolved, repo.join("note-manager"));
    }

    #[test]
    fn repoint_accepts_repo_root_when_it_is_a_skill() {
        let tmp = tempdir().unwrap();
        write_skill(tmp.path(), "root-skill");

        let resolved = resolve_repoint_skill_dir(tmp.path(), None).unwrap();
        assert_eq!(resolved, tmp.path());
    }

    #[test]
    fn repoint_rejects_repo_root_without_skill_md() {
        let tmp = tempdir().unwrap();
        fs::create_dir_all(tmp.path().join("some-dir")).unwrap();

        let err = resolve_repoint_skill_dir(tmp.path(), None).unwrap_err();
        assert!(
            err.message.contains("not a skill directory"),
            "{}",
            err.message
        );
    }

    #[test]
    fn repoint_rejects_missing_subpath_instead_of_falling_back() {
        let tmp = tempdir().unwrap();
        let repo = tmp.path();
        // A real skill exists elsewhere: the lenient resolver would discover it.
        write_skill(&repo.join("other"), "other");

        let err = resolve_repoint_skill_dir(repo, Some("typo")).unwrap_err();
        assert!(err.message.contains("does not exist"), "{}", err.message);
    }

    #[test]
    fn repoint_rejects_subpath_that_is_not_a_skill_dir() {
        let tmp = tempdir().unwrap();
        let repo = tmp.path();
        fs::create_dir_all(repo.join("docs")).unwrap();

        let err = resolve_repoint_skill_dir(repo, Some("docs")).unwrap_err();
        assert!(
            err.message.contains("not a skill directory"),
            "{}",
            err.message
        );
    }

    #[test]
    fn repoint_rejects_absolute_subpath() {
        let tmp = tempdir().unwrap();
        let outside = tmp.path().join("outside");
        write_skill(&outside, "outside");
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();

        // `Path::join` returns an absolute argument verbatim, so without the
        // guard this would install a directory from outside the checkout.
        let err = resolve_repoint_skill_dir(&repo, Some(outside.to_str().unwrap())).unwrap_err();
        assert!(
            err.message.contains("outside the repository"),
            "{}",
            err.message
        );
    }

    #[test]
    fn repoint_rejects_parent_traversal_subpath() {
        let tmp = tempdir().unwrap();
        write_skill(&tmp.path().join("outside"), "outside");
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();

        let err = resolve_repoint_skill_dir(&repo, Some("../outside")).unwrap_err();
        assert!(
            err.message.contains("outside the repository"),
            "{}",
            err.message
        );
    }

    #[cfg(unix)]
    #[test]
    fn repoint_rejects_symlink_escaping_the_checkout() {
        let tmp = tempdir().unwrap();
        let outside = tmp.path().join("outside");
        write_skill(&outside, "outside");
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        std::os::unix::fs::symlink(&outside, repo.join("link")).unwrap();

        let err = resolve_repoint_skill_dir(&repo, Some("link")).unwrap_err();
        assert!(
            err.message.contains("outside the repository"),
            "{}",
            err.message
        );
    }

    // ── resolve_skill_dir: install / update / preview resolution ───────────
    //
    // Both inputs reach this from a URL the user pasted. The cases below are
    // the ones that let a crafted or merely wrong URL resolve to something the
    // caller did not ask for.

    #[test]
    fn resolve_accepts_a_subpath_inside_the_checkout() {
        let tmp = tempdir().unwrap();
        write_skill(&tmp.path().join("skills").join("pdf"), "pdf");

        let resolved = resolve_skill_dir(tmp.path(), Some("skills/pdf"), None).unwrap();
        assert_eq!(resolved, tmp.path().join("skills").join("pdf"));
    }

    #[test]
    fn resolve_still_returns_a_container_for_enumeration() {
        // preview/confirm install walk a container to list the skills inside
        // it, so an existing non-skill directory must keep resolving.
        let tmp = tempdir().unwrap();
        write_skill(&tmp.path().join("skills").join("pdf"), "pdf");
        write_skill(&tmp.path().join("skills").join("docx"), "docx");

        let resolved = resolve_skill_dir(tmp.path(), Some("skills"), None).unwrap();
        assert_eq!(resolved, tmp.path().join("skills"));
        // What preview/confirm actually do with that container.
        assert_eq!(collect_git_skill_dirs(&resolved).len(), 2);
    }

    #[test]
    fn resolve_rejects_parent_traversal_with_and_without_a_locator() {
        let tmp = tempdir().unwrap();
        write_skill(&tmp.path().join("outside"), "outside");
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();

        // A locator must not soften the traversal check: the escaping path is
        // refused either way, never quietly ignored in favour of discovery.
        for locator in [None, Some("outside")] {
            let err = resolve_skill_dir(&repo, Some("../outside"), locator).unwrap_err();
            assert!(
                err.message.contains("outside the repository"),
                "locator {locator:?}: {}",
                err.message
            );
        }
    }

    #[test]
    fn resolve_rejects_absolute_subpath() {
        let tmp = tempdir().unwrap();
        let outside = tmp.path().join("outside");
        write_skill(&outside, "outside");
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();

        let err =
            resolve_skill_dir(&repo, Some(outside.to_str().unwrap()), None).unwrap_err();
        assert!(
            err.message.contains("outside the repository"),
            "{}",
            err.message
        );
    }

    #[cfg(unix)]
    #[test]
    fn resolve_rejects_subpath_symlinked_out_of_the_checkout() {
        let tmp = tempdir().unwrap();
        let outside = tmp.path().join("outside");
        write_skill(&outside, "outside");
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        std::os::unix::fs::symlink(&outside, repo.join("link")).unwrap();

        let err = resolve_skill_dir(&repo, Some("link"), None).unwrap_err();
        assert!(
            err.message.contains("outside the repository"),
            "{}",
            err.message
        );
    }

    #[test]
    fn resolve_rejects_a_locator_that_escapes_the_checkout() {
        // Stored locators can predate marketplace input validation.
        let tmp = tempdir().unwrap();
        write_skill(&tmp.path().join("outside"), "outside");
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();

        let err = resolve_skill_dir(&repo, None, Some("../outside")).unwrap_err();
        assert!(
            err.message.contains("outside the repository"),
            "{}",
            err.message
        );
    }

    #[test]
    fn resolve_refuses_a_missing_subpath_instead_of_discovering_the_container() {
        // The measured bug: a tree URL naming a directory that does not exist
        // installed the whole `skills/` container as one skill.
        let tmp = tempdir().unwrap();
        write_skill(&tmp.path().join("skills").join("pdf"), "pdf");

        let err = resolve_skill_dir(tmp.path(), Some("artifacts-builder"), None).unwrap_err();
        assert!(err.message.contains("does not exist"), "{}", err.message);
    }

    #[test]
    fn resolve_lets_a_locator_recover_a_skill_that_moved_upstream() {
        // #278's recovery path: the stored subpath is stale because upstream
        // reorganized, and the locator finds the skill at its new home.
        let tmp = tempdir().unwrap();
        write_skill(&tmp.path().join("skills").join("db"), "db");

        let resolved = resolve_skill_dir(tmp.path(), Some("db"), Some("db")).unwrap();
        assert_eq!(resolved, tmp.path().join("skills").join("db"));
    }

    #[test]
    fn resolve_lets_a_locator_override_a_path_that_is_no_longer_the_skill() {
        // The harder half of a reorganization: the stored path still exists,
        // but upstream turned it into a container and moved the skill. Taking
        // the path would copy the container over the installed skill.
        let tmp = tempdir().unwrap();
        fs::create_dir_all(tmp.path().join("db")).unwrap();
        write_skill(&tmp.path().join("db").join("nested"), "nested");
        write_skill(&tmp.path().join("skills").join("db"), "db");

        let resolved = resolve_skill_dir(tmp.path(), Some("db"), Some("db")).unwrap();
        assert_eq!(resolved, tmp.path().join("skills").join("db"));
    }

    #[test]
    fn resolve_errors_when_the_locator_finds_nothing() {
        // Still #278: no match must not fall through to a container or root.
        let tmp = tempdir().unwrap();
        write_skill(&tmp.path().join("skills").join("db"), "db");

        let err = resolve_skill_dir(tmp.path(), Some("gone"), Some("nope-not-here")).unwrap_err();
        assert!(err.message.contains("not found"), "{}", err.message);
    }

    /// #435: removing a library skill used to delete whatever sat at each
    /// recorded target. A real directory that replaced our symlink is the
    /// user's local fork — it must survive the removal.
    #[test]
    fn deleting_a_skill_preserves_user_content_that_replaced_a_recorded_link() {
        let repo = test_repo();
        let dir = write_skill_dir("my-skill");
        repo.store
            .insert_skill(&sample_skill("s1", "my-skill", &dir))
            .unwrap();

        let agent_tmp = tempdir().unwrap();
        let target = agent_tmp.path().join("my-skill");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("mine.txt"), "DO_NOT_OVERWRITE").unwrap();
        repo.store
            .insert_target(&SkillTargetRecord {
                id: "t1".to_string(),
                skill_id: "s1".to_string(),
                tool: "test_agent".to_string(),
                target_path: target.to_string_lossy().to_string(),
                mode: "symlink".to_string(),
                status: "ok".to_string(),
                synced_at: Some(1),
                last_error: None,
                source_hash: None,
            })
            .unwrap();

        let result = delete_managed_skills_by_ids(&repo.store, &["s1".to_string()]).unwrap();

        assert_eq!(result.deleted, 1);
        assert!(result.failed.is_empty());
        assert_eq!(
            fs::read_to_string(target.join("mine.txt")).unwrap(),
            "DO_NOT_OVERWRITE",
            "the user's local fork must survive the skill removal"
        );
        assert!(repo.store.get_targets_for_skill("s1").unwrap().is_empty());
    }

    fn site_skill_source(body: &str) -> TempDir {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("SKILL.md"), body).unwrap();
        dir
    }

    /// Reinstalling a website skill, however its URL is spelled, updates the
    /// record and directory it already has. A same-named skill from another
    /// site gets its own, even with identical content.
    #[test]
    fn a_site_skill_reinstall_keeps_its_record_and_another_site_gets_its_own() {
        let repo = test_repo();
        let feishu = "https://skills.sh/site/open.feishu.cn/lark-im";
        let v1 = site_skill_source("---\nname: lark-im\n---\nv1\n");
        let (id, installed) =
            install_site_skill_dir(&repo.store, feishu, v1.path(), None, "r", None, None).unwrap();

        let v2 = site_skill_source("---\nname: lark-im\n---\nv2\n");
        let respelled = "https://www.skills.sh/site/open.feishu.cn/lark-im";
        let (again, _) =
            install_site_skill_dir(&repo.store, respelled, v2.path(), None, "r", None, None).unwrap();
        assert_eq!(again, id);
        assert!(fs::read_to_string(installed.central_path.join("SKILL.md")).unwrap().ends_with("v2\n"));
        assert!(!central_repo::skills_dir().join("lark-im-2").exists());

        let larksuite = "https://skills.sh/site/open.larksuite.com/lark-im";
        let (other, other_result) =
            install_site_skill_dir(&repo.store, larksuite, v2.path(), None, "r", None, None).unwrap();
        assert_ne!(other, id);
        assert_eq!(other_result.name, "lark-im-2");
        let original = repo.store.get_skill_by_id(&id).unwrap().unwrap();
        assert_eq!(original.source_ref.as_deref(), Some(feishu));
    }

    #[test]
    fn website_install_keeps_the_decoded_id_as_its_directory_and_encoded_url_as_its_source() {
        let repo = test_repo();
        let source = site_skill_source("website content");
        let name = "技能 #50%2F@";
        let url = skillssh_api::marketplace_url("example.org", name).unwrap();
        let (id, installed) = install_site_skill_dir(&repo.store, &url, source.path(), None, "r", None, None).unwrap();
        assert_eq!(installed.central_path, central_repo::skills_dir().join(name));
        assert_eq!(repo.store.get_skill_by_id(&id).unwrap().unwrap().source_ref, Some(url));
    }

    /// A skills.sh id becomes a directory name in the library, so only one
    /// plain path segment is accepted (#422), checked before any record is
    /// looked up; ordinary names still install under their own name.
    #[test]
    fn a_skillssh_id_must_be_one_path_segment() {
        let repo = test_repo();
        for bad in [
            "../escape", "../../escape", "a/b", "a\\b", "..", ".", "/abs", "  ../x  ",
            "C:x", "a:b", "a\u{1}b", "a|b", "a*b", "CON", "nul.txt", "trailing.",
            "demo ", " demo", "demo\n", "\tdemo", "COM¹", "lpt³.txt",
        ] {
            let result = resolve_skillssh_install_target(&repo.store, &format!("o/r/{bad}"), bad);
            assert!(result.is_err(), "{bad:?} must be rejected, got {result:?}");
        }
        // A record for the same source does not let a bad id through.
        let inside = write_skill_dir("evil");
        let mut record = sample_skill("s-evil", "evil", &inside);
        record.source_type = "skillssh".to_string();
        record.source_ref = Some("o/r/../evil".to_string());
        repo.store.insert_skill(&record).unwrap();
        assert!(resolve_skillssh_install_target(&repo.store, "o/r/../evil", "../evil").is_err());

        for good in ["frontend-design", "my_skill", "v1.2", "技能", "a b", "x@y", "(beta)"] {
            let (name, path) =
                resolve_skillssh_install_target(&repo.store, &format!("o/r/{good}"), good).unwrap();
            assert_eq!(name, good);
            assert_eq!(path, central_repo::skills_dir().join(good));
        }
    }

    #[test]
    fn an_invalid_skillssh_id_is_rejected_before_any_record_lookup() {
        use crate::core::error::ErrorKind;

        let repo = test_repo();
        // Make every skill lookup fail, including a lookup that finds no record.
        let db = rusqlite::Connection::open(central_repo::base_dir().join("test.db")).unwrap();
        db.execute_batch("ALTER TABLE skills RENAME TO unavailable").unwrap();
        let resolve = |id| resolve_skillssh_install_target(&repo.store, "o/r/demo", id);
        assert_eq!(resolve("demo").unwrap_err().kind, ErrorKind::Database);
        assert_eq!(resolve("demo ").unwrap_err().kind, ErrorKind::InvalidInput);
    }

    /// A record written before ids were checked can point outside the library;
    /// reinstalling it would replace that directory wholesale, so it is refused
    /// and the directory is left alone (#422).
    #[test]
    fn a_reinstall_recorded_outside_the_library_is_refused() {
        let repo = test_repo();
        // The shape an unchecked id left behind: lexically under the library.
        let outside = central_repo::skills_dir().join("../outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("keep.txt"), "mine").unwrap();
        let mut record = sample_skill("s-out", "escape", &outside);
        record.source_type = "skillssh".to_string();
        record.source_ref = Some("o/r/escape".to_string());
        repo.store.insert_skill(&record).unwrap();

        let result = resolve_skillssh_install_target(&repo.store, "o/r/escape", "escape");
        assert!(result.is_err(), "got {result:?}");
        assert_eq!(fs::read_to_string(outside.join("keep.txt")).unwrap(), "mine");

        let inside = write_skill_dir("fine");
        let mut ok = sample_skill("s-in", "fine", &inside);
        ok.source_type = "skillssh".to_string();
        ok.source_ref = Some("o/r/fine".to_string());
        repo.store.insert_skill(&ok).unwrap();
        let (name, path) = resolve_skillssh_install_target(&repo.store, "o/r/fine", "fine").unwrap();
        assert_eq!((name.as_str(), path), ("fine", inside));
    }

    /// Every replace-in-place (update, set-source, relink, reimport) stages
    /// next to the directory it replaces through `staged_path_for`, which
    /// refuses a directory outside the library (#422).
    #[test]
    fn staging_is_refused_outside_the_library() {
        let repo = test_repo();
        let outside = repo._tmp.path().join("outside");
        assert!(staged_path_for(&outside.to_string_lossy()).is_err());
        let lib = central_repo::skills_dir();
        assert!(staged_path_for(&lib.join("../outside").to_string_lossy()).is_err());
        assert!(staged_path_for(&lib.to_string_lossy()).is_err());
        let staged = staged_path_for(&lib.join("cat/fine").to_string_lossy()).unwrap();
        assert_eq!(staged.parent(), Some(lib.join("cat").as_path()));
    }

    #[test]
    fn recorded_paths_check_linked_parents_and_leaves_before_staging_or_reinstall() {
        let repo = test_repo();
        let library = central_repo::skills_dir();
        let outside = repo._tmp.path().join("other");
        fs::create_dir_all(outside.join("existing")).unwrap();
        fs::write(outside.join("existing/marker"), b"original").unwrap();
        let link = library.join("linked");
        #[cfg(windows)]
        junction::create(&outside, &link).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, &link).unwrap();

        for (i, path) in [link.clone(), link.join("existing"), link.join("absent")].iter().enumerate() {
            let id = format!("example-{i}");
            let source = format!("owner/repo/{id}");
            let mut skill = sample_skill(&id, &id, path);
            skill.source_type = "skillssh".into();
            skill.source_ref = Some(source.clone());
            repo.store.insert_skill(&skill).unwrap();
            assert!(staged_path_for(&skill.central_path).is_err());
            assert!(resolve_skillssh_install_target(&repo.store, &source, &id).is_err());
        }
        assert_eq!(fs::read(outside.join("existing/marker")).unwrap(), b"original");
        assert!(!outside.join("absent").exists());

        let dangling = library.join("dangling");
        let target = repo._tmp.path().join("removed");
        fs::create_dir(&target).unwrap();
        #[cfg(windows)]
        junction::create(&target, &dangling).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, &dangling).unwrap();
        fs::remove_dir(target).unwrap();
        assert!(staged_path_for(&dangling.to_string_lossy()).is_err());
        assert!(staged_path_for(&dangling.join("absent").to_string_lossy()).is_err());
        let (name, _) = resolve_skillssh_install_target(&repo.store, "o/r/dangling", "dangling").unwrap();
        assert_eq!(name, "dangling-2");
    }

    #[cfg(windows)]
    #[test]
    fn recorded_paths_use_the_filesystems_root_casing() {
        let _repo = test_repo();
        let library = central_repo::skills_dir();
        let alternate = library.with_file_name("SKILLS");
        // A case-sensitive library parent distinguishes these two names.
        fs::write(library.join("identity"), b"scratch library").unwrap();
        let same_root = alternate.join("identity").is_file();
        for leaf in ["present", "missing"] {
            if leaf == "present" {
                fs::create_dir(library.join(leaf)).unwrap();
            }
            assert_eq!(library_dir(&alternate.join(leaf).to_string_lossy()).is_ok(), same_root);
        }
        assert!(library_dir(&alternate.to_string_lossy()).is_err());
    }

    /// A local reimport of a record that points outside the library fails
    /// without creating anything next to, or touching, that directory.
    #[test]
    fn a_reimport_recorded_outside_the_library_leaves_it_alone() {
        let repo = test_repo();
        let outside = central_repo::skills_dir().join("../outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("SKILL.md"), "---\nname: escape\n---\nmine\n").unwrap();
        let source = repo._tmp.path().join("source");
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("SKILL.md"), "---\nname: escape\n---\nnew\n").unwrap();
        let mut record = sample_skill("s-out", "escape", &outside);
        record.source_type = "local".to_string();
        record.source_ref = Some(source.to_string_lossy().to_string());
        repo.store.insert_skill(&record).unwrap();

        let err = reimport_local_skill_internal(&repo.store, "s-out", None).unwrap_err();
        assert!(err.message.contains("outside the library"), "{err}");
        assert!(fs::read_to_string(outside.join("SKILL.md")).unwrap().ends_with("mine\n"));
        let parent = central_repo::skills_dir().parent().unwrap().to_path_buf();
        let siblings: Vec<_> = fs::read_dir(parent).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert!(
            siblings.iter().all(|n| !n.to_string_lossy().contains("staged")),
            "staging created next to the outside directory: {siblings:?}"
        );
    }

    /// Deleting a record that points outside the library fails and removes
    /// nothing: not the directory, not its deployments, not the record.
    #[test]
    fn deleting_a_skill_recorded_outside_the_library_removes_nothing() {
        let repo = test_repo();
        let outside = central_repo::skills_dir().join("../outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("keep.txt"), "mine").unwrap();
        repo.store.insert_skill(&sample_skill("s-out", "escape", &outside)).unwrap();
        let deployed = repo._tmp.path().join("agent/escape");
        fs::create_dir_all(&deployed).unwrap();
        fs::write(deployed.join("SKILL.md"), "copy").unwrap();
        repo.store
            .insert_target(&SkillTargetRecord {
                id: "t-out".to_string(),
                skill_id: "s-out".to_string(),
                tool: "cursor".to_string(),
                target_path: deployed.to_string_lossy().to_string(),
                mode: "copy".to_string(),
                status: "ok".to_string(),
                synced_at: Some(1),
                last_error: None,
                source_hash: None,
            })
            .unwrap();

        let result = delete_managed_skills_by_ids(&repo.store, &["s-out".to_string()]).unwrap();
        assert_eq!(result.deleted, 0);
        assert!(result.failure_reasons.iter().any(|f| f.reason.contains("outside the library")));
        assert_eq!(result.failed, vec!["s-out".to_string()]);
        assert_eq!(fs::read_to_string(outside.join("keep.txt")).unwrap(), "mine");
        assert!(deployed.join("SKILL.md").exists(), "its deployment is left alone too");
        assert!(repo.store.get_skill_by_id("s-out").unwrap().is_some());
    }

    #[test]
    fn update_and_set_source_refuse_an_outside_record_before_fetching() {
        let repo = test_repo();
        let outside = repo._tmp.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("keep.txt"), "mine").unwrap();
        let mut skill = sample_skill("s-out", "demo", &outside);
        skill.source_type = "git".into();
        repo.store.insert_skill(&skill).unwrap();

        let update = update_git_skill_internal(&repo.store, &skill.id, None, None, None);
        let set_source = set_git_source_internal(&repo.store, &skill.id, "", None, None, None, true, false);
        assert!(update.unwrap_err().message.contains("outside the library"));
        assert!(set_source.unwrap_err().message.contains("outside the library"));
        assert_eq!(fs::read_to_string(outside.join("keep.txt")).unwrap(), "mine");
    }

    #[test]
    fn relinking_an_outside_record_preserves_its_folder_and_source() {
        let repo = test_repo();
        let outside = repo._tmp.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("SKILL.md"), "mine").unwrap();
        let source = write_skill_dir("new-source");
        let skill = sample_skill("s-out", "demo", &outside);
        repo.store.insert_skill(&skill).unwrap();

        let result = relink_local_skill_internal(&repo.store, &skill.id, &source.to_string_lossy(), None);
        assert!(result.unwrap_err().message.contains("outside the library"));
        assert_eq!(fs::read_to_string(outside.join("SKILL.md")).unwrap(), "mine");
        assert_eq!(repo.store.get_skill_by_id(&skill.id).unwrap().unwrap().source_ref, skill.source_ref);
    }

    /// A folder already in the library that no record owns is not ours to
    /// replace: a new website skill with the same name goes next to it.
    #[test]
    fn a_new_site_skill_never_replaces_an_unrecorded_folder() {
        let repo = test_repo();
        let stray = central_repo::skills_dir().join("lark-doc");
        fs::create_dir_all(&stray).unwrap();
        fs::write(stray.join("notes.md"), "mine").unwrap();

        let source = site_skill_source("---\nname: lark-doc\n---\n");
        let (_, installed) = install_site_skill_dir(
            &repo.store,
            "https://skills.sh/site/open.feishu.cn/lark-doc",
            source.path(),
            None,
            "r",
            None,
            None,
        )
        .unwrap();
        assert_eq!(installed.name, "lark-doc-2");
        assert_eq!(fs::read_to_string(stray.join("notes.md")).unwrap(), "mine");
    }

    /// sm-2eo.2 round 2: the installer copies a file's permissions with it.
    #[test]
    fn trees_match_counts_a_read_only_flag_as_a_difference() {
        let tmp = tempdir().unwrap();
        let (left, right) = (tmp.path().join("left"), tmp.path().join("right"));
        for dir in [&left, &right] {
            fs::create_dir_all(dir).unwrap();
            fs::write(dir.join("SKILL.md"), "same").unwrap();
        }
        assert!(trees_match(&left, &right));

        let file = right.join("SKILL.md");
        let mut permissions = fs::metadata(&file).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&file, permissions.clone()).unwrap();
        let matched = trees_match(&left, &right);
        permissions.set_readonly(false);
        fs::set_permissions(&file, permissions).unwrap();
        assert!(!matched);
    }

    #[test]
    fn permissions_match_compares_what_the_installer_copies() {
        let tmp = tempdir().unwrap();
        let file = tmp.path().join("SKILL.md");
        fs::write(&file, "x").unwrap();
        let writable = fs::metadata(&file).unwrap().permissions();
        let mut read_only = writable.clone();
        read_only.set_readonly(true);

        assert!(permissions_match(&writable, &writable.clone()));
        assert!(!permissions_match(&writable, &read_only));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::Permissions::from_mode;
            assert!(!permissions_match(&mode(0o644), &mode(0o755)));
            // The file-type bits of a mode are not permissions.
            assert!(permissions_match(&mode(0o100644), &mode(0o644)));
        }
    }

    #[test]
    fn review11_normal_update_preserves_incoming_source() {
        let repo = test_repo();
        let (dir, url, first) = monorepo(&repo);
        insert_monorepo_skill(&repo.store, "a", &url, Some("skills/a"), &first);
        let central = central_repo::skills_dir().join("a");
        let origin = crate::core::baseline::Origin::Install;
        crate::core::baseline::record("a", &first, origin, &central).unwrap();
        sync_metadata::write_all_from_db(&repo.store).unwrap();
        crate::core::reindex_guard::record_reindex_deferred("adoption in progress");
        let record = sync_metadata::metadata_dir().join("skills/a.json");
        let mut meta: serde_json::Value =
            serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
        meta["source"]["ref"] = serde_json::json!("https://incoming.invalid/owner.git");
        fs::write(&record, meta.to_string()).unwrap();
        git_in(&dir, &["commit", "--allow-empty", "-qm", "metadata-only update"]);
        let head = git_in(&dir, &["rev-parse", "HEAD"]);
        let skill = stored_skill(&repo.store, "a");
        let source = git_source_from_skill(&skill).unwrap();
        let result = apply_fetched(&repo.store, &skill, &source, &dir, &head);
        assert_eq!(result.skill.update_status, "up_to_date");
        sync_metadata::reindex_from_metadata(&repo.store).unwrap();
        let kept = stored_skill(&repo.store, "a").source_ref;
        assert_eq!(kept.as_deref(), Some("https://incoming.invalid/owner.git"));
    }

    #[test]
    fn review12_next_fetch_uses_incoming_source() {
        let repo = test_repo();
        let (dir, url, first) = monorepo(&repo);
        insert_monorepo_skill(&repo.store, "a", &url, Some("skills/a"), &first);
        let central = central_repo::skills_dir().join("a");
        let origin = crate::core::baseline::Origin::Install;
        crate::core::baseline::record("a", &first, origin, &central).unwrap();
        sync_metadata::write_all_from_db(&repo.store).unwrap();
        crate::core::reindex_guard::record_reindex_deferred("adoption in progress");
        let record = sync_metadata::metadata_dir().join("skills/a.json");
        let mut meta: serde_json::Value =
            serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
        meta["source"]["ref"] = serde_json::json!("https://incoming.invalid/owner.git");
        fs::write(&record, meta.to_string()).unwrap();
        git_in(&dir, &["commit", "--allow-empty", "-qm", "metadata-only update"]);
        let head = git_in(&dir, &["rev-parse", "HEAD"]);
        let skill = stored_skill(&repo.store, "a");
        let source = git_source_from_skill(&skill).unwrap();
        let result = apply_fetched(&repo.store, &skill, &source, &dir, &head);
        assert_eq!(result.skill.update_status, "up_to_date");
        sync_metadata::reindex_from_metadata(&repo.store).unwrap();
        let kept = stored_skill(&repo.store, "a").source_ref;
        assert_eq!(kept.as_deref(), Some("https://incoming.invalid/owner.git"));
        let after = stored_skill(&repo.store, "a");
        let next = git_source_from_skill(&after).unwrap();
        assert_eq!(next.clone_url, "https://incoming.invalid/owner.git");
    }

    #[test]
    fn r1_codex23_get_managed_skills_reconciles_upgraded_v9_project_immediately() {
        let scratch = central_repo::Scratch::new();
        let db_path = scratch.path().join("skills.db");
        let center_demo = central_repo::skills_dir().join("demo");
        let repo = scratch.path().join("repo");
        fs::create_dir_all(&center_demo).unwrap();
        fs::write(
            center_demo.join("SKILL.md"),
            "---\nname: demo\ndescription: v9 demo\n---\n# Demo\n",
        )
        .unwrap();
        fs::create_dir_all(repo.join(".claude/skills/demo")).unwrap();
        fs::write(
            repo.join(".claude/skills/demo/SKILL.md"),
            "---\nname: demo\ndescription: v9 demo\n---\n# Demo\n",
        )
        .unwrap();
        let center_hash = crate::core::content_hash::hash_directory(&center_demo).unwrap();

        // Seed a realistic v9 DB (pre-Wave-7) with an ordinary registered project.
        let seed = SkillStore::new(&db_path).unwrap();
        drop(seed);
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "PRAGMA foreign_keys=OFF;
                 DROP TABLE target_entries;
                 DROP TABLE deployments;
                 DROP TABLE deployment_targets;
                 PRAGMA user_version = 9;
                 PRAGMA foreign_keys=ON;",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO skills (id, name, source_type, central_path, content_hash, enabled, created_at, updated_at, status)
                 VALUES ('s-demo', 'demo', 'local', ?1, ?2, 1, 10, 10, 'ok')",
                rusqlite::params![center_demo.to_string_lossy().to_string(), center_hash],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO projects (id, name, path, workspace_type, sort_order, created_at, updated_at)
                 VALUES ('p-v9', 'repo', ?1, 'project', 0, 10, 10)",
                rusqlite::params![repo.to_string_lossy().to_string()],
            )
            .unwrap();
        }

        // Opening the DB runs v9 -> v10 purely in SQLite (zero disk I/O -> 0 project targets yet).
        let store = SkillStore::new(&db_path).unwrap();
        assert!(
            store
                .list_deployment_targets_for_project("p-v9")
                .unwrap()
                .is_empty(),
            "v9 -> v10 migration must stay disk-free"
        );

        // First managed-skills read reconciles the upgraded project without opening Projects view.
        let managed = get_managed_skills_internal(&store).unwrap();
        assert_eq!(managed.len(), 1);
        assert_eq!(managed[0].deployments.len(), 1);
        assert_eq!(managed[0].deployments[0].target_kind, "project_dir");
        assert_eq!(managed[0].deployments[0].agent_key, "claude_code");
        assert_eq!(managed[0].deployments[0].project_id.as_deref(), Some("p-v9"));

        let single = managed_skill_by_id(&store, "s-demo").unwrap();
        assert_eq!(single.deployments.len(), 1);
        assert_eq!(single.deployments[0].project_id.as_deref(), Some("p-v9"));
    }

    #[test]
    fn skill_deployment_dto_exposes_target_enabled_and_effective_enablement() {
        use crate::core::target_registry::{SkillDeploymentProjection, TargetKind};

        let make_proj = |id: &str, enabled: bool, target_enabled: bool| SkillDeploymentProjection {
            id: id.to_string(),
            skill_id: "s-1".to_string(),
            target_id: format!("t-{id}"),
            target_kind: TargetKind::AgentInstance,
            agent_key: "hermes".to_string(),
            instance_key: Some(format!("profile:{id}")),
            display_name: format!("Hermes ({id})"),
            project_id: None,
            project_name: None,
            relative_path: "demo".to_string(),
            target_path: format!("/tmp/{id}/demo"),
            mode: "copy".to_string(),
            enabled,
            target_enabled,
            status: "ok".to_string(),
            synced_at: Some(100),
            target_skills_dir: format!("/tmp/{id}"),
        };

        let paused_target = SkillDeploymentDto::from(make_proj("paused", true, false));
        assert!(paused_target.enabled);
        assert!(!paused_target.target_enabled);
        assert!(!paused_target.effectively_enabled);

        let disabled_dep = SkillDeploymentDto::from(make_proj("disabled", false, true));
        assert!(!disabled_dep.enabled);
        assert!(disabled_dep.target_enabled);
        assert!(!disabled_dep.effectively_enabled);

        let active_both = SkillDeploymentDto::from(make_proj("active", true, true));
        assert!(active_both.enabled);
        assert!(active_both.target_enabled);
        assert!(active_both.effectively_enabled);
    }

    fn skill_files_fixture() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let skill = tmp.path().join("skill");
        std::fs::create_dir_all(skill.join("references")).unwrap();
        std::fs::write(skill.join("SKILL.md"), "# Demo\n").unwrap();
        std::fs::write(skill.join("references/notes.md"), "notes").unwrap();
        std::fs::write(skill.join("logo.bin"), [0u8, 1, 2, 3]).unwrap();
        std::fs::write(skill.join("bad-utf8.dat"), [0xffu8, 0xfe, 0xfd]).unwrap();
        std::fs::write(skill.join("big.txt"), "a".repeat(MAX_DIFF_FILE_BYTES + 1)).unwrap();
        std::fs::write(tmp.path().join("secret.txt"), "outside").unwrap();
        (tmp, skill)
    }

    #[test]
    fn list_skill_files_returns_content_scope_with_sizes_and_excludes_git() {
        let (_tmp, skill) = skill_files_fixture();
        std::fs::create_dir_all(skill.join(".git")).unwrap();
        std::fs::write(skill.join(".git/HEAD"), "ref").unwrap();

        let files = list_skill_files_in(&skill).unwrap();
        let paths: Vec<&str> = files.iter().map(|f| f.relative_path.as_str()).collect();
        assert_eq!(
            paths,
            [
                "SKILL.md",
                "bad-utf8.dat",
                "big.txt",
                "logo.bin",
                "references/notes.md"
            ]
        );
        let notes = files
            .iter()
            .find(|f| f.relative_path == "references/notes.md")
            .unwrap();
        assert_eq!(notes.size, 5);
        assert!(!notes.executable);
    }

    #[test]
    fn read_skill_file_classifies_text_binary_invalid_utf8_and_too_large() {
        let (_tmp, skill) = skill_files_fixture();

        let text = read_skill_file_in(&skill, "references/notes.md").unwrap();
        assert_eq!(text.content_kind, "text");
        assert_eq!(text.text.as_deref(), Some("notes"));
        assert_eq!(text.byte_len, 5);

        let binary = read_skill_file_in(&skill, "logo.bin").unwrap();
        assert_eq!(binary.content_kind, "binary");
        assert!(binary.text.is_none());
        assert_eq!(binary.byte_len, 4);

        let invalid_utf8 = read_skill_file_in(&skill, "bad-utf8.dat").unwrap();
        assert_eq!(invalid_utf8.content_kind, "binary");
        assert!(invalid_utf8.text.is_none());
        assert_eq!(invalid_utf8.byte_len, 3);

        let big = read_skill_file_in(&skill, "big.txt").unwrap();
        assert_eq!(big.content_kind, "too_large");
        assert!(big.text.is_none());
        assert_eq!(big.byte_len, (MAX_DIFF_FILE_BYTES + 1) as u64);
    }

    #[test]
    fn read_skill_file_rejects_traversal_absolute_nul_and_unlisted_paths() {
        let (tmp, skill) = skill_files_fixture();
        let outside = tmp.path().join("secret.txt");
        let absolute = outside.to_string_lossy().into_owned();
        for path in [
            "../secret.txt",
            "references/../../secret.txt",
            absolute.as_str(),
            "./SKILL.md",
            "SKILL.md\0.txt",
            "references",
            "missing.md",
        ] {
            assert!(
                read_skill_file_in(&skill, path).is_err(),
                "{path:?} must not be readable"
            );
        }
    }

    #[test]
    fn reveal_skill_folder_validates_id_missing_dir_and_offline_wsl_without_spawning() {
        struct OverrideGuard;
        impl Drop for OverrideGuard {
            fn drop(&mut self) {
                central_repo::set_test_base_dir_override(None);
            }
        }
        let _lock = central_repo::test_base_dir_lock();
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("repo");
        central_repo::set_test_base_dir_override(Some(base.clone()));
        let _override_guard = OverrideGuard;
        std::fs::create_dir_all(central_repo::skills_dir()).unwrap();
        let store = SkillStore::new(&base.join("test.db")).unwrap();

        let existing_dir = central_repo::skills_dir().join("ok-skill");
        std::fs::create_dir_all(&existing_dir).unwrap();
        let missing_dir = central_repo::skills_dir().join("missing-dir");
        let now = chrono::Utc::now().timestamp_millis();

        let insert = |id: &str, path: &Path| {
            store
                .insert_skill(&SkillRecord {
                    id: id.to_string(),
                    name: id.to_string(),
                    description: None,
                    source_type: "local".to_string(),
                    source_ref: None,
                    source_ref_resolved: None,
                    source_subpath: None,
                    source_branch: None,
                    source_revision: None,
                    remote_revision: None,
                    central_path: path.to_string_lossy().to_string(),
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
        };
        insert("ok-skill", &existing_dir);
        insert("missing-skill", &missing_dir);

        // Unknown ID -> NotFound
        let err = reveal_skill_folder_with(&store, "no-such-skill", |_| Ok(())).unwrap_err();
        assert_eq!(err.kind, crate::core::error::ErrorKind::NotFound);

        // Missing directory -> InvalidInput
        let err = reveal_skill_folder_with(&store, "missing-skill", |_| Ok(())).unwrap_err();
        assert_eq!(err.kind, crate::core::error::ErrorKind::InvalidInput);

        // Offline/stopped WSL path -> rejected without invoking OS file manager
        {
            let _offline = skill_identity::OfflineRootGuard::new(vec![existing_dir.clone()]);
            let err = reveal_skill_folder_with(&store, "ok-skill", |_| {
                panic!("reveal callback must not run on offline paths")
            })
            .unwrap_err();
            assert_eq!(err.kind, crate::core::error::ErrorKind::InvalidInput);
        }

        // Valid directory invokes callback with exact resolved central path.
        let mut revealed: Option<PathBuf> = None;
        reveal_skill_folder_with(&store, "ok-skill", |p| {
            revealed = Some(p.to_path_buf());
            Ok(())
        })
        .unwrap();
        assert_eq!(
            dunce::canonicalize(revealed.as_deref().unwrap()).unwrap(),
            dunce::canonicalize(&existing_dir).unwrap()
        );
    }

    #[test]
    fn files_commands_refuse_direct_and_aliased_offline_roots_with_zero_probes() {
        let tmp = tempfile::tempdir().unwrap();
        let offline_skill = tmp.path().join("offline-wsl-skill");
        std::fs::create_dir_all(&offline_skill).unwrap();
        std::fs::write(offline_skill.join("SKILL.md"), "# Secret\n").unwrap();

        let alias_skill = tmp.path().join("aliased-skill-link");
        #[cfg(windows)]
        junction::create(&offline_skill, &alias_skill).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&offline_skill, &alias_skill).unwrap();

        let _offline = skill_identity::OfflineRootGuard::new(vec![offline_skill.clone()]);
        let fs_log = skill_identity::FsAccessLogGuard::start();

        for target in [&offline_skill, &alias_skill] {
            assert!(list_skill_files_in(target).is_err());
            assert!(read_skill_file_in(target, "SKILL.md").is_err());
            assert!(resolve_skill_dir_non_waking(target).is_err());
        }

        let canonical_offline = dunce::canonicalize(&offline_skill)
            .unwrap_or_else(|_| offline_skill.clone())
            .to_string_lossy()
            .to_ascii_lowercase();
        for probed in fs_log.snapshot() {
            let p = probed.to_string_lossy().to_ascii_lowercase();
            assert!(
                !p.starts_with(&canonical_offline),
                "files commands must never probe inside offline root; probed: {}",
                probed.display()
            );
        }
    }

    #[test]
    fn read_skill_file_rejects_swapped_ancestor_link_and_bounds_growing_files() {
        // 1. Concurrent ancestor swap between enumeration and open must fail closed.
        let (tmp, skill) = skill_files_fixture();
        let outside = tmp.path().join("outside-refs");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("notes.md"), "escaped secret").unwrap();

        let outside_for_hook = outside.clone();
        TEST_BEFORE_SKILL_FILE_OPEN.with(move |slot| {
            *slot.borrow_mut() = Some(Box::new(move |root: &Path| {
                let refs = root.join("references");
                std::fs::remove_dir_all(&refs).unwrap();
                #[cfg(windows)]
                junction::create(&outside_for_hook, &refs).unwrap();
                #[cfg(unix)]
                std::os::unix::fs::symlink(&outside_for_hook, &refs).unwrap();
            }));
        });

        let err = read_skill_file_in(&skill, "references/notes.md").unwrap_err();
        assert_eq!(err.kind, crate::core::error::ErrorKind::InvalidInput);

        // 1b. Mid-flight ancestor swap AFTER pre-open ancestor checks and right
        //     BEFORE leaf open must be caught by post-open handle containment (`CODEX-W10-W1-1`).
        let (tmp_mid, skill_mid) = skill_files_fixture();
        let outside_mid = tmp_mid.path().join("outside-mid-refs");
        std::fs::create_dir_all(&outside_mid).unwrap();
        std::fs::write(outside_mid.join("notes.md"), "escaped after precheck").unwrap();

        let outside_mid_for_hook = outside_mid.clone();
        TEST_BEFORE_SKILL_LEAF_OPEN.with(move |slot| {
            *slot.borrow_mut() = Some(Box::new(move |root: &Path| {
                let refs = root.join("references");
                std::fs::remove_dir_all(&refs).unwrap();
                #[cfg(windows)]
                junction::create(&outside_mid_for_hook, &refs).unwrap();
                #[cfg(unix)]
                std::os::unix::fs::symlink(&outside_mid_for_hook, &refs).unwrap();
            }));
        });

        let mid_result = read_skill_file_in(&skill_mid, "references/notes.md");
        #[cfg(windows)]
        {
            let err = mid_result.unwrap_err();
            assert_eq!(err.kind, crate::core::error::ErrorKind::InvalidInput);
        }
        #[cfg(unix)]
        {
            // On Unix, `openat` uses the already-held original `references/` directory fd
            // so even if the pathname is replaced, the returned bytes are guaranteed to
            // come from the original contained file and NEVER `outside_mid`!
            if let Ok(dto) = mid_result {
                assert_ne!(dto.text.as_deref(), Some("escaped after precheck"));
            }
        }

        // 2. A file growing past MAX_DIFF_FILE_BYTES after open is bounded by
        //    Read::take(MAX_DIFF_FILE_BYTES + 1) and reports consistent too_large DTO.
        let (_tmp2, skill2) = skill_files_fixture();
        TEST_AFTER_SKILL_FILE_OPEN.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(|root: &Path| {
                let target = root.join("references/notes.md");
                std::fs::write(target, "b".repeat(MAX_DIFF_FILE_BYTES + 4096)).unwrap();
            }));
        });
        let grown = read_skill_file_in(&skill2, "references/notes.md").unwrap();
        assert_eq!(grown.content_kind, "too_large");
        assert!(grown.text.is_none());
        assert!(
            grown.byte_len > MAX_DIFF_FILE_BYTES as u64,
            "byte_len must reflect > 256 KiB, got {}",
            grown.byte_len
        );
    }

    #[test]
    fn relative_path_component_validator_handles_unix_literal_backslashes() {
        // Non-Windows preserves literal backslashes inside a filename segment.
        assert_eq!(
            validate_relative_path_components("notes\\a.md", false),
            Some(vec!["notes\\a.md"])
        );
        assert_eq!(
            validate_relative_path_components("references/a\\b.md", false),
            Some(vec!["references", "a\\b.md"])
        );
        // Windows rejects backslashes inside a normalized relative segment.
        assert_eq!(validate_relative_path_components("notes\\a.md", true), None);
        // Both platforms reject traversal, empty segments, and NUL bytes.
        for bad in ["", "/", "../a", "a/../b", "a/./b", "a//b", "a\0b"] {
            assert_eq!(validate_relative_path_components(bad, false), None, "{bad:?}");
            assert_eq!(validate_relative_path_components(bad, true), None, "{bad:?}");
        }
    }
}
